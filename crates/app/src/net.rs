//! 局域网协作传输层：星形拓扑（宿主转发）+ 行分隔 JSON 帧。
//!
//! 所有会话使用房间口令和随机盐建立带认证的加密通道；完成握手后才交换工作簿数据。

use sha2::{Digest, Sha256};
use crate::net_sort::{AxisStylesMap, Grid, RoomGrids, SharedBaseline, SharedGrid, SheetAxisStyles, SortBatch, shift_grid, upsert};
use sheetcore::sync::{AxisStylePatch, BaselineBook, Cursor, Msg, Op, SortResponse};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

#[path = "net_cell_shift.rs"]
mod cell_shift;
#[path = "net_seeder.rs"]
mod net_seeder;
#[path = "net_cursor.rs"]
mod net_cursor;
#[path = "net_snapshot_cache.rs"]
mod net_snapshot_cache;
pub(crate) use cell_shift::{cell_shift_ops, paste_cell_ops, pivot_sync_ops};
use cell_shift::{
    CellShiftHost, RoomTxPending, ShiftPending, finish_shift_snapshot, reject_pending_room_tx,
    reject_pending_shift, structural_anchor,
};
use net_seeder::{
    SendSliceOutcome, SharedUpdateSeed, TrySendSliceOutcome, UpdateRelayQueue, UpdateSeedJob,
    UpdateSeederQueue, make_update_slice_payload,
};
use sheetcore::cell_shift_patch::{CellShiftOverlay, CellShiftPatch};
use sheetcore::sync::CellShiftPhase;
use sheetcore::tx::RoomTxPatch;
pub const DEFAULT_PORT: u16 = 7878;

/// 实际监听的端口：`SC_NET_PORT` 可覆盖（同机多实例、端口被占时用）
pub fn port() -> u16 {
    std::env::var("SC_NET_PORT")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(DEFAULT_PORT)
}

#[derive(Clone, Debug)]
pub(crate) struct SortVote {
    sender: Arc<Mutex<Option<Sender<bool>>>>,
    connection: Weak<()>,
}

impl SortVote {
    pub fn send(&self, value: bool) -> Result<(), ()> {
        let _connection = self.connection.upgrade().ok_or(())?;
        self.sender.lock().unwrap_or_else(|e| e.into_inner()).take().ok_or(())?.send(value).map_err(|_| ())
    }

    pub fn pending(&self) -> bool {
        self.connection.strong_count() != 0 && self.sender.lock().unwrap_or_else(|e| e.into_inner()).is_some()
    }

    /// The UI and deadline compete for a single vote. When it times out, ordinary
    /// cell frames can proceed and a late GUI completion cannot apply the permutation.
    fn wait(rx: Receiver<bool>, sender: Weak<Mutex<Option<Sender<bool>>>>, deadline: Duration) -> bool {
        match rx.recv_timeout(deadline) {
            Ok(value) => value,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if let Some(sender) = sender.upgrade()
                    && let Some(tx) = sender.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    let _ = tx.send(false);
                }
                rx.recv().unwrap_or(false)
            }
            Err(_) => false,
        }
    }
}

pub(crate) const UNCONFIRMED_TAKEOVER: &str =
    "无法确认新主持人已同步本地修改，已保留当前工作簿。请先另存副本，再加入新主持人的会话。";

#[derive(Debug, Clone)]
pub enum NetEvent {
    Connected,
    Welcome {
        room_id: String,
        peers: Vec<(u32, String, u8)>,
        delta_sync: bool,
        clock: u64,
    },
    PeerJoined(u32, String, u8),
    /// 在线参与者的显示名变了
    PeerRenamed(u32, String),
    PeerLeft(u32),
    Ops(Vec<Op>),
    Sort(sheetcore::sync::SortPermutation, SortVote),
    SortReady(crate::net_sort::SortTarget, Option<Arc<SortBatch>>, SortVote),
    Sorted(Arc<SortBatch>),
    CommittedSortStyles(Arc<SortBatch>),
    ConfirmedStyles(Vec<(usize,u32,u32,sheetcore::style::CellStyle)>),
    SortRepairDone(u64),
    LocalSortRepair(Arc<SortCorrection>),
    SortRepairs { sheet:usize, first_ts:u64, items:Vec<sheetcore::sync::SortRepair> },
    /// 宿主初始/重连快照接收完毕
    SnapshotDone,
    /// Full snapshots travel with their FIFO boundary, even if a new Welcome
    /// reaches the reader before the UI consumes the previous connection.
    PreparedSnapshotDone(Box<PreparedGuestSnapshot>),
    CaptureDeltaBase(Sender<sheetcore::sync::DeltaBase>),
    DeltaSnapshotDone(Box<sheetcore::sync::PreparedDelta>),
    Cursor(Cursor),
    /// 某格被批准编辑（含自己）
    LockOk { site: u32, name: String, sheet: usize, row: u32, col: u32 },
    /// 结构改动历史（加入时补）
    StructuralHistory(Vec<(usize, sheetcore::structural::Structural)>),
    StructuralRejected(String),
    CheckStructural { sheet: usize, op: sheetcore::structural::Structural, reply: Sender<Result<(), String>> },
    CheckCellShift { site: u32, id: u64, phase: CellShiftPhase, patch: Arc<CellShiftPatch>, reply: Sender<Result<Arc<CellShiftPatch>, String>> },
    CellShiftCommitted { site: u32, id: u64, phase: CellShiftPhase, patch: Arc<CellShiftPatch>, first_ts: u64, seq: u64, snapshot: bool },
    CheckRoomTx { site: u32, phase: CellShiftPhase, patch: Arc<RoomTxPatch>, reply: Sender<Result<Arc<RoomTxPatch>, String>> },
    RoomTxCommitted { site: u32, id: u64, phase: CellShiftPhase, patch: Arc<RoomTxPatch>, seq: u64, first_ts:u64, snapshot: bool },
    CheckPivotSync {
        site: u32,
        patch: Arc<sheetcore::pivot_sync::PivotSyncPatch>,
        reply: Sender<Result<Arc<sheetcore::pivot_sync::PivotSyncPatch>, String>>,
    },
    PivotSyncCommitted {
        site: u32,
        id: u64,
        first_ts: u64,
        seq: u64,
        patch: Arc<sheetcore::pivot_sync::PivotSyncPatch>,
    },
    PivotSyncRejected {
        id: u64,
        reason: String,
    },
    CaptureCellShiftOverlay(Sender<CellShiftOverlay>),
    CellShiftOverlay { overlay: Arc<CellShiftOverlay>, seq: u64 },
    StructureRevision(usize),
    /// 远端结构性改动（带已认证站点号）
    Structural { site: u32, sheet: usize, op: sheetcore::structural::Structural },
    /// 远端格式变更（`snapshot=true` 表示入房补发的既有样式，不记修订日志）
    Styles {
        site: u32,
        items: Vec<(usize, u32, u32, sheetcore::style::CellStyle)>,
        snapshot: bool,
    },
    /// 大批量远端调色板格式变更（保留紧凑 `(row, col, palette_idx)` 避免主/读线程按格展开克隆 `CellStyle`）
    StylePalette {
        site: u32,
        sheet: usize,
        palette: Vec<sheetcore::style::CellStyle>,
        items: Vec<(u32, u32, u16)>,
        snapshot: bool,
    },
    /// 远端整行/整列默认样式变更
    AxisStyles {
        site: u32,
        sheet: usize,
        patch: AxisStylePatch,
        snapshot: bool,
    },
    /// 远端合并变更
    Merge { site: u32, sheet: usize, rect: (u32, u32, u32, u32), on: bool },
    /// 远端工作表高频元数据变更（列宽/行高/隐藏/冻结/批注/超链接/筛选/标签结构）
    SheetMeta {
        site: u32,
        sheet: usize,
        kind: sheetcore::sync::SheetMetaKind,
        snapshot: bool,
    },
    /// Table filters are validated by the host UI against its live workbook,
    /// in the same event order as other members' operations.
    TableFilterRequest {
        site: u32,
        conn: u64,
        revision: usize,
        sheet: usize,
        kind: sheetcore::sync::SheetMetaKind,
        done: Sender<()>,
    },
    /// Gen 6 peer-equality metadata requests are arbitrated by the host UI against its
    /// live workbook (CAS, password verification, `ProtOp` checks) in exact room order.
    PeerEqMetaRequest {
        site: u32,
        conn: u64,
        revision: usize,
        sheet: usize,
        kind: sheetcore::sync::SheetMetaKind,
        done: Sender<()>,
    },
    /// 自己申请编辑被拒绝
    LockDeny { holder: u32, holder_name: String, sheet: usize, row: u32, col: u32 },
    /// 自己发起的写入/格式/合并因他人持有活跃租约被宿主驳回
    WriteRejected {
        holder: u32,
        holder_name: String,
        sheet: usize,
        row: u32,
        col: u32,
        revert_ops: Vec<(u32, u32, Option<Op>)>,
        revert_styles: Vec<(u32, u32, Option<sheetcore::style::CellStyle>)>,
        revert_axis_styles: Option<AxisStylePatch>,
        revert_merge: Option<(u32, u32, u32, u32, bool)>,
    },
    /// 某格释放
    LockRelease { site: u32, sheet: usize, row: u32, col: u32 },
    /// 协作者请求宿主将权威状态写回原文件
    SaveRequested { site: u32, name: String },
    /// 宿主拒绝协作者的远程保存请求（如宿主尚未保存过文件或写盘失败）
    SaveRejected { reason: String },
    /// 宿主已完成原文件保存，通知在线成员清除脏状态
    Saved {
        room_id: String,
        // Local receive order only. A later ACK must not validate an older save.
        acked_op_ts: u64,
        clock: u64,
        watermark_seq: Option<u64>,
        biff8: Option<sheetcore::sync::Biff8SaveReceipt>,
        ooxml_charts: Option<sheetcore::sync::OoxmlChartSaveReceipt>,
        ooxml_revision: Option<sheetcore::sync::OoxmlSaveRevision>,
    },
    /// 房间内有成员持有经过官方公钥校验的新版本可执行文件
    PeerUpdateOffer {
        peer_site: u32,
        peer_name: String,
        manifest: crate::update::SignedManifest,
    },
    /// 正在从协作成员拉取新版进度
    PeerUpdateProgress { received: u64, total: u64 },
    /// 协作成员传来的新版安装包已完成 SHA-256 与官方签名双重核验
    PeerUpdateReady {
        version: String,
        verified_exe: std::path::PathBuf,
    },
    /// 协作接力更新中断或校验未通过
    PeerUpdateFailed(String),
    /// 成员已通过 ECDSA P-256 签名的防篡改审计身份
    PeerAuditIdentity {
        site: u32,
        author: sheetcore::audit::AuditAuthor,
    },
    /// 协作者对自己本轮变更摘要发出的独立 ECDSA 联署证明
    PeerAuditAttest {
        site: u32,
        doc_id: String,
        base_seq: u64,
        changes_digest: String,
        pubkey_hex: String,
        sig_hex: String,
    },
    /// 宿主下发最新防篡改审计日志（访客同步查看并刷新本机防回滚水印）
    AuditSync {
        doc_id: String,
        head_seq: u64,
        payload_b64: String,
    },
    /// Gen 6 访客请求宿主开启编辑审计或升级严格防篡改模式
    AuditModeRequested {
        site: u32,
        name: String,
        strict: bool,
    },
    /// Gen 6 宿主拒绝访客的编辑审计模式变更请求
    AuditModeRejected {
        reason: String,
    },
    /// Gen 6 访客请求宿主校验并解锁受密码保护的允许编辑区域
    RangeUnlockRequested {
        site: u32,
        sheet: usize,
        title: String,
        password: String,
    },
    /// Gen 6 宿主回复访客的受保护区域密码解锁结果
    RangeUnlockResult {
        sheet: usize,
        title: String,
        granted: bool,
        reason: String,
    },
    /// 宿主主动优雅退出共享房间（此前已撤下共享目录占用卡与选主卡）；
    /// 客户端收到后立即停止对已退出旧宿主的退避重连，且不再紧随发送重复的 `Disconnected`。
    HostClosing {
        site: u32,
        session: String,
    },
    Disconnected(String),
    /// 协作握手成功但双方处于相邻协议代际（`N ↔ N-1` / `N ↔ N+1`），给出非阻塞升级引导
    ProtocolUpgradeNotice {
        negotiation: sheetcore::sync::ProtocolNegotiation,
        message: String,
    },
    Denied(String),
    Error(String),
}

impl NetEvent {
    // The host's room watermark advances on the reader thread before the
    // workbook is updated. These events can change that workbook. Count
    // cells for the three event types the UI may coalesce across frames.
    fn host_write_units(&self) -> u64 {
        match self {
            Self::Ops(ops) => ops.len() as u64,
            Self::Styles { items, .. } | Self::ConfirmedStyles(items) => items.len() as u64,
            Self::StylePalette { items, .. } => items.len() as u64,
            Self::Sorted(_) | Self::CommittedSortStyles(_) | Self::LocalSortRepair(_)
            | Self::CellShiftCommitted { .. } | Self::RoomTxCommitted { .. }
            | Self::PivotSyncCommitted { .. } | Self::Structural { .. }
            | Self::AxisStyles { .. } | Self::Merge { .. } | Self::SheetMeta { .. }
            | Self::WriteRejected { .. } => 1,
            _ => 0,
        }
    }
}

/// A prefetched event stays outstanding until its UI handler returns. Own
/// the counter so replacing a connection cannot release the new room's work.
#[must_use]
pub(crate) struct ApplyingHostWrite {
    pending: Arc<AtomicU64>,
    units: u64,
}

impl Drop for ApplyingHostWrite {
    fn drop(&mut self) {
        let pending = self.pending.fetch_sub(self.units, Ordering::AcqRel);
        debug_assert!(pending >= self.units, "host write was not queued");
    }
}

static NEXT_NET_HANDLE_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Default)]
struct FlushResultState {
    disconnected: AtomicBool,
    rejected: AtomicBool,
}

// A channel with no possible messages acts as a countdown. The waiting thread
// wakes when every writer has flushed its earlier frames or its queue has closed,
// while `state` records whether any writer saw a disconnect or write rejection.
#[derive(Clone)]
struct FlushGuard {
    _tx: Sender<std::convert::Infallible>,
    state: Arc<FlushResultState>,
}

impl FlushGuard {
    fn new() -> (
        Self,
        Receiver<std::convert::Infallible>,
        Arc<FlushResultState>,
    ) {
        let (tx, rx) = channel();
        let state = Arc::new(FlushResultState::default());
        (
            Self {
                _tx: tx,
                state: state.clone(),
            },
            rx,
            state,
        )
    }

    fn mark_disconnected(&self) {
        self.state.disconnected.store(true, Ordering::Release);
    }

    fn mark_rejected(&self) {
        self.state.rejected.store(true, Ordering::Release);
    }
}

enum Cmd {
    Broadcast(String),
    BroadcastMsg(Msg),
    GuestStructure(u64,Msg),
    GuestStructureLine(u64,String),
    Cells(Vec<Op>),
    SharedCells(Vec<Arc<Op>>),
    Style(Msg),
    Deliver(Vec<LiveSender>, RoomChange),
    Sort(u64,Arc<SortBatch>),
    SendTo(u32, String),
    SendPrepared(u32, Arc<sheetcore::wire::PreparedPayload>),
    PumpUpdate,
    Flush(FlushGuard),
    Stop,
}

/// Recipients are captured in the same order as the corresponding host state
/// updates. Encoding happens on the dispatcher after releasing the state lock.
enum RoomChange {
    Sort(Arc<SortBatch>),
    Correction(Arc<SortCorrection>),
    Cells(Vec<Op>),
    SharedCells(Vec<Arc<Op>>),
    Message(Msg),
    PreEncodedLine(String),
    RoomTxCommittedPreEncoded {
        site: u32,
        id: u64,
        phase: sheetcore::sync::CellShiftPhase,
        first_ts: u64,
        seq: u64,
        patch_json: String,
    },
}

fn queue_room_change(cmd: &Sender<Cmd>, roster: &Mutex<RoomRoster>, except: Option<u32>, change: RoomChange) -> bool {
    let peers = roster.lock().unwrap_or_else(|e| e.into_inner()).other_senders(except);
    peers.is_empty() || cmd.send(Cmd::Deliver(peers, change)).is_ok()
}

fn cell_frames(ops: impl IntoIterator<Item = Op>, to_host: bool, batch: bool, mut send: impl FnMut(String)) {
    let mut pending = Vec::new();
    let mut bytes = 0usize;
    let mut flush = |mut chunk: Vec<Op>| {
        let msg = if chunk.len() == 1 {
            Msg::Op(chunk.pop().unwrap())
        } else if to_host {
            Msg::Ops { ops: chunk }
        } else {
            Msg::SnapshotChunk { ops: chunk, last: false }
        };
        send(serde_json::to_string(&msg).unwrap());
    };
    for op in ops {
        let text_len = op.value.text_payload_len();
        let size = text_len + op.formula.as_deref().map_or(0, str::len) + 128;
        if !pending.is_empty() && (!batch || pending.len() == sheetcore::sync::LIVE_OP_BATCH || bytes + size > 256 * 1024) {
            flush(std::mem::take(&mut pending));
            bytes = 0;
        }
        bytes += size;
        pending.push(op);
    }
    if !pending.is_empty() { flush(pending); }
}

fn cell_frames_msg(ops: impl IntoIterator<Item = Op>, to_host: bool, batch: bool, mut send: impl FnMut(Msg)) {
    let mut pending = Vec::new();
    let mut bytes = 0usize;
    let mut flush = |mut chunk: Vec<Op>| {
        let msg = if chunk.len() == 1 {
            Msg::Op(chunk.pop().unwrap())
        } else if to_host {
            Msg::Ops { ops: chunk }
        } else {
            Msg::SnapshotChunk { ops: chunk, last: false }
        };
        send(msg);
    };
    for op in ops {
        let text_len = op.value.text_payload_len();
        let size = text_len + op.formula.as_deref().map_or(0, str::len) + 96;
        if !pending.is_empty() && (!batch || pending.len() == sheetcore::sync::LIVE_OP_BATCH || bytes + size > 256 * 1024) {
            flush(std::mem::take(&mut pending));
            bytes = 0;
        }
        bytes += size;
        pending.push(op);
    }
    if !pending.is_empty() { flush(pending); }
}

fn shared_cell_frames_to_peers(ops: &[Arc<Op>], peers: &[LiveSender]) {
    if peers.is_empty() || ops.is_empty() {
        return;
    }
    let mut start = 0usize;
    let mut bytes = 0usize;
    let flush_slice = |slice: &[Arc<Op>]| {
        if slice.is_empty() {
            return;
        }
        let any_v8_compact = peers.iter().any(LiveSender::uses_compact_v8);
        let any_v7_compact = peers
            .iter()
            .any(|p| p.is_compact_v3() && !p.uses_compact_v8());
        let any_json_lz4 = peers.iter().any(|p| !p.is_compact_v3() && p.uses_lz4());
        let any_json_deflate = peers.iter().any(|p| !p.is_compact_v3() && !p.uses_lz4());

        let refs_opt: Option<Vec<&Op>> =
            (slice.len() > 1).then(|| slice.iter().map(Arc::as_ref).collect());

        let build_compact = |allow_utf16: bool, codec: sheetcore::wire::WireCompression| {
            let raw_frames = if slice.len() == 1 {
                sheetcore::sync::encode_arc_ops_compact_frames(slice, allow_utf16)
            } else {
                sheetcore::sync::encode_snapshot_chunk_ref_compact_frames(
                    refs_opt.as_deref().unwrap_or(&[]),
                    false,
                    allow_utf16,
                )
            };
            raw_frames
                .into_iter()
                .map(|raw| sheetcore::wire::prepare_compact_payload_with_codec(raw, codec))
                .collect::<Vec<_>>()
        };

        let v8_compact_frames = any_v8_compact
            .then(|| build_compact(true, sheetcore::wire::WireCompression::Lz4));
        let v7_compact_frames = any_v7_compact
            .then(|| build_compact(false, sheetcore::wire::WireCompression::Deflate));

        let legacy_line = (any_json_lz4 || any_json_deflate).then(|| {
            if slice.len() == 1 {
                serde_json::to_string(&Msg::Op((*slice[0]).clone())).unwrap()
            } else {
                serde_json::to_string(&sheetcore::sync::SnapshotChunkRef {
                    t: "SnapshotChunk",
                    ops: refs_opt.as_deref().unwrap_or(&[]),
                    last: false,
                })
                .unwrap()
            }
        });
        let json_lz4_prep = any_json_lz4.then(|| {
            sheetcore::wire::prepare_payload_with_codec(
                legacy_line.as_deref().unwrap_or(""),
                sheetcore::wire::WireCompression::Lz4,
            )
        });
        let json_deflate_prep = any_json_deflate.then(|| {
            sheetcore::wire::prepare_payload_with_codec(
                legacy_line.as_deref().unwrap_or(""),
                sheetcore::wire::WireCompression::Deflate,
            )
        });

        for peer in peers {
            if peer.uses_compact_v8() {
                if let Some(ref frames) = v8_compact_frames {
                    for f in frames {
                        let _ = peer.send_prepared(Arc::clone(f));
                    }
                }
            } else if peer.is_compact_v3() {
                if let Some(ref frames) = v7_compact_frames {
                    for f in frames {
                        let _ = peer.send_prepared(Arc::clone(f));
                    }
                }
            } else if peer.uses_lz4() {
                if let Some(ref p) = json_lz4_prep {
                    let _ = peer.send_prepared(Arc::clone(p));
                }
            } else if let Some(ref p) = json_deflate_prep {
                let _ = peer.send_prepared(Arc::clone(p));
            }
        }
    };
    for (idx, op) in ops.iter().enumerate() {
        let text_len = op.value.text_payload_len();
        let size = text_len + op.formula.as_deref().map_or(0, str::len) + 96;
        if idx > start && (idx - start >= sheetcore::sync::LIVE_OP_BATCH || bytes + size > 256 * 1024) {
            flush_slice(&ops[start..idx]);
            start = idx;
            bytes = 0;
        }
        bytes += size;
    }
    if start < ops.len() {
        flush_slice(&ops[start..]);
    }
}

const LOW_PRIO_UPDATE_CAP: usize = 8;
const HOST_SORT_REPLY_TIMEOUT: Duration = Duration::from_secs(20);

type LowPrioUpdateQueue = Arc<(
    Mutex<(std::collections::VecDeque<Arc<sheetcore::wire::PreparedPayload>>, bool)>,
    std::sync::Condvar,
)>;

// A failed write *before* the marker terminates the worker and drops the
// unread queue. Only the writer that actually flushed may disarm this guard.
struct PeerFlush(Option<FlushGuard>);

impl Drop for PeerFlush {
    fn drop(&mut self) {
        if let Some(guard) = &self.0 {
            guard.mark_disconnected();
        }
    }
}

enum LiveFrame {
    Line(String),
    Compact(Vec<u8>),
    Prepared(Arc<sheetcore::wire::PreparedPayload>),
    Sort(Arc<SortBatch>),
    Correction(Arc<SortCorrection>),
    Flush(PeerFlush),
    PumpCursors,
    PumpUpdate,
}

#[cfg(test)]
#[test]
fn m5_audit_dropped_peer_flush_marker_reports_disconnect() {
    let (guard, finished, state) = FlushGuard::new();
    let (tx, rx) = channel();
    tx.send(LiveFrame::Flush(PeerFlush(Some(guard)))).unwrap();
    drop(rx);
    assert!(matches!(finished.try_recv(), Err(std::sync::mpsc::TryRecvError::Disconnected)));
    assert!(state.disconnected.load(Ordering::Acquire));
}

/// Per-peer outbound high-priority live frame queue cap. A stalled/blackholed peer hitting
/// this ceiling is disconnected immediately instead of accumulating unbounded frames in host RAM.
const LIVE_FRAME_CHANNEL_CAP: usize = 2048;

/// Large `Msg::StylePaletteOp` batches above this size skip per-cell `CellStyle::clone()`
/// expansion and flow directly into `NetEvent::StylePalette` for `O(palette.len())` interning.
const STYLE_PALETTE_EVENT_THRESHOLD: usize = 1024;

#[derive(Clone)]
struct LiveSender {
    tx: std::sync::mpsc::SyncSender<LiveFrame>,
    compact_v3: Arc<AtomicBool>,
    use_lz4: Arc<AtomicBool>,
    use_compact_v8: Arc<AtomicBool>,
    palette_styles: Arc<AtomicBool>,
    cursor_mailbox: net_cursor::PeerCursorMailbox,
    low_prio_update: LowPrioUpdateQueue,
    peer_stream: Option<Arc<TcpStream>>,
    overflowed: Arc<AtomicBool>,
}

impl LiveSender {
    #[cfg(test)]
    fn new(
        tx: std::sync::mpsc::SyncSender<LiveFrame>,
        compact_v3: Arc<AtomicBool>,
    ) -> (Self, LowPrioUpdateQueue) {
        Self::with_stream(tx, compact_v3, None)
    }

    fn with_stream(
        tx: std::sync::mpsc::SyncSender<LiveFrame>,
        compact_v3: Arc<AtomicBool>,
        peer_stream: Option<Arc<TcpStream>>,
    ) -> (Self, LowPrioUpdateQueue) {
        let q: LowPrioUpdateQueue = Arc::new((
            Mutex::new((std::collections::VecDeque::with_capacity(LOW_PRIO_UPDATE_CAP), false)),
            std::sync::Condvar::new(),
        ));
        (
            Self {
                tx,
                compact_v3,
                use_lz4: Arc::new(AtomicBool::new(false)),
                use_compact_v8: Arc::new(AtomicBool::new(false)),
                palette_styles: Arc::new(AtomicBool::new(false)),
                cursor_mailbox: net_cursor::PeerCursorMailbox::new(),
                low_prio_update: q.clone(),
                peer_stream,
                overflowed: Arc::new(AtomicBool::new(false)),
            },
            q,
        )
    }

    #[inline]
    fn is_compact_v3(&self) -> bool {
        self.compact_v3.load(Ordering::Acquire)
    }

    #[inline]
    fn uses_lz4(&self) -> bool {
        self.use_lz4.load(Ordering::Acquire)
    }

    #[inline]
    fn uses_compact_v8(&self) -> bool {
        self.use_compact_v8.load(Ordering::Acquire)
    }

    fn try_push(&self, frame: LiveFrame) -> Result<(), ()> {
        match self.tx.try_send(frame) {
            Ok(()) => Ok(()),
            Err(std::sync::mpsc::TrySendError::Full(_)) => {
                if !self.overflowed.swap(true, Ordering::AcqRel) {
                    if let Some(stream) = &self.peer_stream {
                        let _ = stream.shutdown(std::net::Shutdown::Both);
                    }
                    self.cursor_mailbox.close();
                    let (lock, cvar) = &*self.low_prio_update;
                    let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
                    g.1 = true;
                    g.0.clear();
                    cvar.notify_all();
                }
                Err(())
            }
            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => Err(()),
        }
    }

    fn send(&self, line: String) -> Result<(), ()> {
        self.try_push(LiveFrame::Line(line))
    }

    fn send_compact(&self, raw: Vec<u8>) -> Result<(), ()> {
        self.try_push(LiveFrame::Compact(raw))
    }

    fn send_prepared(&self, payload: Arc<sheetcore::wire::PreparedPayload>) -> Result<(), ()> {
        self.try_push(LiveFrame::Prepared(payload))
    }

    fn send_frame(&self, frame: LiveFrame) -> Result<(), ()> {
        self.try_push(frame)
    }

    fn enqueue_cursor(
        &self,
        sender_site: u32,
        payload: Arc<sheetcore::wire::PreparedPayload>,
    ) {
        if self.cursor_mailbox.enqueue(sender_site, payload) {
            match self.tx.try_send(LiveFrame::PumpCursors) {
                Ok(()) | Err(std::sync::mpsc::TrySendError::Full(_)) => {}
                Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                    self.cursor_mailbox.close();
                }
            }
        }
    }

    /// 非阻塞投递低优先级 P2P 更新分片（供宿主中继零跳快路径使用，绝不阻塞发送方读线程）。
    fn try_send_update_slice(
        &self,
        payload: &Arc<sheetcore::wire::PreparedPayload>,
    ) -> TrySendSliceOutcome {
        let (lock, _) = &*self.low_prio_update;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if guard.1 {
            return TrySendSliceOutcome::Closed;
        }
        if guard.0.len() >= LOW_PRIO_UPDATE_CAP {
            return TrySendSliceOutcome::Full;
        }
        guard.0.push_back(Arc::clone(payload));
        drop(guard);
        match self.tx.try_send(LiveFrame::PumpUpdate) {
            Ok(()) | Err(std::sync::mpsc::TrySendError::Full(_)) => TrySendSliceOutcome::Sent,
            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => TrySendSliceOutcome::Closed,
        }
    }

    /// 限时低优先级投递 P2P 自更新分片：队列满时最多等待 `timeout`，超时返回 `Stalled` 防止慢节点永久占死供种线程。
    fn send_update_slice_timeout(
        &self,
        payload: Arc<sheetcore::wire::PreparedPayload>,
        timeout: Duration,
    ) -> SendSliceOutcome {
        let (lock, cvar) = &*self.low_prio_update;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if guard.1 {
            return SendSliceOutcome::Closed;
        }
        if guard.0.len() >= LOW_PRIO_UPDATE_CAP {
            if timeout.is_zero() {
                return SendSliceOutcome::Stalled;
            }
            let deadline = std::time::Instant::now() + timeout;
            while guard.0.len() >= LOW_PRIO_UPDATE_CAP && !guard.1 {
                let Some(rem) = deadline.checked_duration_since(std::time::Instant::now()) else {
                    return SendSliceOutcome::Stalled;
                };
                if rem.is_zero() {
                    return SendSliceOutcome::Stalled;
                }
                let (g2, wait_res) = cvar
                    .wait_timeout(guard, rem)
                    .unwrap_or_else(|e| e.into_inner());
                guard = g2;
                if wait_res.timed_out() && guard.0.len() >= LOW_PRIO_UPDATE_CAP && !guard.1 {
                    return SendSliceOutcome::Stalled;
                }
            }
            if guard.1 {
                return SendSliceOutcome::Closed;
            }
        }
        guard.0.push_back(payload);
        drop(guard);
        // Best-effort wake: if high-priority queue is already full, writer drains low_prio_q after it empties.
        match self.tx.try_send(LiveFrame::PumpUpdate) {
            Ok(()) | Err(std::sync::mpsc::TrySendError::Full(_)) => SendSliceOutcome::Sent,
            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => SendSliceOutcome::Closed,
        }
    }
}

/// 分发同一明文帧给多个在线 peer：按活跃压缩编码最多预压缩 2 份（LZ4 / Deflate）并通过 `Arc<PreparedPayload>` 共享。
fn fanout_line_to(peers: &[LiveSender], line: String) {
    match peers.len() {
        0 => {}
        1 => {
            let _ = peers[0].send(line);
        }
        _ => {
            let any_lz4 = peers.iter().any(LiveSender::uses_lz4);
            let any_deflate = peers.iter().any(|p| !p.uses_lz4());
            let lz4_prep = any_lz4.then(|| {
                sheetcore::wire::prepare_payload_with_codec(
                    &line,
                    sheetcore::wire::WireCompression::Lz4,
                )
            });
            let deflate_prep = any_deflate.then(|| {
                sheetcore::wire::prepare_payload_with_codec(
                    &line,
                    sheetcore::wire::WireCompression::Deflate,
                )
            });
            for peer in peers {
                let prep = if peer.uses_lz4() {
                    lz4_prep.as_ref()
                } else {
                    deflate_prep.as_ref()
                };
                if let Some(p) = prep {
                    let _ = peer.send_prepared(Arc::clone(p));
                }
            }
        }
    }
}

/// 分发结构化 `Msg` 给多个在线 peer：按代际与压缩编码最多预构建 1 份/活跃档位（Gen 8 紧凑+LZ4、Gen 7 紧凑+Deflate、JSON+LZ4/Deflate）。
fn fanout_msg_to(peers: &[LiveSender], msg: &Msg) {
    if peers.is_empty() {
        return;
    }
    if peers.len() == 1 {
        if peers[0].is_compact_v3() {
            let raw = sheetcore::sync::encode_msg_compact_for_gen(msg, peers[0].uses_compact_v8());
            let _ = peers[0].send_compact(raw);
        } else if let Ok(line) = serde_json::to_string(msg) {
            let _ = peers[0].send(line);
        }
        return;
    }
    let any_v8_compact = peers.iter().any(LiveSender::uses_compact_v8);
    let any_v7_compact = peers
        .iter()
        .any(|p| p.is_compact_v3() && !p.uses_compact_v8());
    let any_json_lz4 = peers.iter().any(|p| !p.is_compact_v3() && p.uses_lz4());
    let any_json_deflate = peers.iter().any(|p| !p.is_compact_v3() && !p.uses_lz4());

    let v8_compact_prep = any_v8_compact.then(|| {
        sheetcore::wire::prepare_compact_payload_with_codec(
            sheetcore::sync::encode_msg_compact_for_gen(msg, true),
            sheetcore::wire::WireCompression::Lz4,
        )
    });
    let v7_compact_prep = any_v7_compact.then(|| {
        sheetcore::wire::prepare_compact_payload_with_codec(
            sheetcore::sync::encode_msg_compact_for_gen(msg, false),
            sheetcore::wire::WireCompression::Deflate,
        )
    });
    let json_line = if any_json_lz4 || any_json_deflate {
        serde_json::to_string(msg).ok()
    } else {
        None
    };
    let json_lz4_prep = if any_json_lz4 {
        json_line.as_deref().map(|line| {
            sheetcore::wire::prepare_payload_with_codec(line, sheetcore::wire::WireCompression::Lz4)
        })
    } else {
        None
    };
    let json_deflate_prep = if any_json_deflate {
        json_line.as_deref().map(|line| {
            sheetcore::wire::prepare_payload_with_codec(
                line,
                sheetcore::wire::WireCompression::Deflate,
            )
        })
    } else {
        None
    };

    for peer in peers {
        if peer.uses_compact_v8() {
            if let Some(ref p) = v8_compact_prep {
                let _ = peer.send_prepared(Arc::clone(p));
            }
        } else if peer.is_compact_v3() {
            if let Some(ref p) = v7_compact_prep {
                let _ = peer.send_prepared(Arc::clone(p));
            }
        } else if peer.uses_lz4() {
            if let Some(ref p) = json_lz4_prep {
                let _ = peer.send_prepared(Arc::clone(p));
            }
        } else if let Some(ref p) = json_deflate_prep {
            let _ = peer.send_prepared(Arc::clone(p));
        }
    }
}

/// 零队头阻塞光标快路径：编码一次并直接投递至各目标 peer 的合并邮箱，彻底绕开宿主 `HostDispatchQueue`。
fn deliver_cursor_to_peers(sender_site: u32, cur: &Cursor, peers: &[(u32, LiveSender)]) {
    if peers.is_empty() {
        return;
    }
    let mut any_compact = false;
    let mut any_legacy = false;
    for (psite, peer) in peers {
        if *psite == sender_site {
            continue;
        }
        if peer.is_compact_v3() {
            any_compact = true;
        } else {
            any_legacy = true;
        }
    }
    if !any_compact && !any_legacy {
        return;
    }
    let msg = Msg::CursorMsg(cur.clone());
    let compact_prep = any_compact.then(|| {
        sheetcore::wire::prepare_compact_payload_with_codec(
            sheetcore::sync::encode_msg_compact(&msg),
            sheetcore::wire::WireCompression::None,
        )
    });
    let legacy_prep = if any_legacy {
        serde_json::to_string(&msg).ok().map(|line| {
            sheetcore::wire::prepare_payload_with_codec(
                &line,
                sheetcore::wire::WireCompression::None,
            )
        })
    } else {
        None
    };
    for (psite, peer) in peers {
        if *psite == sender_site {
            continue;
        }
        if peer.is_compact_v3() {
            if let Some(ref p) = compact_prep {
                peer.enqueue_cursor(sender_site, Arc::clone(p));
            }
        } else if let Some(ref p) = legacy_prep {
            peer.enqueue_cursor(sender_site, Arc::clone(p));
        }
    }
}

fn is_priority_host_cmd(cmd: &Cmd) -> bool {
    matches!(
        cmd,
        Cmd::Deliver(
            _,
            RoomChange::Message(
                Msg::LockOk { .. }
                    | Msg::LockDeny { .. }
                    | Msg::LockRelease { .. }
                    | Msg::WriteDeny { .. }
                    | Msg::StructuralRejected { .. }
                    | Msg::CellShiftRejected { .. }
                    | Msg::RoomTxRejected { .. }
                    | Msg::PivotSyncRejected { .. }
                    | Msg::CellShiftResync
                    | Msg::SaveRejected { .. }
                    | Msg::AuditModeRejected { .. }
                    | Msg::RangeUnlockResult { .. }
            )
        )
    )
}

fn ordinary_sort_frames(batch: &SortBatch, to_host: bool, batched: bool, mut send: impl FnMut(String) -> bool) -> bool {
    let mut ok = true;
    cell_frames(batch.ops.iter().map(|o| (**o).clone()), to_host, batched, |line| { if ok { ok = send(line); } });
    for chunk in batch.styles.chunks(sheetcore::sync::LIVE_OP_BATCH) {
        if !ok { break; }
        let msg = Msg::StyleOp { site: batch.plan.site, sheet: batch.plan.sheet, ts: 0, items: chunk.to_vec() };
        ok = send_room_message(msg, MAX_PLAIN_LINE, &mut send, || {});
    }
    ok
}

type RepairKeys = Vec<(u32,u32,Option<sheetcore::style::CellStyle>)>;

fn sort_repair_keys(batch: &SortBatch, mut emit: impl FnMut(u64,RepairKeys) -> bool) -> bool {
    let mut styles = batch.styles.iter().peekable();
    for chunk in batch.ops.chunks(sheetcore::sync::LIVE_OP_BATCH) {
        let keys = chunk.iter().map(|op| {
            let style = styles.next_if(|s| (s.0,s.1)==(op.row,op.col)).map(|s| s.2.clone());
            (op.row,op.col,style)
        }).collect();
        if !emit(chunk[0].ts,keys) { return false; }
    }
    true
}

// Captured at the ordered rejection point. Encoding a large rollback happens
// on the receiver's writer; subsequent room frames remain behind it.
#[derive(Debug)]
pub(crate) struct SortCorrection {
    batch: Arc<SortBatch>,
    baseline: Option<Arc<BaselineBook>>,
    axis_styles: AxisStylesMap,
    cells: Arc<Grid<Op>>,
    styles: Arc<Grid<sheetcore::style::CellStyle>>,
    edits: Vec<(usize,sheetcore::structural::Structural)>,
}

impl SortCorrection {
    fn capture(
        batch: Arc<SortBatch>,
        baseline: &SharedBaseline,
        axis_styles: AxisStylesMap,
        cells: &SharedGrid<Op>,
        styles: &SharedStyles,
        edits: &[(usize, sheetcore::structural::Structural)],
    ) -> Arc<Self> {
        Arc::new(Self {
            batch,
            baseline: baseline.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            axis_styles,
            cells: cells.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            styles: styles.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            edits: edits.to_vec(),
        })
    }

    pub fn chunks(&self, mut send: impl FnMut(usize,u64,Vec<sheetcore::sync::SortRepair>) -> bool) -> bool {
        let sheet = self.batch.plan.sheet;
        sort_repair_keys(&self.batch, |first,keys| {
            send(
                sheet,
                first,
                sort_repairs(
                    self.baseline.as_deref(),
                    &self.axis_styles,
                    &self.cells,
                    &self.styles,
                    sheet,
                    first,
                    keys,
                    &self.edits,
                ),
            )
        })
    }
}

fn sort_repairs(
    baseline: Option<&BaselineBook>,
    axis_styles: &AxisStylesMap,
    cells: &Grid<Op>,
    styles: &Grid<sheetcore::style::CellStyle>,
    sheet: usize,
    first_ts: u64,
    keys: RepairKeys,
    edits: &[(usize, sheetcore::structural::Structural)],
) -> Vec<sheetcore::sync::SortRepair> {
    keys.into_iter().enumerate().filter_map(|(index,(row,col,expected))| {
        // Structural frames preceding this correction have already relocated the
        // optimistic operation on the reader. Deleted slots need no value repair.
        let (row,col) = edits.iter().filter(|(s,_)| *s == sheet).try_fold((row,col),|(r,c),(_,edit)|
            sheetcore::sync::shift_structural_coord(r,c,edit))?;
        let key = (sheet,row,col);
        let cell = cells
            .get(&key)
            .map(|v| (**v).clone())
            .or_else(|| baseline.and_then(|b| b.cell_op(sheet, row, col)));
        let cur_style = styles
            .get(&key)
            .map(|s| (**s).clone())
            .or_else(|| baseline.and_then(|b| b.cell_style(sheet, row, col)))
            .or_else(|| {
                axis_styles
                    .get(&sheet)
                    .and_then(|ax| ax.get(row, col))
                    .map(|s| (**s).clone())
            });
        Some(sheetcore::sync::SortRepair {
            rejected_ts: first_ts + index as u64,
            row,
            col,
            cell,
            style: expected.map(|was| (was, cur_style)),
        })
    }).collect()
}

/// One offer at a time on each direction of a TCP connection. Replies use the
/// independent authenticated write path, so simultaneous opposing offers cannot deadlock.
fn send_sort(batch: &SortBatch, capable: bool, to_host: bool, batched: bool,
             replies: &Receiver<(u64,SortResponse)>, mut send: impl FnMut(String) -> bool) -> bool {
    if capable {
        let offer = Msg::SortPermutation(batch.offer());
        if !send(serde_json::to_string(&offer).unwrap()) { return false; }
        let Some(outcome) = replies.iter().find_map(|(id,v)| (id == batch.plan.first_ts).then_some(v)) else {
            return false; // The read loop closed this connection's acknowledgement channel.
        };
        if outcome == SortResponse::Accepted { return true; }
        if outcome == SortResponse::NeedCells && to_host {
            let first_ts = batch.plan.first_ts;
            let mut fmts = batch.styles.iter().peekable();
            for ops in batch.ops.chunks(sheetcore::sync::LIVE_OP_BATCH) {
                let items = ops.iter().map(|op| {
                    let style = fmts.next_if(|s| (s.0,s.1)==(op.row,op.col)).map(|s| s.2.clone());
                    ((**op).clone(),style)
                }).collect();
                if !send_room_message(Msg::SortData { first_ts,items }, MAX_PLAIN_LINE, &mut send, || {}) { return false; }
            }
            return send(serde_json::to_string(&Msg::SortData { first_ts,items:Vec::new() }).unwrap());
        }
        if let SortResponse::Locked { structural_revision } = outcome && to_host {
            return sort_repair_keys(batch, |first_ts,keys| {
                send_room_message(Msg::SortRepairRequest { sheet: batch.plan.sheet, first_ts, structural_revision, keys }, MAX_PLAIN_LINE, &mut send, || {})
            }) && send(serde_json::to_string(&Msg::SortRepairDone { first_ts: batch.plan.first_ts }).unwrap());
        }
    }
    ordinary_sort_frames(batch, to_host, batched, send)
}

struct RoomRoster {
    host_site: u32,
    next_conn_id: u64,
    peers: HashMap<u32, (u64, LiveSender, Weak<TcpStream>)>,
    senders_snapshot: Arc<[(u32, LiveSender)]>,
    connecting: HashMap<u32, (u64, Weak<TcpStream>)>,
    names: HashMap<u32, (Arc<str>, u8)>,
    auth_hashes: HashMap<u32, [u8; 32]>,
    /// 已入房成员的统一有效协议能力（由协议代际与可选传输字段推导；取代原先 9 张独立开关映射表）。
    peer_caps: HashMap<u32, (u64, sheetcore::sync::ProtocolCapabilities)>,
}

fn sha256_bytes(input: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(input);
    let digest = h.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

fn clean_member_name(raw: &str, site: u32) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(32)
        .collect();
    if cleaned.is_empty() {
        format!("用户#{site}")
    } else {
        cleaned
    }
}

impl RoomRoster {
    fn new(host_site: u32, host_name: String) -> Self {
        let mut names = HashMap::new();
        let canonical = clean_member_name(&host_name, host_site);
        names.insert(host_site, (Arc::<str>::from(canonical), (host_site % 7) as u8));
        Self {
            host_site,
            next_conn_id: 0,
            peers: HashMap::new(),
            senders_snapshot: Arc::from([]),
            connecting: HashMap::new(),
            names,
            auth_hashes: HashMap::new(),
            peer_caps: HashMap::new(),
        }
    }

    fn refresh_senders_snapshot(&mut self) {
        let snap: Vec<(u32, LiveSender)> = self
            .peers
            .iter()
            .map(|(&s, (_, ptx, _))| (s, ptx.clone()))
            .collect();
        self.senders_snapshot = Arc::from(snap);
    }

    /// 单锁零分配光标路由查询：一次加锁返回规范化 `Arc<str>` 显示名与只读在线 sender 快照。
    fn cursor_route(&self, site: u32) -> (Arc<str>, Arc<[(u32, LiveSender)]>) {
        let name = self
            .names
            .get(&site)
            .map(|(n, _)| Arc::clone(n))
            .unwrap_or_else(|| Arc::<str>::from(format!("用户#{site}")));
        (name, Arc::clone(&self.senders_snapshot))
    }

    fn set_peer_caps(
        &mut self,
        site: u32,
        conn_id: u64,
        caps: sheetcore::sync::ProtocolCapabilities,
    ) {
        self.peer_caps.insert(site, (conn_id, caps));
    }

    fn peer_has_cap(
        &self,
        site: u32,
        conn_id: u64,
        check: impl Fn(&sheetcore::sync::ProtocolCapabilities) -> bool,
    ) -> bool {
        self.peer_caps
            .get(&site)
            .is_some_and(|(id, caps)| *id == conn_id && check(caps))
    }

    fn all_peers_have_cap(
        &self,
        check: impl Fn(&sheetcore::sync::ProtocolCapabilities) -> bool,
    ) -> bool {
        self.peers
            .iter()
            .all(|(&site, &(conn_id, ..))| self.peer_has_cap(site, conn_id, &check))
    }

    fn has_mixed_protocol_peer(&self) -> bool {
        self.peers.iter().any(|(&site, &(conn_id, ..))| {
            self.peer_caps.get(&site).is_some_and(|(id, caps)| {
                *id == conn_id && caps.protocol_gen != sheetcore::sync::PROTOCOL_GEN_CURRENT
            })
        })
    }

    fn unique_name_for(&self, site: u32, raw: &str) -> String {
        let base = clean_member_name(raw, site);
        let taken = |cand: &str| {
            self.names
                .iter()
                .any(|(s, (n, _))| *s != site && n.as_ref() == cand)
        };
        if !taken(&base) {
            return base;
        }
        let suffixed = format!("{base}#{site}");
        if !taken(&suffixed) {
            return suffixed;
        }
        let mut idx = 2u32;
        loop {
            let cand = format!("{base}#{site}-{idx}");
            if !taken(&cand) {
                return cand;
            }
            idx = idx.saturating_add(1);
        }
    }

    fn name_of(&self, site: u32) -> String {
        self.names
            .get(&site)
            .map(|(n, _)| n.to_string())
            .unwrap_or_else(|| format!("用户#{site}"))
    }

    fn admit(
        &mut self,
        site: u32,
        raw_name: &str,
        auth: &str,
        stream: &Arc<TcpStream>,
    ) -> Result<(u64, String, Vec<(u32, String, u8)>, Option<Arc<TcpStream>>), &'static str> {
        if site == 0 || site == self.host_site {
            return Err("站点标识冲突，请重新加入协作会话");
        }
        let auth_hash = (!auth.trim().is_empty()).then(|| sha256_bytes(auth.as_bytes()));
        if let Some(expected) = self.auth_hashes.get(&site) {
            if auth_hash != Some(*expected) {
                return Err("历史站点标识已被绑定，不能冒用其他成员身份");
            }
        }
        let mut evicted_stream = None;
        if self.peers.contains_key(&site) || self.connecting.contains_key(&site) {
            let can_evict_stale = auth_hash.is_some()
                && self.auth_hashes.get(&site).copied() == auth_hash;
            if !can_evict_stale {
                return Err("站点标识冲突，请重新加入协作会话");
            }
            if let Some((_, _, old_w)) = self.peers.remove(&site) {
                evicted_stream = old_w.upgrade();
                self.refresh_senders_snapshot();
            }
            if let Some((_, old_w)) = self.connecting.remove(&site)
                && evicted_stream.is_none()
            {
                evicted_stream = old_w.upgrade();
            }
        } else if let Some(h) = auth_hash {
            self.auth_hashes.insert(site, h);
        }
        let known: Vec<(u32, String, u8)> = self
            .names
            .iter()
            .map(|(s, (n, c))| (*s, n.to_string(), *c))
            .collect();
        let canonical = self.unique_name_for(site, raw_name);
        let color = (site % 7) as u8;
        self.next_conn_id = self.next_conn_id.wrapping_add(1).max(1);
        let conn_id = self.next_conn_id;
        self.connecting.insert(site, (conn_id, Arc::downgrade(stream)));
        self.names
            .insert(site, (Arc::<str>::from(canonical.as_str()), color));
        Ok((conn_id, canonical, known, evicted_stream))
    }

    fn finish_admit(
        &mut self,
        site: u32,
        conn_id: u64,
        tx: LiveSender,
        stream: &Arc<TcpStream>,
    ) -> Vec<LiveSender> {
        if self.connecting.get(&site).is_some_and(|(id, _)| *id == conn_id) {
            self.connecting.remove(&site);
            self.peers.insert(site, (conn_id, tx, Arc::downgrade(stream)));
            self.refresh_senders_snapshot();
        }
        self.peers
            .iter()
            .filter(|(s, _)| **s != site)
            .map(|(_, (_, ptx, _))| ptx.clone())
            .collect()
    }

    fn rename_member(&mut self, site: u32, raw_name: &str) -> String {
        let canonical = self.unique_name_for(site, raw_name);
        let color = (site % 7) as u8;
        self.names
            .insert(site, (Arc::<str>::from(canonical.as_str()), color));
        canonical
    }

    fn remove_member(&mut self, site: u32, conn_id: u64) -> Option<Vec<LiveSender>> {
        let matched_connecting = self
            .connecting
            .get(&site)
            .is_some_and(|(id, _)| *id == conn_id);
        let matched_peer = self.peers.get(&site).is_some_and(|(id, ..)| *id == conn_id);
        if !matched_connecting && !matched_peer {
            return None;
        }
        if matched_connecting {
            self.connecting.remove(&site);
        }
        if site != self.host_site {
            if matched_peer {
                self.peers.remove(&site);
                self.refresh_senders_snapshot();
            }
            self.peer_caps.remove(&site);
            self.names.remove(&site);
        }
        Some(self.peers.values().map(|(_, ptx, _)| ptx.clone()).collect())
    }

    fn split_pivot_sync_senders(&self, exclude: Option<u32>) -> (Vec<LiveSender>, Vec<LiveSender>) {
        let mut pivot = Vec::new();
        let mut legacy = Vec::new();
        for (&site, &(conn_id, ref ptx, _)) in &self.peers {
            if Some(site) == exclude {
                continue;
            }
            if self.peer_has_cap(site, conn_id, |c| c.pivot_sync) {
                pivot.push(ptx.clone());
            } else {
                legacy.push(ptx.clone());
            }
        }
        (pivot, legacy)
    }

    fn other_senders(&self, exclude: Option<u32>) -> Vec<LiveSender> {
        self.peers
            .iter()
            .filter(|(s, _)| Some(**s) != exclude)
            .map(|(_, (_, ptx, _))| ptx.clone())
            .collect()
    }

    fn all_senders(&self) -> Vec<LiveSender> {
        self.peers.values().map(|(_, ptx, _)| ptx.clone()).collect()
    }

    fn sender_of(&self, site: u32) -> Option<LiveSender> {
        self.peers.get(&site).map(|(_, ptx, _)| ptx.clone())
    }
}

struct ActivePeerDownload {
    peer_site: u32,
    manifest: crate::update::SignedManifest,
    file: std::fs::File,
    part_path: std::path::PathBuf,
    prefix_hash: crate::update::PrefixSha256,
    written: u64,
    last_pct: u64,
}

fn accept_incoming_update_slice(
    dl_slot: &Arc<Mutex<Option<ActivePeerDownload>>>,
    evt_tx: &EvtTx,
    from_site: u32,
    version: &str,
    offset: u64,
    total: u64,
    data_b64: &str,
    raw_data: &[u8],
    done: bool,
) {
    if total == 0 && done {
        let mut g = dl_slot.lock().unwrap_or_else(|e| e.into_inner());
        if g.as_ref()
            .is_some_and(|dl| dl.peer_site == from_site && dl.manifest.version == version)
            && let Some(dl) = g.take()
        {
            drop(dl.file);
            let _ = std::fs::remove_file(&dl.part_path);
            let _ = evt_tx.send(NetEvent::PeerUpdateFailed(
                "供种节点当前繁忙，请稍后重试".into(),
            ));
        }
        return;
    }
    let decoded_b64;
    let chunk: &[u8] = if !raw_data.is_empty() || data_b64.is_empty() {
        raw_data
    } else {
        let Some(bytes) = sheetcore::wire::b64_decode(data_b64) else {
            let mut g = lock_unpoison(dl_slot);
            if g.as_ref()
                .is_some_and(|dl| dl.peer_site == from_site && dl.manifest.version == version)
                && let Some(dl) = g.take()
            {
                drop(dl.file);
                let _ = std::fs::remove_file(&dl.part_path);
                let _ = evt_tx.send(NetEvent::PeerUpdateFailed("更新分片解码失败".into()));
            }
            return;
        };
        decoded_b64 = bytes;
        &decoded_b64
    };

    let finished = {
        let mut g = dl_slot.lock().unwrap_or_else(|e| e.into_inner());
        let Some(dl) = g.as_mut() else {
            return;
        };
        if dl.peer_site != from_site || dl.manifest.version != version {
            return;
        }
        if offset != dl.written
            || total < dl.manifest.size
            || total > 256 * 1024 * 1024 + 16_384
            || dl.written.saturating_add(chunk.len() as u64) > total
        {
            let bad = g.take().unwrap();
            drop(bad.file);
            let _ = std::fs::remove_file(&bad.part_path);
            let _ = evt_tx.send(NetEvent::PeerUpdateFailed("更新数据偏移或大小异常".into()));
            return;
        }
        if dl.file.write_all(&chunk).is_err() {
            let bad = g.take().unwrap();
            drop(bad.file);
            let _ = std::fs::remove_file(&bad.part_path);
            let _ = evt_tx.send(NetEvent::PeerUpdateFailed("写入本地更新缓存失败".into()));
            return;
        }
        dl.prefix_hash.update(&chunk);
        dl.written += chunk.len() as u64;
        let pct = (dl.written.saturating_mul(100)) / total.max(1);
        if done || pct >= dl.last_pct.saturating_add(2) {
            dl.last_pct = pct;
            let _ = evt_tx.send(NetEvent::PeerUpdateProgress {
                received: dl.written,
                total,
            });
        }
        if done {
            if dl.written != total {
                let bad = g.take().unwrap();
                drop(bad.file);
                let _ = std::fs::remove_file(&bad.part_path);
                let _ = evt_tx.send(NetEvent::PeerUpdateFailed("更新包未完整接收".into()));
                return;
            }
            g.take()
        } else {
            None
        }
    };

    if let Some(mut completed) = finished {
        let _ = completed.file.flush();
        drop(completed.file);
        let streamed_sha = completed.prefix_hash.finalize_hex();
        let evt_tx = evt_tx.clone();
        spawn_collecting_thread(move || {
            match crate::update::verify_and_finalize_staged_exe_with_sha(
                &completed.part_path,
                &completed.manifest,
                streamed_sha.as_deref(),
            ) {
                Ok(()) => {
                    let verified_path = completed.part_path.with_extension("verified.exe");
                    let _ = std::fs::remove_file(&verified_path);
                    match std::fs::rename(&completed.part_path, &verified_path) {
                        Ok(()) => {
                            let _ = evt_tx.send(NetEvent::PeerUpdateReady {
                                version: completed.manifest.version,
                                verified_exe: verified_path,
                            });
                        }
                        Err(e) => {
                            let _ = std::fs::remove_file(&completed.part_path);
                            let _ = evt_tx.send(NetEvent::PeerUpdateFailed(format!(
                                "保存已验证更新包失败：{e}"
                            )));
                        }
                    }
                }
                Err(e) => {
                    let _ = std::fs::remove_file(&completed.part_path);
                    let _ = evt_tx.send(NetEvent::PeerUpdateFailed(e));
                }
            }
        });
    }
}

#[derive(Default)]
struct WakeSlot {
    ctx: Option<eframe::egui::Context>,
    missed_wake: bool,
}

#[derive(Clone)]
struct EvtTx {
    tx: Sender<NetEvent>,
    pending_host_writes: Option<Arc<AtomicU64>>,
    wake: Arc<Mutex<WakeSlot>>,
    t0: std::time::Instant,
    last_cursor_wake_ms: Arc<AtomicU64>,
    last_snap_wake_ms: Arc<AtomicU64>,
}

impl EvtTx {
    fn new(tx: Sender<NetEvent>, hosting: bool) -> (Self, Arc<Mutex<WakeSlot>>) {
        let wake = Arc::new(Mutex::new(WakeSlot::default()));
        (
            Self {
                tx,
                pending_host_writes: hosting.then(Default::default),
                wake: wake.clone(),
                t0: std::time::Instant::now(),
                last_cursor_wake_ms: Arc::new(AtomicU64::new(0)),
                last_snap_wake_ms: Arc::new(AtomicU64::new(0)),
            },
            wake,
        )
    }

    fn notify_wake(&self) {
        let ctx = if let Ok(mut guard) = self.wake.lock() {
            if let Some(ctx) = guard.ctx.as_ref() {
                Some(ctx.clone())
            } else {
                guard.missed_wake = true;
                None
            }
        } else {
            None
        };
        if let Some(ctx) = ctx {
            ctx.request_repaint();
        }
    }

    fn send(&self, ev: NetEvent) -> Result<(), std::sync::mpsc::SendError<NetEvent>> {
        // Reserve before send while the room's commit is still ordered.
        // The UI thread can receive and apply an event immediately.
        if let Some(pending) = &self.pending_host_writes {
            let units = ev.host_write_units();
            if units != 0 {
                pending.fetch_add(units, Ordering::Release);
            }
        }
        let res = self.tx.send(ev);
        if let Err(err) = &res && let Some(pending) = &self.pending_host_writes {
            pending.fetch_sub(err.0.host_write_units(), Ordering::AcqRel);
        }
        if res.is_ok() {
            self.notify_wake();
        }
        res
    }

    /// 立即入队光标事件（保证单测零延迟可见），但将 UI 帧重绘唤醒限频在 60Hz（16ms）以内。
    fn send_cursor(&self, ev: NetEvent) -> Result<(), std::sync::mpsc::SendError<NetEvent>> {
        let res = self.tx.send(ev);
        if res.is_ok() {
            let wake_action = if let Ok(mut guard) = self.wake.lock() {
                if let Some(ctx) = guard.ctx.as_ref() {
                    let now = self.t0.elapsed().as_millis() as u64 + 1;
                    let prev = self.last_cursor_wake_ms.load(Ordering::Relaxed);
                    if now.saturating_sub(prev) >= 16 {
                        self.last_cursor_wake_ms.store(now, Ordering::Relaxed);
                        Some((ctx.clone(), None))
                    } else {
                        Some((ctx.clone(), Some(Duration::from_millis(16))))
                    }
                } else {
                    guard.missed_wake = true;
                    None
                }
            } else {
                None
            };
            if let Some((ctx, delay)) = wake_action {
                match delay {
                    None => ctx.request_repaint(),
                    Some(d) => ctx.request_repaint_after(d),
                }
            }
        }
        res
    }

    /// 初始快照分片到达时合并 UI 唤醒（32ms 节流），消除 740 次 `request_repaint()` 风暴。
    fn send_snapshot_batch(&self, ev: NetEvent) -> Result<(), std::sync::mpsc::SendError<NetEvent>> {
        let res = self.tx.send(ev);
        if res.is_ok() {
            let wake_ctx = if let Ok(mut guard) = self.wake.lock() {
                if let Some(ctx) = guard.ctx.as_ref() {
                    let now = self.t0.elapsed().as_millis() as u64 + 1;
                    let prev = self.last_snap_wake_ms.load(Ordering::Relaxed);
                    if now.saturating_sub(prev) >= 32 {
                        self.last_snap_wake_ms.store(now, Ordering::Relaxed);
                        Some(ctx.clone())
                    } else {
                        None
                    }
                } else {
                    guard.missed_wake = true;
                    None
                }
            } else {
                None
            };
            if let Some(ctx) = wake_ctx {
                ctx.request_repaint();
            }
        }
        res
    }
}

type SharedStyles = SharedGrid<sheetcore::style::CellStyle>;

#[derive(Default)]
struct StructureProgress {
    seen: usize,
    // The host may apply an edit to B before the UI polls an earlier edit to A.
    // Publishing a global revision must wait until all preceding edits were seen.
    applied_out_of_order: std::collections::BTreeSet<usize>,
}

impl StructureProgress {
    fn consume(&mut self, count: usize) {
        self.seen += count;
        while self.applied_out_of_order.remove(&self.seen) { self.seen += 1; }
    }
}

type SeqKey = (usize, u32, u32);
type SeqMap = immutable_chunkmap::map::MapM<SeqKey, u64>;
type AxisSeqTable = HashMap<usize, BTreeMap<u32, (Option<sheetcore::style::CellStyle>, u64)>>;
const MAX_WATERMARK_META_LOG: usize = 10_000;
const DELTA_MERGE_COMPACT_SLACK: usize = 2_048;
const MAX_STRUCT_HISTORY: usize = MAX_WATERMARK_META_LOG;
type MergeWatermarkLog = std::collections::VecDeque<(u64, usize, u32, u32, u32, u32, bool)>;
type SheetMetaWatermarkLog = std::collections::VecDeque<(u64, usize, sheetcore::sync::SheetMetaKind)>;
pub(super) type DeltaMergeLog = std::collections::VecDeque<(usize, u32, u32, u32, u32, bool)>;
pub(super) type HostMetaLog = std::collections::VecDeque<(usize, sheetcore::sync::SheetMetaKind)>;

/// Bounded monotonic structural history log for 72h host rooms.
///
/// `len()` always returns the cumulative monotonic `structure_revision` (`base_rev + items.len()`),
/// while retaining at most `MAX_STRUCT_HISTORY` recent structural operations in a ring `VecDeque`.
/// Watermark rejoins / conflict checks predating `base_rev` cleanly degrade to full snapshot/resync.
#[derive(Clone, Default)]
pub(super) struct HostStructHistory {
    base_rev: usize,
    items: std::collections::VecDeque<(usize, sheetcore::structural::Structural)>,
}

impl HostStructHistory {
    #[inline]
    pub(super) fn len(&self) -> usize {
        self.base_rev.saturating_add(self.items.len())
    }

    #[inline]
    pub(super) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub(super) fn base_rev(&self) -> usize {
        self.base_rev
    }

    #[cfg(test)]
    #[inline]
    pub(super) fn retained_len(&self) -> usize {
        self.items.len()
    }

    pub(super) fn push(&mut self, item: (usize, sheetcore::structural::Structural)) {
        self.push_with_cap(item, MAX_STRUCT_HISTORY);
    }

    fn push_with_cap(&mut self, item: (usize, sheetcore::structural::Structural), cap: usize) {
        let cap = cap.max(1);
        while self.items.len() >= cap {
            self.items.pop_front();
            self.base_rev = self.base_rev.saturating_add(1);
        }
        self.items.push_back(item);
    }

    pub(super) fn since_iter(
        &self,
        rev: usize,
    ) -> Option<impl Iterator<Item = &(usize, sheetcore::structural::Structural)> + '_> {
        if rev < self.base_rev || rev > self.len() {
            return None;
        }
        Some(self.items.iter().skip(rev - self.base_rev))
    }

    pub(super) fn since_vec(
        &self,
        rev: usize,
    ) -> Option<Vec<(usize, sheetcore::structural::Structural)>> {
        self.since_iter(rev).map(|it| it.cloned().collect())
    }

    pub(super) fn iter_mut(
        &mut self,
    ) -> std::collections::vec_deque::IterMut<'_, (usize, sheetcore::structural::Structural)> {
        self.items.iter_mut()
    }

    pub(super) fn clear_for_drop(&mut self) {
        self.items.clear();
        self.items.shrink_to_fit();
    }
}

pub(super) fn push_bounded_meta_log(
    log: &mut HostMetaLog,
    sheet: usize,
    kind: sheetcore::sync::SheetMetaKind,
) {
    while log.len() >= MAX_WATERMARK_META_LOG {
        log.pop_front();
    }
    log.push_back((sheet, kind));
}

pub(super) fn compact_and_cap_delta_merges_with_limit(
    dm: &mut DeltaMergeLog,
    limit: usize,
) -> bool {
    let limit = limit.max(1);
    if dm.len() <= limit {
        return false;
    }
    let mut seen: std::collections::HashSet<(usize, u32, u32, u32, u32)> =
        std::collections::HashSet::with_capacity(dm.len().min(limit));
    let mut compacted_rev = Vec::with_capacity(dm.len().min(limit));
    for &(sh, r1, c1, r2, c2, on) in dm.iter().rev() {
        if seen.insert((sh, r1, c1, r2, c2)) {
            compacted_rev.push((sh, r1, c1, r2, c2, on));
        }
    }
    compacted_rev.reverse();
    dm.clear();
    dm.extend(compacted_rev);
    let mut evicted = false;
    while dm.len() > limit {
        dm.pop_front();
        evicted = true;
    }
    evicted
}

pub(super) fn compact_and_cap_delta_merges(dm: &mut DeltaMergeLog) -> bool {
    compact_and_cap_delta_merges_with_limit(dm, MAX_WATERMARK_META_LOG)
}

pub(super) fn maybe_compact_delta_merges(dm: &mut DeltaMergeLog) -> bool {
    if dm.len() > MAX_WATERMARK_META_LOG + DELTA_MERGE_COMPACT_SLACK {
        compact_and_cap_delta_merges(dm)
    } else {
        false
    }
}

pub(super) fn push_bounded_delta_merge(
    dm: &mut DeltaMergeLog,
    entry: (usize, u32, u32, u32, u32, bool),
) -> bool {
    dm.push_back(entry);
    maybe_compact_delta_merges(dm)
}

/// Spawn a worker thread wrapped in `CollectThreadHeapGuard` declared *outside* `f()` so
/// every closure-captured `Arc` and local allocation is dropped *before* `mi_collect(true)`
/// reclaims thread-local and abandoned mimalloc segments.
pub(super) fn spawn_collecting_thread<F>(f: F)
where
    F: FnOnce() + Send + 'static,
{
    std::thread::spawn(move || {
        let _guard = crate::recalc_sched::CollectThreadHeapGuard;
        f();
    });
}

fn spawn_named_collecting_thread<F>(name: &str, f: F) -> std::io::Result<std::thread::JoinHandle<()>>
where
    F: FnOnce() + Send + 'static,
{
    std::thread::Builder::new().name(name.into()).spawn(move || {
        let _guard = crate::recalc_sched::CollectThreadHeapGuard;
        f();
    })
}

/// O(log N) binary partition point over a `VecDeque`'s two contiguous ring slices.
#[inline]
fn deque_partition_point<T>(
    d: &std::collections::VecDeque<T>,
    pred: impl Fn(&T) -> bool,
) -> usize {
    let (a, b) = d.as_slices();
    let pa = a.partition_point(&pred);
    if pa < a.len() {
        pa
    } else {
        a.len() + b.partition_point(&pred)
    }
}

const SEQ_LOG_CHUNK_SIZE: usize = 1024;

/// 按 `seq` 单调追加的分块 CoW 变更日志：
/// - `clone()` 为严格 `O(1)`（仅增加外层 `Arc` 引用计数）；
/// - 写时仅对尾块执行 CoW（<= 1024 项），避免快照存在时复制整条历史；
/// - 增量恢复通过两级 `partition_point` 切片直达 `seq > resume_watermark`，复杂度 `O(log N + Δ)`。
#[derive(Clone, Debug)]
struct SeqLog {
    chunks: Arc<Vec<Arc<Vec<(u64, SeqKey)>>>>,
    len: usize,
}

impl Default for SeqLog {
    fn default() -> Self {
        Self {
            chunks: Arc::new(Vec::new()),
            len: 0,
        }
    }
}

impl SeqLog {
    fn clear(&mut self) {
        self.chunks = Arc::new(Vec::new());
        self.len = 0;
    }

    fn push(&mut self, seq: u64, key: SeqKey) {
        let chunks = Arc::make_mut(&mut self.chunks);
        let need_new = chunks
            .last()
            .is_none_or(|c| c.len() >= SEQ_LOG_CHUNK_SIZE);
        if need_new {
            let mut next = Vec::with_capacity(64);
            next.push((seq, key));
            chunks.push(Arc::new(next));
        } else {
            let tail = Arc::make_mut(chunks.last_mut().unwrap());
            tail.push((seq, key));
        }
        self.len += 1;
    }

    fn since(&self, after_seq: u64) -> impl Iterator<Item = (u64, SeqKey)> + '_ {
        let start_chunk = self
            .chunks
            .partition_point(|ch| ch.last().is_some_and(|(s, _)| *s <= after_seq));
        self.chunks[start_chunk..]
            .iter()
            .enumerate()
            .flat_map(move |(idx, ch)| {
                let start = if idx == 0 {
                    ch.partition_point(|(s, _)| *s <= after_seq)
                } else {
                    0
                };
                ch[start..].iter().copied()
            })
    }

    /// 同一单元格被反复覆盖导致历史冗余过高时压缩重建，限制长会话内存上限。
    fn maybe_compact(&mut self, latest: &SeqMap) {
        if self.len <= latest.len().saturating_mul(4).max(16_384) {
            return;
        }
        let mut entries: Vec<(u64, SeqKey)> =
            latest.range(..).map(|(&k, &seq)| (seq, k)).collect();
        entries.sort_unstable_by_key(|&(seq, _)| seq);
        let total = entries.len();
        let mut chunks = Vec::with_capacity(total.div_ceil(SEQ_LOG_CHUNK_SIZE));
        for part in entries.chunks(SEQ_LOG_CHUNK_SIZE) {
            chunks.push(Arc::new(part.to_vec()));
        }
        self.chunks = Arc::new(chunks);
        self.len = total;
    }
}

fn shift_seq_map_batch(
    map: &mut SeqMap,
    sheet: usize,
    batch: &sheetcore::sync::StructuralBatch,
) {
    if batch.is_empty() || map.len() == 0 {
        return;
    }
    let last = (sheet, u32::MAX, u32::MAX);
    let has_rows = batch.has_row_ops();
    let has_cols = batch.has_col_ops();
    let first_probe = if has_rows && !has_cols {
        (sheet, batch.min_row_at().unwrap_or(0), 0)
    } else {
        (sheet, 0, 0)
    };
    if map.range(first_probe..=last).next().is_none() {
        return;
    }
    if has_rows && !has_cols {
        let has_before = map.range(..first_probe).next().is_some();
        let has_after = sheet
            .checked_add(1)
            .is_some_and(|ns| map.range((ns, 0, 0)..).next().is_some());
        if !has_before && !has_after {
            let mut moved = Vec::new();
            for (&key, &seq) in map.range(first_probe..=last) {
                if let Some((r, c)) = batch.map_coord(key.1, key.2) {
                    moved.push(((sheet, r, c), seq));
                }
            }
            *map = if moved.is_empty() {
                SeqMap::new()
            } else {
                SeqMap::new().insert_many(moved)
            };
            return;
        }
    }
    let mut removed_keys = Vec::new();
    let mut moved = Vec::new();
    {
        let mut collect = |first, range_last| {
            for (&key, &seq) in map.range(first..=range_last) {
                removed_keys.push(key);
                if let Some((r, c)) = batch.map_coord(key.1, key.2) {
                    moved.push(((sheet, r, c), seq));
                }
            }
        };
        if has_rows && !has_cols {
            collect(first_probe, last);
        } else if !has_rows && has_cols {
            let min_c = batch.min_col_at().unwrap_or(0);
            if min_c == 0 {
                collect((sheet, 0, 0), last);
            } else {
                let mut from = 0u32;
                while let Some((&(_, row, _), _)) = map.range((sheet, from, 0)..=last).next() {
                    collect((sheet, row, min_c), (sheet, row, u32::MAX));
                    let Some(next) = row.checked_add(1) else {
                        break;
                    };
                    from = next;
                }
            }
        } else {
            collect((sheet, 0, 0), last);
        }
    }
    if removed_keys.len() > 64 {
        let without = map.remove_many(removed_keys);
        *map = if moved.is_empty() {
            without
        } else {
            without.insert_many(moved)
        };
    } else {
        for key in &removed_keys {
            map.remove_cow(key);
        }
        for (key, seq) in moved {
            map.insert_cow(key, seq);
        }
    }
}

fn shift_seq_map(map: &mut SeqMap, sheet: usize, op: &sheetcore::structural::Structural) {
    use sheetcore::structural::Structural::*;
    let source = map.clone();
    let mut moved = Vec::new();
    let mut shift = |first, last| {
        for (&key, &seq) in source.range(first..=last) {
            map.remove_cow(&key);
            if let Some((r, c)) = sheetcore::sync::shift_structural_coord(key.1, key.2, op) {
                moved.push(((sheet, r, c), seq));
            }
        }
    };
    let last = (sheet, u32::MAX, u32::MAX);
    match *op {
        InsertRows { at, .. } | DeleteRows { at, .. } => shift((sheet, at, 0), last),
        InsertCols { at: 0, .. } | DeleteCols { at: 0, .. } => shift((sheet, 0, 0), last),
        InsertCols { at, .. } | DeleteCols { at, .. } => {
            let mut from = 0;
            while let Some((&(_, row, _), _)) = source.range((sheet, from, 0)..=last).next() {
                shift((sheet, row, at), (sheet, row, u32::MAX));
                let Some(next) = row.checked_add(1) else {
                    break;
                };
                from = next;
            }
        }
    }
    for (key, seq) in moved {
        map.insert_cow(key, seq);
    }
}

fn permute_seq_map(
    map: &mut SeqMap,
    sheet: usize,
    axis: sheetcore::refs::Axis,
    from: u32,
    n: u32,
    at: u32,
) {
    let lo = from.min(at);
    let hi = from
        .saturating_add(n)
        .max(at.saturating_add(n))
        .saturating_sub(1);
    let source = map.clone();
    let mut moved = Vec::new();
    let mut permute = |first, last| {
        for (&key, &seq) in source.range(first..=last) {
            map.remove_cow(&key);
            if let Some((r, c)) =
                sheetcore::sync::permute_axis_coord(key.1, key.2, axis, from, n, at)
            {
                moved.push(((sheet, r, c), seq));
            }
        }
    };
    match axis {
        sheetcore::refs::Axis::Row => permute((sheet, lo, 0), (sheet, hi, u32::MAX)),
        sheetcore::refs::Axis::Col => {
            let last = (sheet, u32::MAX, u32::MAX);
            let mut row_from = 0u32;
            while let Some((&(_, row, _), _)) = source.range((sheet, row_from, 0)..=last).next() {
                permute((sheet, row, lo), (sheet, row, hi));
                let Some(next) = row.checked_add(1) else {
                    break;
                };
                row_from = next;
            }
        }
    }
    for (key, seq) in moved {
        map.insert_cow(key, seq);
    }
}

const MAX_SAVE_CHECKPOINTS: usize = 8;

#[cfg(test)]
pub(crate) static PREPARED_PEER_FAST_INSTALLS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
#[cfg(test)]
pub(crate) static SNAPSHOT_PRIOR_OFFLOADS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// 后台在加入者监督线程中直接组装完成的列式工作簿快照，
/// 随 `PreparedSnapshotDone` 原子移交给 UI 线程。
#[derive(Clone)]
pub struct PreparedGuestSnapshot {
    pub sheets: Vec<sheetcore::Sheet>,
    pub styles: sheetcore::style::StyleTable,
    pub has_seed_styles: bool,
    pub merge_ops: Vec<(usize, u32, u32, u32, u32, bool)>,
    pub overlay_ops: Vec<Op>,
    /// 后台读线程预构建的 `Peer::cells`（含 `BaselineBook` 与全部 post-seed `overlay_ops`）。
    /// 当安装后的工作簿元数据与预构建基线一致时，UI 线程 O(1) 移交，避免在 UI 线程重放 10 万+ op。
    pub prepared_cells: Option<sheetcore::sync::CellOps>,
    pub max_ts: u64,
    pub host_site: u32,
}

impl std::fmt::Debug for PreparedGuestSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let overlay_len = self
            .prepared_cells
            .as_ref()
            .map_or(self.overlay_ops.len(), |c| c.iter().count());
        f.debug_struct("PreparedGuestSnapshot")
            .field("sheets", &self.sheets.len())
            .field("overlay_ops", &overlay_len)
            .field("prepared_cells", &self.prepared_cells.is_some())
            .finish()
    }
}

impl PreparedGuestSnapshot {
    pub fn install(self, wb: &mut sheetcore::Workbook, peer: Option<&mut sheetcore::sync::Peer>) {
        // 先保留原工作簿 CoW 细胞页与样式页的 Arc 引用，使 `install_guest_snapshot_into_workbook`
        // 在 UI 线程仅递减引用计数，真正的大网格释放交由后台释放队列完成。
        let old_wb_pages: Vec<sheetcore::Sheet> = wb
            .sheets
            .iter()
            .filter(|sh| !sh.is_empty() || !sh.styles.is_empty())
            .map(sheetcore::Sheet::search_snapshot)
            .collect();

        let trivial_base_styles = wb.styles.is_empty()
            || (wb.styles.len() == 1
                && !self.styles.is_empty()
                && wb.styles.get(0) == self.styles.get(0)
                && wb.styles.theme_of(0) == Default::default()
                && wb.styles.pattern_of(0).is_none()
                && !wb.styles.quote_of(0));
        let used_direct_styles = self.has_seed_styles || trivial_base_styles;

        sheetcore::sync::install_guest_snapshot_into_workbook(
            wb,
            self.sheets,
            self.styles,
            self.has_seed_styles,
            &self.merge_ops,
        );

        let mut old_peer_cells: Option<sheetcore::sync::CellOps> = None;
        let mut discarded_prepared: Option<sheetcore::sync::CellOps> = None;
        if let Some(p) = peer {
            p.clock = p.clock.max(self.max_ts).max(1);
            let prev = std::mem::take(&mut p.cells);
            if !prev.is_empty() || prev.baseline().is_some() {
                old_peer_cells = Some(prev);
            }
            if let Some(prepared) = self.prepared_cells {
                let baseline_matches = prepared.baseline().is_some_and(|base| {
                    used_direct_styles
                        && base.biff8 == wb.biff8_source.is_some()
                        && base.sheets.len() == wb.sheets.len()
                        && base.sheets.iter().zip(&wb.sheets).all(|(b, w)| {
                            b.name == w.name
                                && b.dynamic_formula_declarations()
                                    == w.dynamic_formula_declarations()
                        })
                });
                if baseline_matches {
                    p.cells = prepared;
                    #[cfg(test)]
                    PREPARED_PEER_FAST_INSTALLS.fetch_add(1, Ordering::Relaxed);
                } else {
                    let base = BaselineBook::from_workbook(self.host_site.max(1), wb);
                    p.cells.set_baseline(base);
                    let sorted_ops: Vec<Arc<Op>> = prepared.values().cloned().collect();
                    if !sorted_ops.is_empty() {
                        p.apply_shared_batch(sorted_ops);
                    }
                    discarded_prepared = Some(prepared);
                }
            } else {
                let base = BaselineBook::from_workbook(self.host_site.max(1), wb);
                p.cells.set_baseline(base);
                if !self.overlay_ops.is_empty() {
                    p.apply_batch(self.overlay_ops);
                }
            }
        } else {
            discarded_prepared = self.prepared_cells;
        }

        if !old_wb_pages.is_empty() || old_peer_cells.is_some() || discarded_prepared.is_some() {
            #[cfg(test)]
            SNAPSHOT_PRIOR_OFFLOADS.fetch_add(1, Ordering::Relaxed);
            crate::recalc_sched::dispose_large_value((
                old_wb_pages,
                old_peer_cells,
                discarded_prepared,
            ));
        }
    }
}

#[derive(Clone, Debug)]
struct HostWatermark {
    seq: u64,
    /// Monotonic generation bumped on every `reset()` (`seed_snapshot` / teardown) so
    /// `HostSnapshotCache` keys never collide across snapshot re-seeds.
    seed_gen: u64,
    /// Split snapshot revisions: value-only edits bump `cells_rev` (keeping style & merge
    /// snapshot caches hot); style-only edits bump `styles_rev`; merge edits bump `merges_rev`;
    /// structural/sort/tx mutations bump all three.
    cells_rev: u64,
    styles_rev: u64,
    merges_rev: u64,
    /// Monotonic revision bumped ONLY on overlay-affecting mutations (styles, axis styles,
    /// merges, sheet metadata, structural shifts, room/pivot/shift transactions, formula
    /// additions/removals, saves, or clean->dirty transition). Plain cell value edits on
    /// an already-dirty workbook advance `seq` without invalidating cached `CellShiftOverlay`.
    overlay_rev: u64,
    /// Shared lock-free tag bumped whenever `overlay_rev`, `save_gen`, or `reset()` advances
    /// so `CellShiftHost::sync_app_overlay_state` can short-circuit in O(1) when the overlay
    /// cache is empty or already invalidated by a `Net` broadcast.
    overlay_tag: Arc<AtomicU64>,
    /// Tracks whether the host workbook was clean (`!wb.dirty`) at the last seed/save;
    /// the first subsequent cell edit transitions `host_clean` (`Some(true)` -> `Some(false)`)
    /// and therefore bumps `overlay_rev` once.
    clean_since_seed_or_save: bool,
    /// Monotonic counter incremented on every host `Saved` broadcast so `capture_intro`
    /// retries if an in-place save completes concurrently with overlay capture.
    save_gen: u64,
    /// A new snapshot can replace the path before its Saved receipt is polled.
    /// Invalidate outstanding legacy reads at both boundaries.
    readback_gen: u64,
    op_seqs: SeqMap,
    style_seqs: SeqMap,
    log_floor_seq: u64,
    op_log: SeqLog,
    style_log: SeqLog,
    axis_rows: Arc<AxisSeqTable>,
    axis_cols: Arc<AxisSeqTable>,
    cached_axis: Option<AxisStylesMap>,
    merges: Arc<MergeWatermarkLog>,
    /// 带单调水位序号的工作表元数据日志（批注、行高列宽、隐藏、冻结、超链接、筛选、工作表标签），
    /// 供水位增量重连精确补发断线期间的 `SheetMetaOp`。
    sheet_meta: Arc<SheetMetaWatermarkLog>,
    meta_floor_seq: u64,
    /// 最近几次保存原文件的 `(file_sha256, watermark_seq, structure_revision)` 检查点环，
    /// 使宿主保存后打开共享文件的同事仍可直接走 `O(Δ)` 水位增量入房而非退化为全量快照。
    checkpoints: Arc<std::collections::VecDeque<(String, u64, usize)>>,
}

impl Default for HostWatermark {
    fn default() -> Self {
        Self {
            seq: 1,
            seed_gen: 1,
            cells_rev: 1,
            styles_rev: 1,
            merges_rev: 1,
            overlay_rev: 1,
            overlay_tag: Arc::new(AtomicU64::new(1)),
            clean_since_seed_or_save: false,
            save_gen: 0,
            readback_gen: 0,
            op_seqs: SeqMap::new(),
            style_seqs: SeqMap::new(),
            log_floor_seq: 0,
            op_log: SeqLog::default(),
            style_log: SeqLog::default(),
            axis_rows: Arc::new(HashMap::new()),
            axis_cols: Arc::new(HashMap::new()),
            cached_axis: None,
            merges: Arc::new(std::collections::VecDeque::new()),
            sheet_meta: Arc::new(std::collections::VecDeque::new()),
            meta_floor_seq: 0,
            checkpoints: Arc::new(std::collections::VecDeque::new()),
        }
    }
}

impl HostWatermark {
    fn reset(&mut self) {
        let overlay_tag = self.overlay_tag.clone();
        let next_tag = overlay_tag.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        if next_tag == 0 {
            overlay_tag.store(1, Ordering::Release);
        }
        *self = Self {
            seed_gen: self.seed_gen.saturating_add(1).max(1),
            cells_rev: self.cells_rev.saturating_add(1).max(1),
            styles_rev: self.styles_rev.saturating_add(1).max(1),
            merges_rev: self.merges_rev.saturating_add(1).max(1),
            overlay_rev: self.overlay_rev.saturating_add(1).max(1),
            overlay_tag,
            readback_gen: self.readback_gen.wrapping_add(1),
            ..Self::default()
        };
    }

    fn record_checkpoint(&mut self, hash: String, wm_seq: u64, struct_rev: usize) {
        if hash.is_empty() {
            return;
        }
        let cps = Arc::make_mut(&mut self.checkpoints);
        cps.retain(|(h, _, _)| h != &hash);
        if cps.len() >= MAX_SAVE_CHECKPOINTS {
            cps.pop_front();
        }
        cps.push_back((hash, wm_seq.max(1), struct_rev));
    }

    fn record_readback_checkpoint(&mut self, generation: u64, hash: String, seq: u64, srev: usize) {
        // 迟启动的回读可能读到下次保存的完整文件，前后元数据一致也不能再绑定旧水位。
        if self.readback_gen == generation {
            self.record_checkpoint(hash, seq, srev);
        }
    }

    fn find_checkpoint(&self, hash: &str) -> Option<(u64, usize)> {
        if hash.is_empty() {
            return None;
        }
        self.checkpoints
            .iter()
            .rev()
            .find(|(h, _, _)| h == hash)
            .map(|&(_, wm, srev)| (wm, srev))
    }

    fn axis_styles_snapshot(&mut self) -> AxisStylesMap {
        if let Some(cached) = &self.cached_axis {
            return cached.clone();
        }
        let mut map = HashMap::new();
        let all_sheets: BTreeSet<usize> = self
            .axis_rows
            .keys()
            .chain(self.axis_cols.keys())
            .copied()
            .collect();
        for si in all_sheets {
            let mut sa = SheetAxisStyles::default();
            if let Some(rm) = self.axis_rows.get(&si) {
                for (&r, (st_opt, _)) in rm {
                    if let Some(st) = st_opt {
                        sa.rows.insert(r, Arc::new(st.clone()));
                    }
                }
            }
            if let Some(cm) = self.axis_cols.get(&si) {
                for (&c, (st_opt, _)) in cm {
                    if let Some(st) = st_opt {
                        sa.cols.insert(c, Arc::new(st.clone()));
                    }
                }
            }
            if !sa.rows.is_empty() || !sa.cols.is_empty() {
                map.insert(si, sa);
            }
        }
        let shared = Arc::new(map);
        self.cached_axis = Some(shared.clone());
        shared
    }

    fn current_overlay_tag(&self) -> u64 {
        self.overlay_tag.load(Ordering::Acquire).max(1)
    }

    fn bump_overlay_rev(&mut self) -> u64 {
        self.overlay_rev = self.overlay_rev.saturating_add(1);
        let next_tag = self.overlay_tag.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        if next_tag == 0 {
            self.overlay_tag.store(1, Ordering::Release);
        }
        self.overlay_rev
    }

    fn bump_seq_only(&mut self) -> u64 {
        self.seq = self.seq.saturating_add(1);
        self.bump_overlay_rev();
        self.clean_since_seed_or_save = false;
        self.seq
    }

    fn bump_all_snapshot_revs(&mut self) {
        self.cells_rev = self.cells_rev.saturating_add(1);
        self.styles_rev = self.styles_rev.saturating_add(1);
        self.merges_rev = self.merges_rev.saturating_add(1);
    }

    fn bump(&mut self) -> u64 {
        self.bump_all_snapshot_revs();
        self.bump_seq_only()
    }

    fn record_ops<'a>(&mut self, ops: impl IntoIterator<Item = &'a Op>) -> u64 {
        self.record_ops_with_overlay(ops, false)
    }

    /// Record ops into `op_seqs` right before `finalize_structural_barrier()` clears `op_log`.
    fn record_ops_for_barrier<'a>(&mut self, ops: impl IntoIterator<Item = &'a Op>) -> u64 {
        self.seq = self.seq.saturating_add(1);
        self.cells_rev = self.cells_rev.saturating_add(1);
        let seq = self.seq;
        if self.clean_since_seed_or_save {
            self.clean_since_seed_or_save = false;
            self.bump_overlay_rev();
        }
        let iter = ops.into_iter();
        if iter.size_hint().0 > 64 {
            let mut keys: Vec<SeqKey> = iter.map(|op| (op.sheet, op.row, op.col)).collect();
            if !keys.windows(2).all(|w| w[0] <= w[1]) {
                keys.sort_unstable();
            }
            self.op_seqs = self
                .op_seqs
                .insert_many(keys.into_iter().map(|k| (k, seq)));
        } else {
            for op in iter {
                self.op_seqs.insert_cow((op.sheet, op.row, op.col), seq);
            }
        }
        seq
    }

    fn record_style_keys_for_barrier(
        &mut self,
        count_hint: usize,
        keys: impl IntoIterator<Item = SeqKey>,
    ) -> u64 {
        let seq = self.bump_seq_only();
        self.styles_rev = self.styles_rev.saturating_add(1);
        let iter = keys.into_iter();
        if count_hint > 64 || iter.size_hint().0 > 64 {
            let mut batch: Vec<SeqKey> = Vec::with_capacity(count_hint.max(iter.size_hint().0));
            batch.extend(iter);
            if !batch.windows(2).all(|w| w[0] <= w[1]) {
                batch.sort_unstable();
            }
            self.style_seqs = self
                .style_seqs
                .insert_many(batch.into_iter().map(|k| (k, seq)));
        } else {
            for key in iter {
                self.style_seqs.insert_cow(key, seq);
            }
        }
        seq
    }

    fn record_ops_with_overlay<'a>(
        &mut self,
        ops: impl IntoIterator<Item = &'a Op>,
        touches_formula: bool,
    ) -> u64 {
        self.seq = self.seq.saturating_add(1);
        self.cells_rev = self.cells_rev.saturating_add(1);
        let seq = self.seq;
        if self.clean_since_seed_or_save || touches_formula {
            self.clean_since_seed_or_save = false;
            self.bump_overlay_rev();
        }
        for op in ops {
            let key = (op.sheet, op.row, op.col);
            if self.op_seqs.insert_cow(key, seq) != Some(seq) {
                self.op_log.push(seq, key);
            }
        }
        self.op_log.maybe_compact(&self.op_seqs);
        seq
    }

    fn record_styles(
        &mut self,
        sheet: usize,
        items: &[(u32, u32, sheetcore::style::CellStyle)],
    ) -> u64 {
        self.record_style_coords(sheet, items.iter().map(|&(r, c, _)| (r, c)))
    }

    fn record_style_coords(
        &mut self,
        sheet: usize,
        coords: impl IntoIterator<Item = (u32, u32)>,
    ) -> u64 {
        let seq = self.bump_seq_only();
        self.styles_rev = self.styles_rev.saturating_add(1);
        for (r, c) in coords {
            let key = (sheet, r, c);
            if self.style_seqs.insert_cow(key, seq) != Some(seq) {
                self.style_log.push(seq, key);
            }
        }
        self.style_log.maybe_compact(&self.style_seqs);
        seq
    }

    fn record_sort(&mut self, batch: &SortBatch) -> u64 {
        let seq = self.bump();
        for op in &batch.ops {
            let key = (op.sheet, op.row, op.col);
            if self.op_seqs.insert_cow(key, seq) != Some(seq) {
                self.op_log.push(seq, key);
            }
        }
        for &(r, c, _) in &batch.styles {
            let key = (batch.plan.sheet, r, c);
            if self.style_seqs.insert_cow(key, seq) != Some(seq) {
                self.style_log.push(seq, key);
            }
        }
        self.op_log.maybe_compact(&self.op_seqs);
        self.style_log.maybe_compact(&self.style_seqs);
        seq
    }

    fn record_axis(&mut self, sheet: usize, patch: &AxisStylePatch) -> u64 {
        let seq = self.bump_seq_only();
        self.cached_axis = None;
        if !patch.rows.is_empty() {
            let rm = Arc::make_mut(&mut self.axis_rows).entry(sheet).or_default();
            for (r, st) in &patch.rows {
                rm.insert(*r, (st.clone(), seq));
            }
        }
        if !patch.cols.is_empty() {
            let cm = Arc::make_mut(&mut self.axis_cols).entry(sheet).or_default();
            for (c, st) in &patch.cols {
                cm.insert(*c, (st.clone(), seq));
            }
        }
        seq
    }

    fn authoritative_axis_revert(&self, sheet: usize, patch: &AxisStylePatch) -> AxisStylePatch {
        let rows = patch
            .rows
            .iter()
            .map(|(r, _)| {
                let prev = self
                    .axis_rows
                    .get(&sheet)
                    .and_then(|m| m.get(r))
                    .and_then(|(st, _)| st.clone());
                (*r, prev)
            })
            .collect();
        let cols = patch
            .cols
            .iter()
            .map(|(c, _)| {
                let prev = self
                    .axis_cols
                    .get(&sheet)
                    .and_then(|m| m.get(c))
                    .and_then(|(st, _)| st.clone());
                (*c, prev)
            })
            .collect();
        AxisStylePatch { rows, cols }
    }

    fn record_merge(&mut self, sheet: usize, rect: (u32, u32, u32, u32), on: bool) -> u64 {
        let seq = self.bump_seq_only();
        self.merges_rev = self.merges_rev.saturating_add(1);
        let log = Arc::make_mut(&mut self.merges);
        if log.len() >= MAX_WATERMARK_META_LOG
            && let Some(evicted) = log.pop_front()
        {
            self.meta_floor_seq = self.meta_floor_seq.max(evicted.0);
        }
        log.push_back((seq, sheet, rect.0, rect.1, rect.2, rect.3, on));
        seq
    }

    fn record_sheet_meta(&mut self, sheet: usize, kind: sheetcore::sync::SheetMetaKind) -> u64 {
        let seq = self.bump_seq_only();
        if matches!(kind, sheetcore::sync::SheetMetaKind::SheetTab(_)) {
            self.bump_all_snapshot_revs();
        }
        let log = Arc::make_mut(&mut self.sheet_meta);
        if log.len() >= MAX_WATERMARK_META_LOG
            && let Some(evicted) = log.pop_front()
        {
            self.meta_floor_seq = self.meta_floor_seq.max(evicted.0);
        }
        log.push_back((seq, sheet, kind));
        seq
    }

    fn shift_structural(&mut self, sheet: usize, op: &sheetcore::structural::Structural) -> u64 {
        self.cached_axis = None;
        shift_seq_map(&mut self.op_seqs, sheet, op);
        shift_seq_map(&mut self.style_seqs, sheet, op);
        use sheetcore::structural::Structural as S;
        match *op {
            S::InsertRows { at, n } => {
                if self.axis_rows.contains_key(&sheet) {
                    if let Some(rm) = Arc::make_mut(&mut self.axis_rows).get_mut(&sheet) {
                        let moved: Vec<_> = rm
                            .extract_if(at.., |_, _| true)
                            .filter_map(|(r, v)| {
                                let nr = r.checked_add(n)?;
                                (nr < sheetcore::sync::MAX_ROWS).then_some((nr, v))
                            })
                            .collect();
                        rm.extend(moved);
                    }
                }
            }
            S::DeleteRows { at, n } => {
                if self.axis_rows.contains_key(&sheet) {
                    if let Some(rm) = Arc::make_mut(&mut self.axis_rows).get_mut(&sheet) {
                        let moved: Vec<_> = rm
                            .extract_if(at.., |_, _| true)
                            .filter_map(|(r, v)| (r >= at.saturating_add(n)).then_some((r - n, v)))
                            .collect();
                        rm.extend(moved);
                    }
                }
            }
            S::InsertCols { at, n } => {
                if self.axis_cols.contains_key(&sheet) {
                    if let Some(cm) = Arc::make_mut(&mut self.axis_cols).get_mut(&sheet) {
                        let moved: Vec<_> = cm
                            .extract_if(at.., |_, _| true)
                            .filter_map(|(c, v)| {
                                let nc = c.checked_add(n)?;
                                (nc < sheetcore::sync::MAX_COLS).then_some((nc, v))
                            })
                            .collect();
                        cm.extend(moved);
                    }
                }
            }
            S::DeleteCols { at, n } => {
                if self.axis_cols.contains_key(&sheet) {
                    if let Some(cm) = Arc::make_mut(&mut self.axis_cols).get_mut(&sheet) {
                        let moved: Vec<_> = cm
                            .extract_if(at.., |_, _| true)
                            .filter_map(|(c, v)| (c >= at.saturating_add(n)).then_some((c - n, v)))
                            .collect();
                        cm.extend(moved);
                    }
                }
            }
        }
        if !self.merges.is_empty() {
            let merges = Arc::make_mut(&mut self.merges);
            let mut next = std::collections::VecDeque::with_capacity(merges.len());
            for (seq, msh, r1, c1, r2, c2, on) in merges.drain(..) {
                if msh == sheet {
                    if let Some((nr1, nc1, nr2, nc2)) =
                        shift_structural_merge_rect((r1, c1, r2, c2), op)
                    {
                        next.push_back((seq, msh, nr1, nc1, nr2, nc2, on));
                    }
                } else {
                    next.push_back((seq, msh, r1, c1, r2, c2, on));
                }
            }
            *merges = next;
        }
        let seq = self.bump();
        self.log_floor_seq = seq;
        self.op_log.clear();
        self.style_log.clear();
        seq
    }

    fn shift_delete_row_intervals_batch(
        &mut self,
        sheet: usize,
        batch: &sheetcore::sync::StructuralBatch,
    ) -> u64 {
        self.shift_structural_batch(sheet, batch);
        self.finalize_structural_barrier()
    }

    fn shift_structural_batch(
        &mut self,
        sheet: usize,
        batch: &sheetcore::sync::StructuralBatch,
    ) {
        if batch.is_empty() {
            return;
        }
        self.cached_axis = None;
        shift_seq_map_batch(&mut self.op_seqs, sheet, batch);
        shift_seq_map_batch(&mut self.style_seqs, sheet, batch);
        if batch.has_row_ops()
            && self.axis_rows.contains_key(&sheet)
            && let Some(rm) = Arc::make_mut(&mut self.axis_rows).get_mut(&sheet)
        {
            let min_r = batch.min_row_at().unwrap_or(0);
            let moved: Vec<_> = rm
                .extract_if(min_r.., |_, _| true)
                .filter_map(|(r, v)| batch.map_row(r).map(|nr| (nr, v)))
                .collect();
            rm.extend(moved);
        }
        if batch.has_col_ops()
            && self.axis_cols.contains_key(&sheet)
            && let Some(cm) = Arc::make_mut(&mut self.axis_cols).get_mut(&sheet)
        {
            let min_c = batch.min_col_at().unwrap_or(0);
            let moved: Vec<_> = cm
                .extract_if(min_c.., |_, _| true)
                .filter_map(|(c, v)| batch.map_col(c).map(|nc| (nc, v)))
                .collect();
            cm.extend(moved);
        }
        if !self.merges.is_empty() {
            let merges = Arc::make_mut(&mut self.merges);
            let mut next = std::collections::VecDeque::with_capacity(merges.len());
            for (seq, msh, r1, c1, r2, c2, on) in merges.drain(..) {
                if msh == sheet {
                    if let Some((nr1, nc1, nr2, nc2)) = batch.map_merge_rect((r1, c1, r2, c2)) {
                        next.push_back((seq, msh, nr1, nc1, nr2, nc2, on));
                    }
                } else {
                    next.push_back((seq, msh, r1, c1, r2, c2, on));
                }
            }
            *merges = next;
        }
    }

    fn finalize_structural_barrier(&mut self) -> u64 {
        let seq = self.bump();
        self.log_floor_seq = seq;
        self.meta_floor_seq = self.meta_floor_seq.max(seq);
        self.op_log.clear();
        self.style_log.clear();
        Arc::make_mut(&mut self.checkpoints).clear();
        seq
    }

    fn permute_axis(
        &mut self,
        sheet: usize,
        axis: sheetcore::refs::Axis,
        from: u32,
        n: u32,
        at: u32,
    ) -> u64 {
        self.cached_axis = None;
        permute_seq_map(&mut self.op_seqs, sheet, axis, from, n, at);
        permute_seq_map(&mut self.style_seqs, sheet, axis, from, n, at);
        let lo = from.min(at);
        let hi = from
            .saturating_add(n)
            .max(at.saturating_add(n))
            .saturating_sub(1);
        match axis {
            sheetcore::refs::Axis::Row => {
                if self.axis_rows.contains_key(&sheet) {
                    if let Some(rm) = Arc::make_mut(&mut self.axis_rows).get_mut(&sheet) {
                        let moved: Vec<_> = rm
                            .extract_if(lo..=hi, |_, _| true)
                            .filter_map(|(r, v)| {
                                sheetcore::sync::permute_axis_coord(r, 0, axis, from, n, at)
                                    .map(|(nr, _)| (nr, v))
                            })
                            .collect();
                        rm.extend(moved);
                    }
                }
            }
            sheetcore::refs::Axis::Col => {
                if self.axis_cols.contains_key(&sheet) {
                    if let Some(cm) = Arc::make_mut(&mut self.axis_cols).get_mut(&sheet) {
                        let moved: Vec<_> = cm
                            .extract_if(lo..=hi, |_, _| true)
                            .filter_map(|(c, v)| {
                                sheetcore::sync::permute_axis_coord(0, c, axis, from, n, at)
                                    .map(|(_, nc)| (nc, v))
                            })
                            .collect();
                        cm.extend(moved);
                    }
                }
            }
        }
        if !self.merges.is_empty() {
            let merges = Arc::make_mut(&mut self.merges);
            let mut next = std::collections::VecDeque::with_capacity(merges.len());
            for (seq, msh, r1, c1, r2, c2, on) in merges.drain(..) {
                if msh == sheet {
                    if let Some((nr1, nc1, nr2, nc2)) = sheetcore::sync::permute_axis_merge_rect(
                        (r1, c1, r2, c2),
                        axis,
                        from,
                        n,
                        at,
                    ) {
                        next.push_back((seq, msh, nr1, nc1, nr2, nc2, on));
                    }
                } else {
                    next.push_back((seq, msh, r1, c1, r2, c2, on));
                }
            }
            *merges = next;
        }
        let seq = self.bump();
        self.log_floor_seq = seq;
        self.meta_floor_seq = self.meta_floor_seq.max(seq);
        self.op_log.clear();
        self.style_log.clear();
        seq
    }

    fn remap_sheets_insert(&mut self, at: usize, count: usize) {
        if count == 0 {
            return;
        }
        self.cached_axis = None;
        remap_seq_map_sheets_insert(&mut self.op_seqs, at, count);
        remap_seq_map_sheets_insert(&mut self.style_seqs, at, count);
        for axis_table in [&mut self.axis_rows, &mut self.axis_cols] {
            if !axis_table.is_empty() {
                let mut next = HashMap::with_capacity(axis_table.len());
                for (si, m) in Arc::make_mut(axis_table).drain() {
                    let ns = if si >= at { si + count } else { si };
                    next.insert(ns, m);
                }
                *Arc::make_mut(axis_table) = next;
            }
        }
        if !self.merges.is_empty() {
            for (_, msh, ..) in Arc::make_mut(&mut self.merges).iter_mut() {
                if *msh >= at {
                    *msh += count;
                }
            }
        }
        if !self.sheet_meta.is_empty() {
            for (_, msh, _) in Arc::make_mut(&mut self.sheet_meta).iter_mut() {
                if *msh >= at {
                    *msh += count;
                }
            }
        }
        Arc::make_mut(&mut self.checkpoints).clear();
        self.op_log.clear();
        self.style_log.clear();
        self.bump_all_snapshot_revs();
    }

    fn remap_sheets_remove(&mut self, at: usize, count: usize) {
        if count == 0 {
            return;
        }
        let end = at.saturating_add(count);
        self.cached_axis = None;
        remap_seq_map_sheets_remove(&mut self.op_seqs, at, count);
        remap_seq_map_sheets_remove(&mut self.style_seqs, at, count);
        for axis_table in [&mut self.axis_rows, &mut self.axis_cols] {
            if !axis_table.is_empty() {
                let mut next = HashMap::with_capacity(axis_table.len());
                for (si, m) in Arc::make_mut(axis_table).drain() {
                    if si < at {
                        next.insert(si, m);
                    } else if si >= end {
                        next.insert(si - count, m);
                    }
                }
                *Arc::make_mut(axis_table) = next;
            }
        }
        if !self.merges.is_empty() {
            Arc::make_mut(&mut self.merges).retain_mut(|(_, msh, ..)| {
                if *msh >= at && *msh < end {
                    false
                } else {
                    if *msh >= end {
                        *msh -= count;
                    }
                    true
                }
            });
        }
        if !self.sheet_meta.is_empty() {
            Arc::make_mut(&mut self.sheet_meta).retain_mut(|(_, msh, _)| {
                if *msh >= at && *msh < end {
                    false
                } else {
                    if *msh >= end {
                        *msh -= count;
                    }
                    true
                }
            });
        }
        Arc::make_mut(&mut self.checkpoints).clear();
        self.op_log.clear();
        self.style_log.clear();
        self.bump_all_snapshot_revs();
    }

    fn remap_sheets_reorder(&mut self, from: usize, to: usize) {
        if from == to {
            return;
        }
        let map = |s: usize| sheetcore::sync::remap_sheet_index_reorder(s, from, to);
        self.cached_axis = None;
        remap_seq_map_sheets_reorder(&mut self.op_seqs, from, to);
        remap_seq_map_sheets_reorder(&mut self.style_seqs, from, to);
        for axis_table in [&mut self.axis_rows, &mut self.axis_cols] {
            if !axis_table.is_empty() {
                let mut next = HashMap::with_capacity(axis_table.len());
                for (si, m) in Arc::make_mut(axis_table).drain() {
                    next.insert(map(si), m);
                }
                *Arc::make_mut(axis_table) = next;
            }
        }
        if !self.merges.is_empty() {
            for (_, msh, ..) in Arc::make_mut(&mut self.merges).iter_mut() {
                *msh = map(*msh);
            }
        }
        if !self.sheet_meta.is_empty() {
            for (_, msh, _) in Arc::make_mut(&mut self.sheet_meta).iter_mut() {
                *msh = map(*msh);
            }
        }
        Arc::make_mut(&mut self.checkpoints).clear();
        self.op_log.clear();
        self.style_log.clear();
        self.bump_all_snapshot_revs();
    }

    fn remap_sheets_duplicate(&mut self, from: usize, to: usize) {
        self.cached_axis = None;
        let cloned_rows = self.axis_rows.get(&from).cloned();
        let cloned_cols = self.axis_cols.get(&from).cloned();
        let cloned_merges: Vec<_> = self
            .merges
            .iter()
            .filter(|(_, msh, ..)| *msh == from)
            .map(|&(seq, _, r1, c1, r2, c2, on)| (seq, to, r1, c1, r2, c2, on))
            .collect();
        let cloned_meta: Vec<_> = self
            .sheet_meta
            .iter()
            .filter(|(_, msh, kind)| {
                *msh == from && !matches!(kind, sheetcore::sync::SheetMetaKind::SheetTab(_))
            })
            .map(|(seq, _, kind)| (*seq, to, kind.clone()))
            .collect();
        remap_seq_map_sheets_duplicate(&mut self.op_seqs, from, to);
        remap_seq_map_sheets_duplicate(&mut self.style_seqs, from, to);
        for (axis_table, cloned) in [
            (&mut self.axis_rows, cloned_rows),
            (&mut self.axis_cols, cloned_cols),
        ] {
            if !axis_table.is_empty() || cloned.is_some() {
                let mut next = HashMap::with_capacity(axis_table.len() + 1);
                for (si, m) in Arc::make_mut(axis_table).drain() {
                    let ns = if si >= to { si + 1 } else { si };
                    next.insert(ns, m);
                }
                if let Some(m) = cloned {
                    next.insert(to, m);
                }
                *Arc::make_mut(axis_table) = next;
            }
        }
        if !self.merges.is_empty() || !cloned_merges.is_empty() {
            let merges = Arc::make_mut(&mut self.merges);
            for (_, msh, ..) in merges.iter_mut() {
                if *msh >= to {
                    *msh += 1;
                }
            }
            merges.extend(cloned_merges);
        }
        if !self.sheet_meta.is_empty() || !cloned_meta.is_empty() {
            let meta = Arc::make_mut(&mut self.sheet_meta);
            for (_, msh, _) in meta.iter_mut() {
                if *msh >= to {
                    *msh += 1;
                }
            }
            meta.extend(cloned_meta);
        }
        Arc::make_mut(&mut self.checkpoints).clear();
        self.op_log.clear();
        self.style_log.clear();
        self.bump_all_snapshot_revs();
    }
}

fn remap_seq_map_sheets_insert(map: &mut SeqMap, at: usize, count: usize) {
    if count == 0 {
        return;
    }
    let source = map.clone();
    let mut moved = Vec::new();
    for (&key, &seq) in source.range((at, 0, 0)..) {
        map.remove_cow(&key);
        moved.push(((key.0 + count, key.1, key.2), seq));
    }
    for (k, seq) in moved {
        map.insert_cow(k, seq);
    }
}

fn remap_seq_map_sheets_remove(map: &mut SeqMap, at: usize, count: usize) {
    if count == 0 {
        return;
    }
    let end = at.saturating_add(count);
    let source = map.clone();
    let mut moved = Vec::new();
    for (&key, &seq) in source.range((at, 0, 0)..) {
        map.remove_cow(&key);
        if key.0 >= end {
            moved.push(((key.0 - count, key.1, key.2), seq));
        }
    }
    for (k, seq) in moved {
        map.insert_cow(k, seq);
    }
}

fn remap_seq_map_sheets_reorder(map: &mut SeqMap, from: usize, to: usize) {
    if from == to {
        return;
    }
    let lo = from.min(to);
    let hi = from.max(to);
    let source = map.clone();
    let mut moved = Vec::new();
    for (&key, &seq) in source.range((lo, 0, 0)..=(hi, u32::MAX, u32::MAX)) {
        map.remove_cow(&key);
        let ns = sheetcore::sync::remap_sheet_index_reorder(key.0, from, to);
        moved.push(((ns, key.1, key.2), seq));
    }
    for (k, seq) in moved {
        map.insert_cow(k, seq);
    }
}

fn remap_seq_map_sheets_duplicate(map: &mut SeqMap, from: usize, to: usize) {
    let source = map.clone();
    let cloned: Vec<_> = source
        .range((from, 0, 0)..=(from, u32::MAX, u32::MAX))
        .map(|(&(_, r, c), &seq)| ((to, r, c), seq))
        .collect();
    remap_seq_map_sheets_insert(map, to, 1);
    for (k, seq) in cloned {
        map.insert_cow(k, seq);
    }
}

#[cfg(test)]
#[path = "net_thread_compat_tests.rs"]
mod thread_compat_tests;
#[cfg(test)]
#[path = "net_cell_shift_transport_tests.rs"]
mod cell_shift_transport_tests;
#[cfg(test)]
#[path = "net_cell_shift_fence_tests.rs"]
mod cell_shift_fence_tests;

#[derive(Clone)]
enum HostComment {
    Thread(sheetcore::notes::ThreadedComment),
    Note(sheetcore::notes::Note),
}

type HostThreads = Arc<Mutex<HashMap<(usize, u32, u32), HostComment>>>;

/// Full and incremental replays use the same legacy-compatible authoritative frames.
fn comment_frames(kind: sheetcore::sync::SheetMetaKind) -> impl Iterator<Item = sheetcore::sync::SheetMetaKind> {
    use sheetcore::sync::SheetMetaKind;
    let (first, next) = match kind {
        SheetMetaKind::ThreadChange { row, col, after: None, legacy_note, .. } => {
            let note = SheetMetaKind::Note { row, col,
                author: legacy_note.as_ref().map_or_else(String::new, |n| n.author.clone()),
                text: legacy_note.as_ref().map(|n| n.text.clone()),
            };
            if legacy_note.is_some() {
                (SheetMetaKind::Thread { row, col, thread: None }, Some(note))
            } else { (note, None) }
        }
        other => (other, None),
    };
    std::iter::once(first).chain(next)
}

/// 在宿主权威线程状态上应用 `SheetMetaKind`：
/// - `ThreadReply`：幂等按 `entry.id` 合并，超过 256 条上限时返回 `Err(authoritative_thread)`；
///   成功时返回 `Ok((SheetMetaKind::Thread { ... }, true))`，由宿主全员广播（含发送者与宿主 UI）。
/// - `ThreadResolve`：仅切换 `resolved`，保留并发追加的回复，返回 `Ok((SheetMetaKind::Thread { ... }, true))`。
/// - `Thread` / `Note { text: None }` / `SheetTab`：同步维护 `host_threads`。
fn apply_host_thread_meta(
    host_threads: &HostThreads,
    sheet: usize,
    kind: sheetcore::sync::SheetMetaKind,
    from_guest: bool,
) -> Result<(sheetcore::sync::SheetMetaKind, bool), sheetcore::sync::SheetMetaKind> {
    use sheetcore::sync::{MAX_THREAD_ENTRIES, SheetMetaKind, SheetTabSync};
    match kind {
        SheetMetaKind::ThreadChange { row, col, before, after, before_note, legacy_note } => {
            let mut map = host_threads.lock().unwrap_or_else(|e| e.into_inner());
            let key = (sheet, row, col);
            let current = map.get(&key);
            let live = match current { Some(HostComment::Thread(tc)) => Some(tc), _ => None };
            let live_note = match current { Some(HostComment::Note(n)) => Some(n), _ => None };
            let merged = if sheetcore::notes::traditional_baseline_matches(live, live_note, before.as_ref(), before_note.as_ref(), after.as_ref(), legacy_note.as_ref()) {
                sheetcore::notes::merge_thread_change(live, before.as_ref(), after.as_ref())
            } else { Err("传统批注已更新") };
            let merged = merged.and_then(|tc| {
                if sheetcore::sync::thread_snapshots_fit(tc.iter()) { Ok(tc) } else { Err("批注会话超过同步帧上限") }
            });
            match merged {
                Ok(Some(tc)) => {
                    map.insert(key, HostComment::Thread(tc.clone()));
                    Ok((SheetMetaKind::Thread { row, col, thread: Some(tc) }, true))
                }
                Ok(None) => {
                    if let Some(n) = &legacy_note {
                        map.insert(key, HostComment::Note(n.clone()));
                    } else {
                        map.remove(&key);
                    }
                    Ok((SheetMetaKind::ThreadChange { row, col, before: None, after: None, before_note: None, legacy_note }, true))
                }
                Err(_) => Err(match current {
                    Some(HostComment::Thread(tc)) => SheetMetaKind::Thread { row, col, thread: Some(tc.clone()) },
                    other => SheetMetaKind::ThreadChange { row, col, before: None, after: None, before_note: None,
                        legacy_note: match other { Some(HostComment::Note(n)) => Some(n.clone()), _ => None } },
                }),
            }
        }
        SheetMetaKind::ThreadReply { row, col, seed_root, entry } => {
            let mut map = host_threads.lock().unwrap_or_else(|e| e.into_inner());
            let key = (sheet, row, col);
            if let Some(HostComment::Note(note)) = map.get(&key)
                && !seed_root.as_ref().is_some_and(|root| root.text == note.text
                    && (note.author.trim().is_empty() || root.author.trim() == note.author.trim())) {
                return Err(SheetMetaKind::ThreadChange { row, col, before: None, after: None,
                    before_note: None, legacy_note: Some(note.clone()) });
            }
            if !matches!(map.get(&key), Some(HostComment::Thread(_))) {
                let mut entries = Vec::new();
                if let Some(root) = seed_root {
                    if root.id != entry.id {
                        entries.push(root);
                    }
                }
                map.insert(key, HostComment::Thread(sheetcore::notes::ThreadedComment {
                    r: row,
                    c: col,
                    resolved: false,
                    entries,
                }));
            }
            let Some(HostComment::Thread(tc)) = map.get_mut(&key) else { unreachable!() };
            if !tc.entries.iter().any(|e| e.id == entry.id) {
                if tc.entries.len() >= MAX_THREAD_ENTRIES {
                    return Err(SheetMetaKind::Thread {
                        row,
                        col,
                        thread: Some(tc.clone()),
                    });
                }
                tc.entries.push(entry);
                if !sheetcore::sync::thread_snapshots_fit(std::iter::once(&*tc)) {
                    tc.entries.pop();
                    return Err(SheetMetaKind::Thread { row, col, thread: Some(tc.clone()) });
                }
            }
            Ok((
                SheetMetaKind::Thread {
                    row,
                    col,
                    thread: Some(tc.clone()),
                },
                true,
            ))
        }
        SheetMetaKind::ThreadResolve { row, col, seed_root, resolved } => {
            let mut map = host_threads.lock().unwrap_or_else(|e| e.into_inner());
            let key = (sheet, row, col);
            if let Some(HostComment::Note(note)) = map.get(&key)
                && !seed_root.as_ref().is_some_and(|root| root.text == note.text
                    && (note.author.trim().is_empty() || root.author.trim() == note.author.trim())) {
                return Err(SheetMetaKind::ThreadChange { row, col, before: None, after: None,
                    before_note: None, legacy_note: Some(note.clone()) });
            }
            let tc = match map.get_mut(&key) {
                Some(HostComment::Thread(existing)) => {
                    existing.resolved = resolved;
                    existing.clone()
                }
                _ => {
                    let Some(root) = seed_root else {
                        return Err(SheetMetaKind::Thread {
                            row,
                            col,
                            thread: None,
                        });
                    };
                    let created = sheetcore::notes::ThreadedComment {
                        r: row,
                        c: col,
                        resolved,
                        entries: vec![root],
                    };
                    map.insert(key, HostComment::Thread(created.clone()));
                    created
                }
            };
            Ok((
                SheetMetaKind::Thread {
                    row,
                    col,
                    thread: Some(tc),
                },
                true,
            ))
        }
        SheetMetaKind::Thread { row, col, thread } => {
            let mut map = host_threads.lock().unwrap_or_else(|e| e.into_inner());
            let key = (sheet, row, col);
            if from_guest && let Some(HostComment::Note(note)) = map.get(&key) {
                if !thread.as_ref().is_some_and(|tc| tc.summary_note() == *note) {
                    return Err(SheetMetaKind::ThreadChange { row, col, before: None, after: None,
                        before_note: None, legacy_note: Some(note.clone()) });
                }
            }
            if from_guest && let Some(HostComment::Thread(live)) = map.get(&key) {
                // Older clients send snapshots without a baseline. They can append to an
                // unchanged prefix, but cannot discard, edit, or resolve existing entries.
                if !thread.as_ref().is_some_and(|tc| tc.resolved == live.resolved && tc.entries.starts_with(&live.entries)) {
                    return Err(SheetMetaKind::Thread { row, col, thread: Some(live.clone()) });
                }
            }
            match &thread {
                Some(tc) => {
                    map.insert(key, HostComment::Thread(tc.clone()));
                }
                None => {
                    map.remove(&key);
                }
            }
            Ok((SheetMetaKind::Thread { row, col, thread }, false))
        }
        SheetMetaKind::Note { row, col, text: Some(text), author } => {
            let mut map = host_threads.lock().unwrap_or_else(|e| e.into_inner());
            let key = (sheet, row, col);
            if let Some(HostComment::Thread(live)) = map.get(&key) {
                return Err(SheetMetaKind::Thread { row, col, thread: Some(live.clone()) });
            }
            if !matches!(map.get(&key), Some(HostComment::Thread(_))) {
                map.insert(key, HostComment::Note(sheetcore::notes::Note {
                    r: row, c: col, text: text.clone(), author: author.clone(),
                }));
            }
            Ok((SheetMetaKind::Note { row, col, text: Some(text), author }, false))
        }
        SheetMetaKind::Note { row, col, text: None, author } => {
            let mut map = host_threads.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(HostComment::Thread(live)) = map.get(&(sheet, row, col)) {
                return Err(SheetMetaKind::Thread { row, col, thread: Some(live.clone()) });
            }
            map.remove(&(sheet, row, col));
            Ok((SheetMetaKind::Note { row, col, text: None, author }, false))
        }
        SheetMetaKind::SheetTab(tab) => {
            match &tab {
                SheetTabSync::Delete { index } => {
                    let mut map = host_threads.lock().unwrap_or_else(|e| e.into_inner());
                    let old = std::mem::take(&mut *map);
                    for ((sh, r, c), tc) in old {
                        if sh < *index {
                            map.insert((sh, r, c), tc);
                        } else if sh > *index {
                            map.insert((sh - 1, r, c), tc);
                        }
                    }
                }
                SheetTabSync::Move { from, to } if from != to => {
                    let mut map = host_threads.lock().unwrap_or_else(|e| e.into_inner());
                    let old = std::mem::take(&mut *map);
                    for ((sh, r, c), tc) in old {
                        let nsh = if sh == *from {
                            *to
                        } else if *from < *to && sh > *from && sh <= *to {
                            sh - 1
                        } else if *to < *from && sh >= *to && sh < *from {
                            sh + 1
                        } else {
                            sh
                        };
                        map.insert((nsh, r, c), tc);
                    }
                }
                _ => {}
            }
            Ok((SheetMetaKind::SheetTab(tab), false))
        }
        other => Ok((other, false)),
    }
}

fn shift_host_threads_batch(
    host_threads: &HostThreads,
    sheet: usize,
    batch: &sheetcore::sync::StructuralBatch,
) {
    if batch.is_empty() {
        return;
    }
    let mut map = host_threads.lock().unwrap_or_else(|e| e.into_inner());
    if map.is_empty() {
        return;
    }
    let old = std::mem::take(&mut *map);
    for ((sh, r, c), mut tc) in old {
        if sh == sheet {
            if let Some((nr, nc)) = batch.map_coord(r, c) {
                match &mut tc {
                    HostComment::Thread(thread) => {
                        thread.r = nr;
                        thread.c = nc;
                    }
                    HostComment::Note(note) => {
                        note.r = nr;
                        note.c = nc;
                    }
                }
                map.insert((sh, nr, nc), tc);
            }
        } else {
            map.insert((sh, r, c), tc);
        }
    }
}

fn shift_host_threads(
    host_threads: &HostThreads,
    sheet: usize,
    op: &sheetcore::structural::Structural,
) {
    let mut map = host_threads.lock().unwrap_or_else(|e| e.into_inner());
    if map.is_empty() {
        return;
    }
    let old = std::mem::take(&mut *map);
    for ((sh, r, c), mut tc) in old {
        if sh == sheet {
            if let Some((nr, nc)) = sheetcore::sync::shift_structural_coord(r, c, op) {
                match &mut tc {
                    HostComment::Thread(thread) => { thread.r = nr; thread.c = nc; }
                    HostComment::Note(note) => { note.r = nr; note.c = nc; }
                }
                map.insert((sh, nr, nc), tc);
            }
        } else {
            map.insert((sh, r, c), tc);
        }
    }
}

fn permute_host_threads(
    host_threads: &HostThreads,
    sheet: usize,
    axis: sheetcore::refs::Axis,
    from: u32,
    n: u32,
    at: u32,
) {
    let mut map = host_threads.lock().unwrap_or_else(|e| e.into_inner());
    if map.is_empty() {
        return;
    }
    let old = std::mem::take(&mut *map);
    for ((sh, r, c), mut tc) in old {
        if sh == sheet {
            if let Some((nr, nc)) = sheetcore::sync::permute_axis_coord(r, c, axis, from, n, at) {
                match &mut tc {
                    HostComment::Thread(thread) => {
                        thread.r = nr;
                        thread.c = nc;
                    }
                    HostComment::Note(note) => {
                        note.r = nr;
                        note.c = nc;
                    }
                }
                map.insert((sh, nr, nc), tc);
            }
        } else {
            map.insert((sh, r, c), tc);
        }
    }
}

/// Unified collaboration coordinate epoch across whole-row/col `Structural`
/// operations (`struct_rev`) and partial `CellShift` / `AxisPermute` operations (`shift_seq`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct CoordEpoch {
    pub struct_rev: usize,
    pub shift_seq: u64,
}

#[derive(Default)]
pub(crate) struct GuestTakeover {
    // Retain only one verified shared-file baseline, with CoW cell and style pages.
    pub(crate) saved: Vec<sheetcore::Sheet>,
    pub(crate) intro: Vec<NetEvent>,
    pub(crate) replacing_connection: bool,
    // The network reader can reset its watermark to zero on a verified
    // change of room before the UI sees Welcome. Remember local authorship
    // separately until a save receipt covers this document.
    pub(crate) local_metadata: AtomicBool,
    #[cfg(test)]
    pub(crate) saved_rebuilds: usize,
    #[cfg(test)]
    pub(crate) saved_meta_updates: usize,
    #[cfg(test)]
    pub(crate) saved_reuses: usize,
}

impl GuestTakeover {
    pub(crate) fn for_replacement(&mut self) -> Self {
        // Reusing the room ID does not prove that a new endpoint has our edits.
        // Never transfer queued events between connections.
        Self {
            saved: std::mem::take(&mut self.saved),
            replacing_connection: true,
            local_metadata: AtomicBool::new(*self.local_metadata.get_mut()),
            intro: Vec::new(),
            #[cfg(test)]
            saved_rebuilds: self.saved_rebuilds,
            #[cfg(test)]
            saved_meta_updates: self.saved_meta_updates,
            #[cfg(test)]
            saved_reuses: self.saved_reuses,
        }
    }
}

pub struct Net {
    pub site: u32,
    structure_seen: Mutex<StructureProgress>,
    shift_seq: AtomicU64,
    sheet_names: Arc<Mutex<Vec<String>>>,
    structural_ack: Arc<AtomicBool>,
    palette_styles_cap: Arc<AtomicBool>,
    thread_changes_cap: Arc<AtomicBool>,
    cell_shift_cap: Arc<AtomicBool>,
    room_tx_cap: Arc<AtomicBool>,
    full_tx_overlay_cap: Arc<AtomicBool>,
    conditional_paste_cap: Arc<AtomicBool>,
    table_image_sync_cap: Arc<AtomicBool>,
    pivot_sync_cap: Arc<AtomicBool>,
    validation_sync_cap: Arc<AtomicBool>,
    table_filter_cap: Arc<AtomicBool>,
    protocol_negotiation: Arc<Mutex<Option<sheetcore::sync::ProtocolNegotiation>>>,
    protocol_upgrade_notice: Arc<Mutex<Option<String>>>,
    shift_host: Option<Arc<CellShiftHost>>,
    shift_pending: ShiftPending,
    room_tx_pending: RoomTxPending,
    force_full: Arc<AtomicBool>,
    connection_generation: Arc<AtomicU64>,
    handle_id: u64,
    write_deny_count: Arc<AtomicU64>,
    #[cfg(test)]
    block_exit_flush_for_test: Arc<AtomicBool>,
    pending_structure: Arc<AtomicBool>,
    #[cfg(test)]
    unconfirmed_styles: Arc<AtomicU64>,
    last_watermark_seq: Arc<AtomicU64>,
    min_saved_watermark: Arc<AtomicU64>,
    acked_op_ts: Arc<AtomicU64>,
    connected_room_id: Arc<Mutex<String>>,
    connected_doc_title: Arc<Mutex<String>>,
    pending_sorts: Arc<Mutex<std::collections::BTreeMap<u64,Arc<SortBatch>>>>,
    local_sort_ranges: Mutex<Vec<(u64,u64)>>,
    cmd: Sender<Cmd>,
    host_dispatch: Option<net_cursor::HostDispatchQueue<Cmd>>,
    pub events: Receiver<NetEvent>,
    // Coalesced events deferred at a UI frame boundary. Owned by the same
    // connection as the receiver so changing rooms cannot leak queued writes.
    pub(crate) frame_tail: std::collections::VecDeque<NetEvent>,
    pub(crate) takeover: GuestTakeover,
    pub hosting: bool,
    pub port: u16,
    pub addr: String,
    pub session_id: String,
    pub started_ms: u64,
    /// 宿主写进占用卡的自动协作房间密钥（只在宿主侧、且未设房间口令时非空）。
    /// 每次刷新占用卡都要原样写回，否则后来的同事读不到。
    pub lock_secret: String,
    /// 宿主当前会话生效的邀请口令/密钥（用于在共享面板生成一键 `cellan://IP:端口#口令` 邀请链接）。
    pub share_secret: String,
    alive: Arc<AtomicBool>,
    connected: Arc<AtomicBool>,
    stop_signal: StopSignal,
    listener_closed: Option<StopSignal>,
    wake_ctx: Arc<Mutex<WakeSlot>>,
    sockets: Arc<Mutex<Vec<Weak<TcpStream>>>>,
    host_baseline: Option<SharedBaseline>,
    formula_keys: Option<Arc<Mutex<BTreeSet<(usize, u32, u32)>>>>,
    host_watermark: Option<Arc<Mutex<HostWatermark>>>,
    host_snapshot_cache: Option<net_snapshot_cache::HostSnapshotCache>,
    host_relay_queue: Option<UpdateRelayQueue>,
    host_max_clock: Option<Arc<AtomicU64>>,
    host_wake_addr: Option<std::net::SocketAddr>,
    state: Option<SharedGrid<Op>>,
    delta_ops: Option<SharedGrid<Op>>,
    host_base_hash: Option<Arc<Mutex<String>>>,
    host_roster: Option<Arc<Mutex<RoomRoster>>>,
    room_order: Option<Arc<Mutex<()>>>,
    #[cfg(test)]
    after_snapshot: Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>,
    #[cfg(test)]
    pub(crate) before_sort_reply: Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>,
    #[cfg(test)]
    pub(crate) before_sort_commit: Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>,
    #[cfg(test)]
    host_sort_reply_timeout_ms: Arc<AtomicU64>,
    #[cfg(test)]
    host_lease_sweep_ms: Arc<AtomicU64>,
    #[cfg(test)]
    host_lease_sweep_epoch: Arc<AtomicU64>,
    /// 宿主自己也是参与者：本地租约表 + 光标表 + 事件入口
    host_locks: Option<Arc<Mutex<sheetcore::sync::LockTable>>>,
    host_cursors: Option<Arc<Mutex<HashMap<u32, Cursor>>>>,
    host_styles:
        Option<SharedStyles>,
    delta_styles:
        Option<SharedStyles>,
    delta_merges: Option<Arc<Mutex<DeltaMergeLog>>>,
    host_meta_log: Option<Arc<Mutex<HostMetaLog>>>,
    host_threads: Option<HostThreads>,
    host_acked_ts: Option<Arc<Mutex<HashMap<u32, u64>>>>,
    host_structs: Option<Arc<Mutex<HostStructHistory>>>,
    host_file_path: Option<Arc<Mutex<Option<std::path::PathBuf>>>>,
    conn_nonce: Arc<AtomicU64>,
    host_audit_identities: Option<Arc<Mutex<HashMap<u32, sheetcore::audit::AuditAuthor>>>>,
    host_audit_sync: Option<Arc<Mutex<Option<HostAuditSyncEntry>>>>,
    audit_sync_sender: AuditSyncSender,
    // An explicitly unavailable cursor must survive until completion too.
    staged_save_cursor: Mutex<Option<(u64, Option<(u64, usize)>)>>,
    peer_update_dl: Arc<Mutex<Option<ActivePeerDownload>>>,
    update_seed_override: SharedUpdateSeed,
    seeder_queue: UpdateSeederQueue,
    cursor_throttle: CursorSendThrottle,
    fast_snapshot_handoff: Arc<AtomicBool>,
    seed_styles: Arc<Mutex<Option<sheetcore::style::StyleTable>>>,
    evt_tx: EvtTx,
    t0: std::time::Instant,
}

const CURSOR_SEND_THROTTLE: Duration = Duration::from_millis(33);

#[derive(Default)]
struct CursorSendState {
    last_sent: Option<std::time::Instant>,
    pending: Option<Cursor>,
    worker_armed: bool,
    stopped: bool,
}

const CURSOR_WORKER_IDLE_TTL: Duration = Duration::from_secs(10);

#[derive(Clone, Default)]
struct CursorSendThrottle {
    inner: Arc<(Mutex<CursorSendState>, std::sync::Condvar)>,
    #[cfg(test)]
    spawns: Arc<std::sync::atomic::AtomicUsize>,
}

impl CursorSendThrottle {
    fn send_throttled(&self, cur: Cursor, cmd: &Sender<Cmd>, alive: &Arc<AtomicBool>) {
        let cmd = cmd.clone();
        self.send_throttled_with(cur, alive, move |latest| {
            cmd.send(Cmd::BroadcastMsg(Msg::CursorMsg(latest))).is_ok()
        });
    }

    fn send_throttled_with<F>(&self, cur: Cursor, alive: &Arc<AtomicBool>, emit: F)
    where
        F: Fn(Cursor) -> bool + Send + 'static,
    {
        let (lock, cvar) = &*self.inner;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        if g.stopped {
            return;
        }
        let now = std::time::Instant::now();
        if g.pending.is_none()
            && g.last_sent
                .is_none_or(|t| now.saturating_duration_since(t) >= CURSOR_SEND_THROTTLE)
        {
            // 前缘 0ms 立即发送：首次或间隔 >= 33ms 直接投递，零额外延迟、不唤醒辅助线程
            g.last_sent = Some(now);
            drop(g);
            let _ = emit(cur);
            return;
        }
        // 33ms 窗口内高频连发：合并覆盖单槽 `pending`，复用常驻空闲退避线程尾随补发最终位置
        g.pending = Some(cur);
        if g.worker_armed {
            cvar.notify_one();
            return;
        }
        g.worker_armed = true;
        #[cfg(test)]
        self.spawns.fetch_add(1, Ordering::Relaxed);
        let runner = self.inner.clone();
        let alive = alive.clone();
        let _ = spawn_named_collecting_thread("cellan-cursor-throttle", move || {
            let (lock, cvar) = &*runner;
            let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if g.stopped || !alive.load(Ordering::Acquire) {
                    g.pending = None;
                    g.worker_armed = false;
                    return;
                }
                if g.pending.is_none() {
                    let (g2, wait_res) = cvar
                        .wait_timeout(g, CURSOR_WORKER_IDLE_TTL)
                        .unwrap_or_else(|e| e.into_inner());
                    g = g2;
                    if g.stopped || !alive.load(Ordering::Acquire) {
                        g.pending = None;
                        g.worker_armed = false;
                        return;
                    }
                    if g.pending.is_none() && wait_res.timed_out() {
                        g.worker_armed = false;
                        return;
                    }
                    continue;
                }
                let wait_dur = g
                    .last_sent
                    .map(|t| {
                        (t + CURSOR_SEND_THROTTLE)
                            .saturating_duration_since(std::time::Instant::now())
                    })
                    .unwrap_or(Duration::ZERO);
                if !wait_dur.is_zero() {
                    let (g2, _) = cvar
                        .wait_timeout(g, wait_dur)
                        .unwrap_or_else(|e| e.into_inner());
                    g = g2;
                    continue;
                }
                let Some(latest) = g.pending.take() else {
                    continue;
                };
                g.last_sent = Some(std::time::Instant::now());
                drop(g);
                if !emit(latest) {
                    let mut g_err = lock.lock().unwrap_or_else(|e| e.into_inner());
                    g_err.pending = None;
                    g_err.worker_armed = false;
                    return;
                }
                g = lock.lock().unwrap_or_else(|e| e.into_inner());
            }
        });
    }

    fn rename_pending(&self, canonical: &str) {
        let (lock, _) = &*self.inner;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cur) = g.pending.as_mut() {
            cur.name = canonical.to_string();
        }
    }

    fn shutdown(&self) {
        let (lock, cvar) = &*self.inner;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        g.stopped = true;
        g.pending = None;
        cvar.notify_all();
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct AuditSyncKey {
    doc_id: String,
    head_seq: u64,
    head_hash: String,
    commits_len: usize,
    rollups_len: usize,
    blame_len: usize,
    authors_len: usize,
    strict: bool,
}

impl AuditSyncKey {
    fn from_log(log: &sheetcore::audit::AuditLog) -> Self {
        Self {
            doc_id: log.doc_id.clone(),
            head_seq: log.head_seq(),
            head_hash: log.head_hash().to_owned(),
            commits_len: log.commits.len(),
            rollups_len: log.rollups.len(),
            blame_len: log.blame.len(),
            authors_len: log.author_dict.len(),
            strict: log.is_strict_tamper_alert(),
        }
    }
}

#[derive(Clone)]
enum HostAuditSyncEntry {
    Pending {
        key: AuditSyncKey,
        log: Arc<sheetcore::audit::AuditLog>,
    },
    Encoded {
        key: AuditSyncKey,
        doc_id: String,
        head_seq: u64,
        payload_b64: String,
    },
}

impl HostAuditSyncEntry {
    fn key(&self) -> &AuditSyncKey {
        match self {
            Self::Pending { key, .. } | Self::Encoded { key, .. } => key,
        }
    }
}

const AUDIT_SYNC_WORKER_IDLE_TTL: Duration = Duration::from_secs(10);

fn set_bg_thread_below_normal_priority() {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
        };
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}

struct PendingAuditSyncTx {
    key: AuditSyncKey,
    log: Arc<sheetcore::audit::AuditLog>,
    slot: Option<Arc<Mutex<Option<HostAuditSyncEntry>>>>,
    roster: Option<Arc<Mutex<RoomRoster>>>,
    room_order: Option<Arc<Mutex<()>>>,
    cmd: Sender<Cmd>,
    alive: Arc<AtomicBool>,
}

#[derive(Default)]
struct AuditSyncSendState {
    last_submitted: Option<AuditSyncKey>,
    pending: Option<PendingAuditSyncTx>,
    enqueued: bool,
    worker_armed: bool,
    stopped: bool,
    #[cfg(test)]
    before_encode_hook: Option<Arc<dyn Fn(u64) + Send + Sync>>,
}

struct AuditSyncTxSlot {
    inner: Arc<(Mutex<AuditSyncSendState>, std::sync::Condvar)>,
    #[cfg(test)]
    encodes: Arc<std::sync::atomic::AtomicUsize>,
    #[cfg(test)]
    coalesced_skips: Arc<std::sync::atomic::AtomicUsize>,
}

#[derive(Default)]
struct SharedAuditSyncTxQueue {
    queue: std::collections::VecDeque<AuditSyncTxSlot>,
    worker_armed: bool,
    #[cfg(test)]
    global_worker_spawns: usize,
    #[cfg(test)]
    completed_jobs_collected: usize,
}

/// Process-wide single background worker for all host `AuditSync` encoding/broadcasting across
/// all hosted rooms (cutting per-room `cellan-audit-sync-tx` threads down to 1) and explicitly
/// calling `collect_current_thread_heap()` after every job to purge mimalloc pages back to OS.
static SHARED_AUDIT_SYNC_TX_WORKER: std::sync::LazyLock<(
    Mutex<SharedAuditSyncTxQueue>,
    std::sync::Condvar,
)> = std::sync::LazyLock::new(|| {
    (
        Mutex::new(SharedAuditSyncTxQueue::default()),
        std::sync::Condvar::new(),
    )
});

#[cfg(test)]
fn shared_audit_sync_tx_stats() -> (usize, usize) {
    let (lock, _) = &*SHARED_AUDIT_SYNC_TX_WORKER;
    let g = lock.lock().unwrap_or_else(|e| e.into_inner());
    (g.global_worker_spawns, g.completed_jobs_collected)
}

fn enqueue_shared_audit_sync_tx(slot: AuditSyncTxSlot) -> bool {
    let (shared_lock, shared_cvar) = &*SHARED_AUDIT_SYNC_TX_WORKER;
    let mut sg = shared_lock.lock().unwrap_or_else(|e| e.into_inner());
    sg.queue.push_back(slot);
    if sg.worker_armed {
        shared_cvar.notify_one();
        return true;
    }
    sg.worker_armed = true;
    #[cfg(test)]
    {
        sg.global_worker_spawns += 1;
    }
    let spawned = spawn_named_collecting_thread("cellan-audit-sync-tx", move || {
        set_bg_thread_below_normal_priority();
        let (shared_lock, shared_cvar) = &*SHARED_AUDIT_SYNC_TX_WORKER;
        loop {
            let slot = {
                let mut sg = shared_lock.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if let Some(next_slot) = sg.queue.pop_front() {
                        break next_slot;
                    }
                    let (sg2, wait_res) = shared_cvar
                        .wait_timeout(sg, AUDIT_SYNC_WORKER_IDLE_TTL)
                        .unwrap_or_else(|e| e.into_inner());
                    sg = sg2;
                    if sg.queue.is_empty() && wait_res.timed_out() {
                        sg.worker_armed = false;
                        return;
                    }
                }
            };
            run_audit_sync_tx_slot(&slot);
            // Reclaim Base64/JSON/flate2 temporary heap segments promptly after each job
            // instead of waiting for the 10s idle thread exit TTL.
            crate::recalc_sched::collect_current_thread_heap();
            #[cfg(test)]
            {
                let mut sg = shared_lock.lock().unwrap_or_else(|e| e.into_inner());
                sg.completed_jobs_collected += 1;
            }
        }
    });
    if spawned.is_err() {
        sg.worker_armed = false;
        sg.queue.pop_back();
        return false;
    }
    true
}

fn run_audit_sync_tx_slot(tx_slot: &AuditSyncTxSlot) {
    let (lock, _) = &*tx_slot.inner;
    let (pending, hook) = {
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        g.enqueued = false;
        if g.stopped {
            g.pending = None;
            return;
        }
        let Some(job) = g.pending.take() else {
            return;
        };
        #[cfg(test)]
        let hook = g.before_encode_hook.clone();
        #[cfg(not(test))]
        let hook: Option<()> = None;
        (job, hook)
    };

    let PendingAuditSyncTx {
        key,
        log,
        slot,
        roster,
        room_order,
        cmd,
        alive,
    } = pending;

    if !alive.load(Ordering::Acquire) {
        return;
    }

    #[cfg(test)]
    if let Some(cb) = hook {
        cb(key.head_seq);
    }
    #[cfg(not(test))]
    let _ = hook;

    // When no peers are connected (checked under `room_order` so any guest admitted
    // before our `host_audit_sync` update is visible in `roster`), skip encoding now;
    // future joining guests encode directly from `HostAuditSyncEntry::Pending`.
    let has_peers = match (&roster, &room_order) {
        (Some(r), Some(ro)) => {
            let _order = lock_unpoison(ro);
            !lock_unpoison(r).all_senders().is_empty()
        }
        _ => true,
    };

    if has_peers && alive.load(Ordering::Acquire) {
        let reused = slot.as_ref().and_then(|s| match lock_unpoison(s).as_ref() {
            Some(HostAuditSyncEntry::Encoded {
                key: cur_key,
                doc_id,
                head_seq,
                payload_b64,
            }) if cur_key == &key => {
                Some((doc_id.clone(), *head_seq, payload_b64.clone()))
            }
            _ => None,
        });
        let encoded = match reused {
            Some(hit) => Some(hit),
            None => {
                #[cfg(test)]
                tx_slot.encodes.fetch_add(1, Ordering::Relaxed);
                log.encode_base64()
                    .ok()
                    .map(|b64| (log.doc_id.clone(), log.head_seq(), b64))
            }
        };
        if let Some((doc_id, head_seq, payload_b64)) = encoded {
            let wire_msg = Msg::AuditSync {
                doc_id: doc_id.clone(),
                head_seq,
                payload_b64: payload_b64.clone(),
            };
            let wire_line = serde_json::to_string(&wire_msg).ok();
            {
                let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
                if g.stopped || !alive.load(Ordering::Acquire) {
                    g.pending = None;
                    return;
                }
                if g.pending.is_some() {
                    // A newer audit log arrived while encoding; drop this stale frame.
                    #[cfg(test)]
                    tx_slot.coalesced_skips.fetch_add(1, Ordering::Relaxed);
                    return;
                }
            }
            if let Some(ref host_slot) = slot {
                let mut cur = lock_unpoison(host_slot);
                if cur.as_ref().is_some_and(|e| e.key() == &key) {
                    *cur = Some(HostAuditSyncEntry::Encoded {
                        key,
                        doc_id,
                        head_seq,
                        payload_b64,
                    });
                }
            }
            if let Some(line) = wire_line
                && cmd.send(Cmd::Broadcast(line)).is_err()
            {
                let mut g_err = lock.lock().unwrap_or_else(|e| e.into_inner());
                g_err.pending = None;
            }
        }
    }
}

/// Bounded shared-worker host `AuditSync` encoder & deduplicator:
/// - UI thread never compresses/Base64/JSON-encodes the audit chain on autosave.
/// - Identical audit log states (`AuditSyncKey`) are skipped in O(1) without cloning or re-sending.
/// - Superseding updates while busy coalesce in a single slot so only the latest chain is sent.
/// - All rooms share one process-wide `cellan-audit-sync-tx` thread that purges its heap after each job.
#[derive(Clone, Default)]
struct AuditSyncSender {
    inner: Arc<(Mutex<AuditSyncSendState>, std::sync::Condvar)>,
    #[cfg(test)]
    spawns: Arc<std::sync::atomic::AtomicUsize>,
    #[cfg(test)]
    encodes: Arc<std::sync::atomic::AtomicUsize>,
    #[cfg(test)]
    dedup_skips: Arc<std::sync::atomic::AtomicUsize>,
    #[cfg(test)]
    coalesced_skips: Arc<std::sync::atomic::AtomicUsize>,
}

impl AuditSyncSender {
    fn is_duplicate(&self, key: &AuditSyncKey) -> bool {
        let (lock, _) = &*self.inner;
        let g = lock.lock().unwrap_or_else(|e| e.into_inner());
        g.stopped || g.last_submitted.as_ref() == Some(key)
    }

    #[allow(clippy::too_many_arguments)]
    fn enqueue(
        &self,
        key: AuditSyncKey,
        log: Arc<sheetcore::audit::AuditLog>,
        slot: Option<Arc<Mutex<Option<HostAuditSyncEntry>>>>,
        roster: Option<Arc<Mutex<RoomRoster>>>,
        room_order: Option<Arc<Mutex<()>>>,
        cmd: &Sender<Cmd>,
        alive: &Arc<AtomicBool>,
    ) {
        let need_enqueue = {
            let (lock, _) = &*self.inner;
            let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
            if g.stopped || !alive.load(Ordering::Acquire) {
                return;
            }
            if g.last_submitted.as_ref() == Some(&key) {
                #[cfg(test)]
                self.dedup_skips.fetch_add(1, Ordering::Relaxed);
                return;
            }
            g.last_submitted = Some(key.clone());
            if let Some(ref host_slot) = slot {
                *lock_unpoison(host_slot) = Some(HostAuditSyncEntry::Pending {
                    key: key.clone(),
                    log: Arc::clone(&log),
                });
            }
            let job = PendingAuditSyncTx {
                key,
                log,
                slot,
                roster,
                room_order,
                cmd: cmd.clone(),
                alive: Arc::clone(alive),
            };
            if g.pending.replace(job).is_some() {
                #[cfg(test)]
                self.coalesced_skips.fetch_add(1, Ordering::Relaxed);
            }
            if !g.worker_armed {
                g.worker_armed = true;
                #[cfg(test)]
                self.spawns.fetch_add(1, Ordering::Relaxed);
            }
            let was_enqueued = g.enqueued;
            g.enqueued = true;
            !was_enqueued
        };
        if need_enqueue {
            let tx_slot = AuditSyncTxSlot {
                inner: Arc::clone(&self.inner),
                #[cfg(test)]
                encodes: Arc::clone(&self.encodes),
                #[cfg(test)]
                coalesced_skips: Arc::clone(&self.coalesced_skips),
            };
            if !enqueue_shared_audit_sync_tx(tx_slot) {
                let (lock, _) = &*self.inner;
                let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
                g.enqueued = false;
                g.worker_armed = false;
            }
        }
    }

    fn shutdown(&self) {
        let (lock, _) = &*self.inner;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        g.stopped = true;
        g.enqueued = false;
        g.pending = None;
    }
}

impl Drop for Net {
    fn drop(&mut self) {
        self.shutdown();
        self.frame_tail = Default::default();
        self.takeover.saved = Vec::new();
        *lock_unpoison(&self.seed_styles) = None;
        if let Some(hb) = self.host_baseline.take() {
            *lock_unpoison(&hb) = None;
        }
        if let Some(st) = self.state.take() {
            *lock_unpoison(&st) = Default::default();
        }
        if let Some(d) = self.delta_ops.take() {
            *lock_unpoison(&d) = Default::default();
        }
        if let Some(hs) = self.host_styles.take() {
            *lock_unpoison(&hs) = Default::default();
        }
        if let Some(ds) = self.delta_styles.take() {
            *lock_unpoison(&ds) = Default::default();
        }
        if let Some(wm) = self.host_watermark.take() {
            lock_unpoison(&wm).reset();
        }
        if let Some(cache) = self.host_snapshot_cache.take() {
            cache.clear();
        }
        if let Some(relay) = self.host_relay_queue.take() {
            relay.stop();
        }
        if let Some(dispatch) = self.host_dispatch.take() {
            dispatch.stop_and_clear();
        }
        if let Some(fk) = self.formula_keys.take() {
            lock_unpoison(&fk).clear();
        }
        if let Some(dm) = self.delta_merges.take() {
            let mut g = lock_unpoison(&dm);
            g.clear();
            g.shrink_to_fit();
        }
        if let Some(ml) = self.host_meta_log.take() {
            let mut g = lock_unpoison(&ml);
            g.clear();
            g.shrink_to_fit();
        }
        if let Some(ht) = self.host_threads.take() {
            lock_unpoison(&ht).clear();
        }
        if let Some(hs) = self.host_structs.take() {
            lock_unpoison(&hs).clear_for_drop();
        }
        if let Some(sh) = self.shift_host.take() {
            sh.clear_for_drop();
        }
        if let Some(slot) = self.host_audit_sync.take() {
            *lock_unpoison(&slot) = None;
        }
        while self.events.try_recv().is_ok() {}
        crate::recalc_sched::collect_current_thread_heap();
        sheetcore::formula::request_worker_heap_collect();
    }
}

#[inline]
fn lock_unpoison<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

type StopSignal = Arc<(Mutex<bool>, std::sync::Condvar)>;

fn new_stop_signal() -> StopSignal {
    Arc::new((Mutex::new(false), std::sync::Condvar::new()))
}

fn signal_stop(sig: &StopSignal) {
    let (lock, cvar) = &**sig;
    *lock_unpoison(lock) = true;
    cvar.notify_all();
}

/// 可被 `Net::shutdown()` 立即唤醒的休眠（返回 `true` 表示已收到停止信号）。
fn wait_or_stopped(sig: &StopSignal, alive: &AtomicBool, dur: Duration) -> bool {
    if !alive.load(Ordering::SeqCst) {
        return true;
    }
    let (lock, cvar) = &**sig;
    let g = lock_unpoison(lock);
    if *g || !alive.load(Ordering::SeqCst) {
        return true;
    }
    let (g2, _) = cvar
        .wait_timeout_while(g, dur, |stopped| !*stopped && alive.load(Ordering::SeqCst))
        .unwrap_or_else(|e| e.into_inner());
    *g2 || !alive.load(Ordering::SeqCst)
}

#[cfg(test)]
fn wait_or_stopped_lease(
    sig: &StopSignal,
    alive: &AtomicBool,
    dur: Duration,
    sweep_epoch: &AtomicU64,
) -> bool {
    if !alive.load(Ordering::SeqCst) {
        return true;
    }
    let target = sweep_epoch.load(Ordering::Acquire);
    let (lock, cvar) = &**sig;
    let g = lock_unpoison(lock);
    if *g || !alive.load(Ordering::SeqCst) {
        return true;
    }
    let (g2, _) = cvar
        .wait_timeout_while(g, dur, |stopped| {
            !*stopped
                && alive.load(Ordering::SeqCst)
                && sweep_epoch.load(Ordering::Acquire) == target
        })
        .unwrap_or_else(|e| e.into_inner());
    *g2 || !alive.load(Ordering::SeqCst)
}

/// 确保宿主 accept 线程退出时先关闭并释放 `TcpListener`，再唤醒 `Net::shutdown()`，
/// 杜绝 `shutdown()` 返回后内核 listen backlog 仍短时接收探活连接导致的假 `Reachable`。
struct AcceptExitGuard {
    listener: Option<TcpListener>,
    closed: StopSignal,
}

impl Drop for AcceptExitGuard {
    fn drop(&mut self) {
        self.listener.take();
        signal_stop(&self.closed);
    }
}

fn enable_tcp_keepalive(stream: &TcpStream) {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        #[repr(C)]
        struct TcpKeepalive {
            onoff: u32,
            keepalivetime: u32,
            keepaliveinterval: u32,
        }
        const SIO_KEEPALIVE_VALS: u32 = 0x9800_0004;
        #[link(name = "ws2_32")]
        unsafe extern "system" {
            fn WSAIoctl(
                s: usize,
                dw_io_control_code: u32,
                lpv_in_buffer: *const core::ffi::c_void,
                cb_in_buffer: u32,
                lpv_out_buffer: *mut core::ffi::c_void,
                cb_out_buffer: u32,
                lpcb_bytes_returned: *mut u32,
                lp_overlapped: *mut core::ffi::c_void,
                lp_completion_routine: *const core::ffi::c_void,
            ) -> i32;
        }
        let ka = TcpKeepalive {
            onoff: 1,
            keepalivetime: 15_000,
            keepaliveinterval: 3_000,
        };
        let mut bytes_returned = 0u32;
        unsafe {
            let _ = WSAIoctl(
                stream.as_raw_socket() as usize,
                SIO_KEEPALIVE_VALS,
                (&raw const ka).cast(),
                core::mem::size_of::<TcpKeepalive>() as u32,
                core::ptr::null_mut(),
                0,
                &raw mut bytes_returned,
                core::ptr::null_mut(),
                core::ptr::null(),
            );
        }
    }
    #[cfg(not(windows))]
    {
        let _ = stream;
    }
}

fn track_socket(
    stream: TcpStream, sockets: &Mutex<Vec<Weak<TcpStream>>>, alive: &AtomicBool,
) -> Option<Arc<TcpStream>> {
    enable_tcp_keepalive(&stream);
    let mut active = lock_unpoison(sockets);
    if !alive.load(Ordering::SeqCst) {
        return None;
    }
    active.retain(|s| s.strong_count() > 0);
    let stream = Arc::new(stream);
    active.push(Arc::downgrade(&stream));
    Some(stream)
}

fn write_line_opt<W: Write>(stream: &mut W, s: &str, flush: bool) -> std::io::Result<()> {
    stream.write_all(s.as_bytes())?;
    stream.write_all(b"\n")?;
    if flush {
        stream.flush()
    } else {
        Ok(())
    }
}

fn write_line<W: Write>(stream: &mut W, s: &str) -> std::io::Result<()> {
    write_line_opt(stream, s, true)
}

fn write_binary_frame_opt<W: Write>(stream: &mut W, frame: &[u8], flush: bool) -> std::io::Result<()> {
    stream.write_all(frame)?;
    if flush {
        stream.flush()
    } else {
        Ok(())
    }
}

#[cfg(test)]
fn write_binary_frame<W: Write>(stream: &mut W, frame: &[u8]) -> std::io::Result<()> {
    write_binary_frame_opt(stream, frame, true)
}

/// 宿主写线程内部控制前缀：明文未加密拒绝报文（认证失败时发给尚未建立会话的对端）
const CTRL_RAW_LINE_PREFIX: char = '\u{1}';
/// 宿主写线程内部控制哨兵：写完 v2 `Welcome` 后原子切换至 v3 二进制帧封装（JSON 内层 + Deflate）
const CTRL_ENABLE_BINARY_V3: &str = "\u{2}";
/// 宿主写线程内部控制哨兵：写完 v2 `Welcome` 后原子切换至 v3 紧凑二进制帧封装（`V3_FLAG_COMPACT_BIN` + Deflate）
const CTRL_ENABLE_COMPACT_V3: &str = "\u{3}";
/// 宿主写线程内部控制哨兵：写完 v2 `Welcome` 后原子切换至 v3 二进制帧封装（JSON 内层 + LZ4）
const CTRL_ENABLE_BINARY_V3_LZ4: &str = "\u{4}";
/// 宿主写线程内部控制哨兵：写完 v2 `Welcome` 后原子切换至 v3 紧凑二进制帧封装（Gen 8 + LZ4）
const CTRL_ENABLE_COMPACT_V3_LZ4: &str = "\u{5}";

enum IntroFrame {
    Line(String),
    Prepared(Arc<sheetcore::wire::PreparedPayload>),
    Compact(Vec<u8>),
}

enum WireFrame {
    Text(String),
    Binary(Vec<u8>),
}

/// 首字节自识别读取一帧：
/// - 首字节为 `BINARY_V3_MAGIC (0x02)` 且 `allow_binary == true` 时，按 `[0x02][4B LE len][body]` 读入 v3 二进制帧；
/// - 否则按原有 v2 行分隔文本帧读取（`\n` 结束）。
/// 读取端无需依赖切换时序即可同时支持 v2 与 v3，彻底消除协议切换边界竞态。
fn read_wire_frame<R: BufRead>(
    r: &mut R,
    max: usize,
    allow_binary: bool,
) -> std::io::Result<Option<WireFrame>> {
    let first = loop {
        match r.fill_buf() {
            Ok(b) if b.is_empty() => return Ok(None),
            Ok(b) => break b[0],
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    };
    if first == sheetcore::wire::BINARY_V3_MAGIC {
        if !allow_binary {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "未完成握手前不允许二进制帧",
            ));
        }
        r.consume(1);
        let mut len_buf = [0u8; 4];
        std::io::Read::read_exact(r, &mut len_buf)?;
        let body_len = u32::from_le_bytes(len_buf) as usize;
        if body_len < sheetcore::wire::BINARY_V3_MIN_BODY_LEN || body_len > max {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "二进制报文长度越界",
            ));
        }
        let mut body = Vec::with_capacity(body_len.min(256 * 1024));
        let mut limited = std::io::Read::take(&mut *r, body_len as u64);
        let n = std::io::Read::read_to_end(&mut limited, &mut body)?;
        if n != body_len {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "二进制报文截断",
            ));
        }
        return Ok(Some(WireFrame::Binary(body)));
    }
    read_line_bounded(r, max).map(|opt| opt.map(WireFrame::Text))
}

struct HostOutput {
    writer: BufWriter<TcpStream>,
    sess: sheetcore::wire::Session,
    binary_v3: bool,
    compact_v3: bool,
    use_lz4: bool,
    use_compact_v8: bool,
    scratch: Vec<u8>,
}

impl HostOutput {
    fn new(writer: BufWriter<TcpStream>, sess: sheetcore::wire::Session) -> Self {
        Self {
            writer,
            sess,
            binary_v3: false,
            compact_v3: false,
            use_lz4: false,
            use_compact_v8: false,
            scratch: Vec::new(),
        }
    }

    #[inline]
    fn use_lz4(&self) -> bool {
        self.use_lz4
    }

    #[inline]
    fn wire_codec(&self) -> sheetcore::wire::WireCompression {
        if self.use_lz4 {
            sheetcore::wire::WireCompression::Lz4
        } else {
            sheetcore::wire::WireCompression::Deflate
        }
    }

    fn write_plain_opt(&mut self, plain: &str, flush: bool) -> std::io::Result<()> {
        if self.binary_v3 {
            self.sess
                .seal_binary_with_codec_into(plain, self.wire_codec(), &mut self.scratch);
            let res = write_binary_frame_opt(&mut self.writer, &self.scratch, flush);
            if self.scratch.capacity() > 512 * 1024 {
                self.scratch = Vec::new();
            }
            res
        } else {
            let frame = self.sess.seal(plain);
            write_line_opt(&mut self.writer, &frame, flush)
        }
    }

    fn write_plain(&mut self, plain: &str) -> std::io::Result<()> {
        self.write_plain_opt(plain, true)
    }

    fn write_compact_opt(&mut self, raw: &[u8], flush: bool) -> std::io::Result<()> {
        if self.binary_v3 && self.compact_v3 {
            self.sess
                .seal_compact_binary_with_codec_into(raw, self.wire_codec(), &mut self.scratch);
            let res = write_binary_frame_opt(&mut self.writer, &self.scratch, flush);
            if self.scratch.capacity() > 512 * 1024 {
                self.scratch = Vec::new();
            }
            res
        } else if let Some(msg) = sheetcore::sync::decode_msg_compact(raw)
            && let Ok(plain) = serde_json::to_string(&msg)
        {
            self.write_plain_opt(&plain, flush)
        } else {
            Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "compact frame fallback failed",
            ))
        }
    }

    fn write_prepared_opt(
        &mut self,
        prepared: &sheetcore::wire::PreparedPayload,
        flush: bool,
    ) -> std::io::Result<()> {
        let lz4_unsupported =
            prepared.compression() == sheetcore::wire::WireCompression::Lz4 && !self.use_lz4;
        if self.binary_v3 && (!prepared.is_compact_bin() || self.compact_v3) {
            if lz4_unsupported {
                // Defense-in-depth: never send V3_FLAG_LZ4 to a Gen 7 peer; transcode safely to Deflate.
                if prepared.is_compact_bin() {
                    let Some(raw) = prepared.decode_compact_bytes() else {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "invalid compact LZ4 prepared payload",
                        ));
                    };
                    return self.write_compact_opt(&raw, flush);
                }
                let Some(plain_bytes) = prepared.decode_plain_bytes() else {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "invalid JSON LZ4 prepared payload",
                    ));
                };
                let plain = std::str::from_utf8(&plain_bytes)
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
                return self.write_plain_opt(plain, flush);
            }
            self.sess.seal_prepared_binary_into(prepared, &mut self.scratch);
            let res = write_binary_frame_opt(&mut self.writer, &self.scratch, flush);
            if self.scratch.capacity() > 512 * 1024 {
                self.scratch = Vec::new();
            }
            res
        } else if prepared.is_compact_bin() {
            let Some(raw) = prepared.decode_compact_bytes() else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "invalid compact prepared payload",
                ));
            };
            let Some(msg) = sheetcore::sync::decode_msg_compact(&raw) else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "compact payload transcoding failed",
                ));
            };
            let plain = serde_json::to_string(&msg)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
            self.write_plain_opt(&plain, flush)
        } else {
            let frame = self.sess.seal_prepared(prepared);
            write_line_opt(&mut self.writer, &frame, flush)
        }
    }
}

struct GuestSend {
    last_cell_ts: u64,
    sess: sheetcore::wire::Session,
    batch_ops: bool,
    sort_permutation: bool,
    binary_v3: bool,
    compact_v3: bool,
    use_lz4: bool,
    use_compact_v8: bool,
    scratch: Vec<u8>,
    acks: Arc<Mutex<Receiver<(u64, SortResponse)>>>,
}

impl GuestSend {
    #[inline]
    fn wire_codec(&self) -> sheetcore::wire::WireCompression {
        if self.use_lz4 {
            sheetcore::wire::WireCompression::Lz4
        } else {
            sheetcore::wire::WireCompression::Deflate
        }
    }

    fn write_plain_opt<W: Write>(&mut self, w: &mut W, plain: &str, flush: bool) -> std::io::Result<()> {
        if self.binary_v3 {
            self.sess
                .seal_binary_with_codec_into(plain, self.wire_codec(), &mut self.scratch);
            let res = write_binary_frame_opt(w, &self.scratch, flush);
            if self.scratch.capacity() > 512 * 1024 {
                self.scratch = Vec::new();
            }
            res
        } else {
            let frame = self.sess.seal(plain);
            write_line_opt(w, &frame, flush)
        }
    }

    fn write_plain<W: Write>(&mut self, w: &mut W, plain: &str) -> std::io::Result<()> {
        self.write_plain_opt(w, plain, true)
    }

    fn write_msg_opt<W: Write>(&mut self, w: &mut W, msg: &Msg, flush: bool) -> std::io::Result<()> {
        if self.binary_v3 && self.compact_v3 {
            let raw = sheetcore::sync::encode_msg_compact_for_gen(msg, self.use_compact_v8);
            self.sess
                .seal_compact_binary_with_codec_into(&raw, self.wire_codec(), &mut self.scratch);
            let res = write_binary_frame_opt(w, &self.scratch, flush);
            if self.scratch.capacity() > 512 * 1024 {
                self.scratch = Vec::new();
            }
            res
        } else {
            let plain = serde_json::to_string(msg)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
            self.write_plain_opt(w, &plain, flush)
        }
    }

    fn write_prepared_opt<W: Write>(
        &mut self,
        w: &mut W,
        prepared: &sheetcore::wire::PreparedPayload,
        flush: bool,
    ) -> std::io::Result<()> {
        let lz4_unsupported =
            prepared.compression() == sheetcore::wire::WireCompression::Lz4 && !self.use_lz4;
        if self.binary_v3 && (!prepared.is_compact_bin() || self.compact_v3) {
            if lz4_unsupported {
                if prepared.is_compact_bin() {
                    let Some(raw) = prepared.decode_compact_bytes() else {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "invalid compact LZ4 prepared payload",
                        ));
                    };
                    self.sess.seal_compact_binary_with_codec_into(
                        &raw,
                        self.wire_codec(),
                        &mut self.scratch,
                    );
                    let res = write_binary_frame_opt(w, &self.scratch, flush);
                    if self.scratch.capacity() > 512 * 1024 {
                        self.scratch = Vec::new();
                    }
                    return res;
                }
                let Some(plain_bytes) = prepared.decode_plain_bytes() else {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "invalid JSON LZ4 prepared payload",
                    ));
                };
                let plain = std::str::from_utf8(&plain_bytes)
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
                return self.write_plain_opt(w, plain, flush);
            }
            self.sess.seal_prepared_binary_into(prepared, &mut self.scratch);
            let res = write_binary_frame_opt(w, &self.scratch, flush);
            if self.scratch.capacity() > 512 * 1024 {
                self.scratch = Vec::new();
            }
            res
        } else if prepared.is_compact_bin() {
            let Some(raw) = prepared.decode_compact_bytes() else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "invalid compact prepared payload",
                ));
            };
            let Some(msg) = sheetcore::sync::decode_msg_compact(&raw) else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "compact payload transcoding failed",
                ));
            };
            let plain = serde_json::to_string(&msg)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
            self.write_plain_opt(w, &plain, flush)
        } else {
            let frame = self.sess.seal_prepared(prepared);
            write_line_opt(w, &frame, flush)
        }
    }
}

/// 认证前单行上限：挑战与 Hello 报文都很短，局域网里的陌生连接不该让宿主攒内存
const MAX_PREAUTH_LINE: usize = 64 * 1024;
/// 认证后单行上限（整表快照分片、批量样式等大报文也在其内）
const MAX_LINE: usize = 64 * 1024 * 1024;
/// 宿主同时保持的连接数上限（含未认证的）
const MAX_CONNECTIONS: usize = 64;
/// 单个非回环来源 IP 同时允许的未认证握手连接数上限
const MAX_PREAUTH_PER_IP: usize = 8;
/// 建连后多久不完成 Hello 就断开
const PREAUTH_TIMEOUT: Duration = Duration::from_secs(10);

/// 读一行（去掉行尾 `\n` / `\r\n`）。超过 `max` 字节立即报错断开，不无限攒内存；
/// 对端关闭且没有残留数据时返回 `Ok(None)`。
fn read_line_bounded<R: BufRead>(r: &mut R, max: usize) -> std::io::Result<Option<String>> {
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let avail = match r.fill_buf() {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if avail.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(i) = avail.iter().position(|&b| b == b'\n') {
            if buf.len() + i > max {
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "报文过长"));
            }
            buf.extend_from_slice(&avail[..i]);
            r.consume(i + 1);
            break;
        }
        let n = avail.len();
        if buf.len() + n > max {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "报文过长"));
        }
        buf.extend_from_slice(avail);
        r.consume(n);
    }
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "报文不是 UTF-8"))
}

/// 连接计数守卫：连接线程结束时自动归还名额
struct ConnSlot(Arc<std::sync::atomic::AtomicUsize>);

impl ConnSlot {
    fn try_take(counter: &Arc<std::sync::atomic::AtomicUsize>) -> Option<Self> {
        let mut cur = counter.load(Ordering::SeqCst);
        loop {
            if cur >= MAX_CONNECTIONS {
                return None;
            }
            match counter.compare_exchange(cur, cur + 1, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(_) => return Some(Self(counter.clone())),
                Err(now) => cur = now,
            }
        }
    }
}

impl Drop for ConnSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// 单 IP 未认证握手名额守卫：完成 Hello 或断开时自动归还
struct PreauthIpSlot {
    counts: Arc<Mutex<HashMap<std::net::IpAddr, usize>>>,
    ip: std::net::IpAddr,
}

impl PreauthIpSlot {
    fn try_take(
        counts: &Arc<Mutex<HashMap<std::net::IpAddr, usize>>>,
        ip: std::net::IpAddr,
    ) -> Option<Self> {
        let limit = if ip.is_loopback() {
            MAX_CONNECTIONS
        } else {
            MAX_PREAUTH_PER_IP
        };
        let mut map = lock_unpoison(counts);
        let cnt = map.entry(ip).or_insert(0);
        if *cnt >= limit {
            return None;
        }
        *cnt += 1;
        Some(Self {
            counts: counts.clone(),
            ip,
        })
    }
}

impl Drop for PreauthIpSlot {
    fn drop(&mut self) {
        let mut map = lock_unpoison(&self.counts);
        if let Some(cnt) = map.get_mut(&self.ip) {
            if *cnt <= 1 {
                map.remove(&self.ip);
            } else {
                *cnt -= 1;
            }
        }
    }
}

/// 结构改动后，宿主的操作日志、样式表、租约表与光标表都要同步平移坐标，
/// 否则后来加入的人或在线持锁者会停留在旧坐标。
fn update_host_ops(
    state: &Mutex<Arc<Grid<Op>>>,
    delta: &Mutex<Arc<Grid<Op>>>,
    formula_keys: &Mutex<BTreeSet<(usize, u32, u32)>>,
    max_clock: &AtomicU64,
    ops: &[Op],
) {
    update_host_shared_ops(
        state,
        delta,
        formula_keys,
        max_clock,
        ops.iter().cloned().map(Arc::new),
    );
}

fn update_host_shared_ops(
    state: &Mutex<Arc<Grid<Op>>>,
    delta: &Mutex<Arc<Grid<Op>>>,
    formula_keys: &Mutex<BTreeSet<(usize, u32, u32)>>,
    max_clock: &AtomicU64,
    ops: impl IntoIterator<Item = Arc<Op>>,
) -> bool {
    let iter = ops.into_iter();
    if iter.size_hint().0 > 64 {
        let mut batch: Vec<(SeqKey, Arc<Op>)> = Vec::with_capacity(iter.size_hint().0);
        let mut batch_max_ts = 0u64;
        for op in iter {
            batch_max_ts = batch_max_ts.max(op.ts);
            batch.push(((op.sheet, op.row, op.col), op));
        }
        if batch.is_empty() {
            return false;
        }
        if !batch.windows(2).all(|w| w[0].0 < w[1].0) {
            batch.sort_by(|a, b| {
                a.0.cmp(&b.0)
                    .then_with(|| (a.1.ts, a.1.site).cmp(&(b.1.ts, b.1.site)))
            });
            let mut write = 0usize;
            for read in 0..batch.len() {
                if write > 0 && batch[write - 1].0 == batch[read].0 {
                    let prev = &batch[write - 1].1;
                    let cur = &batch[read].1;
                    if (cur.ts, cur.site) > (prev.ts, prev.site) {
                        batch[write - 1] = batch[read].clone();
                    }
                } else {
                    if write != read {
                        batch[write] = batch[read].clone();
                    }
                    write += 1;
                }
            }
            batch.truncate(write);
        }

        let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
        let mut delta = delta.lock().unwrap_or_else(|e| e.into_inner());
        let mut fk = formula_keys.lock().unwrap_or_else(|e| e.into_inner());
        let shared_tree = Arc::ptr_eq(&state, &delta);
        let fk_was_empty = fk.is_empty();
        let mut new_fkeys: Vec<SeqKey> = Vec::new();
        let mut rem_fkeys: Vec<SeqKey> = Vec::new();

        if shared_tree {
            let next_state = state.update_many(batch, |key, op, cur| {
                let wins = cur.is_none_or(|(_, v)| (op.ts, op.site) > (v.ts, v.site));
                if wins {
                    if op.formula.is_some() {
                        new_fkeys.push(key);
                    } else if !fk_was_empty && cur.is_some_and(|(_, v)| v.formula.is_some()) {
                        rem_fkeys.push(key);
                    }
                    Some((key, op))
                } else {
                    cur.map(|(k, v)| (*k, Arc::clone(v)))
                }
            });
            *state = Arc::new(next_state);
            *delta = Arc::clone(&state);
        } else {
            let next_state = state.update_many(
                batch.iter().map(|(k, op)| (*k, Arc::clone(op))),
                |key, op, cur| {
                    let wins = cur.is_none_or(|(_, v)| (op.ts, op.site) > (v.ts, v.site));
                    if wins {
                        if op.formula.is_some() {
                            new_fkeys.push(key);
                        } else if !fk_was_empty && cur.is_some_and(|(_, v)| v.formula.is_some()) {
                            rem_fkeys.push(key);
                        }
                        Some((key, op))
                    } else {
                        cur.map(|(k, v)| (*k, Arc::clone(v)))
                    }
                },
            );
            let next_delta = delta.update_many(batch, |key, op, cur| {
                let wins = cur.is_none_or(|(_, v)| (op.ts, op.site) > (v.ts, v.site));
                if wins {
                    Some((key, op))
                } else {
                    cur.map(|(k, v)| (*k, Arc::clone(v)))
                }
            });
            *state = Arc::new(next_state);
            *delta = Arc::new(next_delta);
        }

        let mut touched_formula = false;
        for key in new_fkeys {
            fk.insert(key);
            touched_formula = true;
        }
        for key in rem_fkeys {
            if fk.remove(&key) {
                touched_formula = true;
            }
        }
        if batch_max_ts > 0 {
            max_clock.fetch_max(batch_max_ts, Ordering::AcqRel);
        }
        return touched_formula;
    }

    let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
    let mut delta = delta.lock().unwrap_or_else(|e| e.into_inner());
    let mut fk = formula_keys.lock().unwrap_or_else(|e| e.into_inner());
    let shared_tree = Arc::ptr_eq(&state, &delta);
    if shared_tree {
        // Detach `delta`'s alias temporarily so `Arc::make_mut(&mut state)` mutates in place
        // without triggering a CoW clone when no snapshot is reading, then re-alias after.
        *delta = Default::default();
    }
    let state_map = Arc::make_mut(&mut state);
    let mut delta_map = (!shared_tree).then(|| Arc::make_mut(&mut delta));
    let mut batch_max_ts = 0u64;
    let mut touched_formula = false;
    for op in iter {
        batch_max_ts = batch_max_ts.max(op.ts);
        let key = (op.sheet, op.row, op.col);
        let wins = state_map
            .get(&key)
            .is_none_or(|v| (op.ts, op.site) > (v.ts, v.site));
        let has_formula = op.formula.is_some();
        if let Some(dmap) = delta_map.as_deref_mut() {
            if wins {
                state_map.insert_cow(key, Arc::clone(&op));
            }
            upsert(dmap, &op);
        } else if wins {
            state_map.insert_cow(key, op);
        }
        if wins {
            if has_formula {
                fk.insert(key);
                touched_formula = true;
            } else if !fk.is_empty() && fk.remove(&key) {
                touched_formula = true;
            }
        }
    }
    drop(delta_map);
    if shared_tree {
        *delta = Arc::clone(&state);
    }
    if batch_max_ts > 0 {
        max_clock.fetch_max(batch_max_ts, Ordering::AcqRel);
    }
    touched_formula
}

fn update_formula_keys_for_sort(
    formula_keys: &Mutex<BTreeSet<(usize, u32, u32)>>,
    ops: &[Arc<Op>],
) {
    let mut fk = formula_keys.lock().unwrap_or_else(|e| e.into_inner());
    for op in ops {
        let key = (op.sheet, op.row, op.col);
        if op.formula.is_some() {
            fk.insert(key);
        } else {
            fk.remove(&key);
        }
    }
}

fn update_host_styles(state: &SharedStyles, delta: &SharedStyles, sheet: usize,
                      items: &[(u32, u32, sheetcore::style::CellStyle)]) {
    if items.is_empty() {
        return;
    }
    let mut shared_by_hash: HashMap<u64, Vec<Arc<sheetcore::style::CellStyle>>> = HashMap::new();
    let mut last_shared: Option<Arc<sheetcore::style::CellStyle>> = None;
    let mut intern = |style: &sheetcore::style::CellStyle| -> Arc<sheetcore::style::CellStyle> {
        if let Some(prev) = &last_shared
            && prev.as_ref() == style
        {
            return Arc::clone(prev);
        }
        let h = sheetcore::sync::cell_style_hash(style);
        let bucket = shared_by_hash.entry(h).or_default();
        let resolved = if let Some(found) = bucket.iter().find(|s| s.as_ref() == style) {
            Arc::clone(found)
        } else {
            let arc = Arc::new(style.clone());
            bucket.push(Arc::clone(&arc));
            arc
        };
        last_shared = Some(Arc::clone(&resolved));
        resolved
    };

    if items.len() > 64 {
        let mut batch: Vec<(SeqKey, Arc<sheetcore::style::CellStyle>)> =
            Vec::with_capacity(items.len());
        for (row, col, style) in items {
            batch.push(((sheet, *row, *col), intern(style)));
        }
        if !batch.windows(2).all(|w| w[0].0 < w[1].0) {
            batch.sort_by_key(|(k, _)| *k);
            let mut write = 0usize;
            for read in 0..batch.len() {
                if write > 0 && batch[write - 1].0 == batch[read].0 {
                    batch[write - 1] = batch[read].clone();
                } else {
                    if write != read {
                        batch[write] = batch[read].clone();
                    }
                    write += 1;
                }
            }
            batch.truncate(write);
        }
        let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
        let mut delta = delta.lock().unwrap_or_else(|e| e.into_inner());
        let shared_tree = Arc::ptr_eq(&state, &delta);
        if shared_tree {
            let next_state = state.insert_many(batch);
            *state = Arc::new(next_state);
            *delta = Arc::clone(&state);
        } else {
            let next_state = state.insert_many(batch.iter().map(|(k, s)| (*k, Arc::clone(s))));
            let next_delta = delta.insert_many(batch);
            *state = Arc::new(next_state);
            *delta = Arc::new(next_delta);
        }
        return;
    }

    let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
    let mut delta = delta.lock().unwrap_or_else(|e| e.into_inner());
    let shared_tree = Arc::ptr_eq(&state, &delta);
    if shared_tree {
        *delta = Default::default();
    }
    let state_map = Arc::make_mut(&mut state);
    let mut delta_map = (!shared_tree).then(|| Arc::make_mut(&mut delta));
    for (row, col, style) in items {
        let key = (sheet, *row, *col);
        let shared = intern(style);
        if let Some(dmap) = delta_map.as_deref_mut() {
            state_map.insert_cow(key, Arc::clone(&shared));
            dmap.insert_cow(key, shared);
        } else {
            state_map.insert_cow(key, shared);
        }
    }
    drop(delta_map);
    if shared_tree {
        *delta = Arc::clone(&state);
    }
}

/// Apply palette-indexed style updates and style clears (`None`) directly from
/// `PortableAxisCell` slices without cloning or re-hashing `CellStyle` per cell.
/// Uses `immutable_chunkmap::Map::insert_many` / `update_many` for large batches while
/// preserving exact `state` / `delta` CoW sharing and clear-marker semantics.
fn update_host_palette_cells_styles(
    state: &SharedStyles,
    delta: &SharedStyles,
    palette: &[(
        sheetcore::style::CellStyle,
        sheetcore::cell_shift_patch::StyleExtras,
    )],
    cells: &[sheetcore::axis_structural_sync::PortableAxisCell],
    skip_none_styles: bool,
) -> usize {
    if cells.is_empty() {
        return 0;
    }
    let shared_palette: Vec<Arc<sheetcore::style::CellStyle>> =
        palette.iter().map(|(s, _)| Arc::new(s.clone())).collect();
    let pal_len = shared_palette.len();
    let resolve_idx = |idx: Option<u16>| idx.filter(|&i| (i as usize) < pal_len);

    if cells.len() <= 64 {
        let mut applied = 0usize;
        let has_clears = !skip_none_styles && cells.iter().any(|c| resolve_idx(c.style_idx).is_none());
        let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
        let mut delta = delta.lock().unwrap_or_else(|e| e.into_inner());
        let shared_tree = Arc::ptr_eq(&state, &delta);
        if shared_tree && !has_clears {
            *delta = Default::default();
        }
        let state_map = Arc::make_mut(&mut state);
        let mut delta_map = if shared_tree && !has_clears {
            None
        } else {
            Some(Arc::make_mut(&mut delta))
        };
        let default_clear: Option<Arc<sheetcore::style::CellStyle>> =
            has_clears.then(|| Arc::new(sheetcore::style::CellStyle::default_dark()));
        for c in cells {
            let resolved = resolve_idx(c.style_idx);
            if skip_none_styles && resolved.is_none() {
                continue;
            }
            applied += 1;
            let key = (c.sheet, c.row, c.col);
            match resolved {
                Some(idx) => {
                    let shared = Arc::clone(&shared_palette[idx as usize]);
                    if let Some(dmap) = delta_map.as_deref_mut() {
                        state_map.insert_cow(key, Arc::clone(&shared));
                        dmap.insert_cow(key, shared);
                    } else {
                        state_map.insert_cow(key, shared);
                    }
                }
                None => {
                    if state_map.get(&key).is_some() {
                        state_map.remove_cow(&key);
                    }
                    if let (Some(dmap), Some(clear_marker)) =
                        (delta_map.as_deref_mut(), default_clear.as_ref())
                    {
                        dmap.insert_cow(key, Arc::clone(clear_marker));
                    }
                }
            }
        }
        drop(delta_map);
        if shared_tree && !has_clears {
            *delta = Arc::clone(&state);
        }
        return applied;
    }

    let mut entries: Vec<(SeqKey, Option<u16>)> = Vec::with_capacity(cells.len());
    let mut has_clears = false;
    let mut any_styled = false;
    for c in cells {
        let resolved = resolve_idx(c.style_idx);
        if skip_none_styles && resolved.is_none() {
            continue;
        }
        if resolved.is_some() {
            any_styled = true;
        } else {
            has_clears = true;
        }
        entries.push(((c.sheet, c.row, c.col), resolved));
    }
    if entries.is_empty() {
        return 0;
    }
    if !entries.windows(2).all(|w| w[0].0 < w[1].0) {
        entries.sort_by_key(|&(k, _)| k);
        let mut write = 0usize;
        for read in 0..entries.len() {
            if write > 0 && entries[write - 1].0 == entries[read].0 {
                entries[write - 1] = entries[read];
            } else {
                entries[write] = entries[read];
                write += 1;
            }
        }
        entries.truncate(write);
        has_clears = entries.iter().any(|&(_, idx)| idx.is_none());
        any_styled = entries.iter().any(|&(_, idx)| idx.is_some());
    }
    let count = entries.len();
    let first_key = entries[0].0;
    let last_key = entries[count - 1].0;

    let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
    let mut delta = delta.lock().unwrap_or_else(|e| e.into_inner());
    let shared_tree = Arc::ptr_eq(&state, &delta);

    if !has_clears {
        let next_state = state.insert_many(entries.iter().filter_map(|&(k, idx)| {
            idx.map(|i| (k, Arc::clone(&shared_palette[i as usize])))
        }));
        *state = Arc::new(next_state);
        if shared_tree {
            *delta = Arc::clone(&state);
        } else {
            let next_delta = delta.insert_many(entries.iter().filter_map(|&(k, idx)| {
                idx.map(|i| (k, Arc::clone(&shared_palette[i as usize])))
            }));
            *delta = Arc::new(next_delta);
        }
    } else {
        let state_has_overlap =
            state.len() > 0 && state.range(first_key..=last_key).next().is_some();
        if state_has_overlap {
            let next_state = state.update_many(entries.iter().copied(), |key, idx_opt, _| {
                idx_opt.map(|i| (key, Arc::clone(&shared_palette[i as usize])))
            });
            *state = Arc::new(next_state);
        } else if any_styled {
            let next_state = state.insert_many(entries.iter().filter_map(|&(k, idx)| {
                idx.map(|i| (k, Arc::clone(&shared_palette[i as usize])))
            }));
            *state = Arc::new(next_state);
        }
        let default_clear = Arc::new(sheetcore::style::CellStyle::default_dark());
        let next_delta = delta.insert_many(entries.iter().map(|&(k, idx_opt)| {
            let arc = idx_opt
                .map(|i| Arc::clone(&shared_palette[i as usize]))
                .unwrap_or_else(|| Arc::clone(&default_clear));
            (k, arc)
        }));
        *delta = Arc::new(next_delta);
    }
    count
}

/// 按调色板索引直接写入宿主共享样式表（仅分配 `palette.len()` 个 `Arc<CellStyle>`，零逐格哈希与深拷贝）。
fn update_host_palette_styles(
    state: &SharedStyles,
    delta: &SharedStyles,
    sheet: usize,
    palette: &[sheetcore::style::CellStyle],
    items: &[(u32, u32, u16)],
) {
    let shared_palette: Vec<Arc<sheetcore::style::CellStyle>> =
        palette.iter().cloned().map(Arc::new).collect();
    let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
    let mut delta = delta.lock().unwrap_or_else(|e| e.into_inner());
    let shared_tree = Arc::ptr_eq(&state, &delta);
    if shared_tree {
        *delta = Default::default();
    }
    let state_map = Arc::make_mut(&mut state);
    let mut delta_map = (!shared_tree).then(|| Arc::make_mut(&mut delta));
    for &(row, col, idx) in items {
        if let Some(shared) = shared_palette.get(idx as usize) {
            let key = (sheet, row, col);
            state_map.insert_cow(key, Arc::clone(shared));
            if let Some(dmap) = delta_map.as_deref_mut() {
                dmap.insert_cow(key, Arc::clone(shared));
            }
        }
    }
    drop(delta_map);
    if shared_tree {
        *delta = Arc::clone(&state);
    }
}

fn shift_structural_merge_rect(
    rect: (u32, u32, u32, u32),
    op: &sheetcore::structural::Structural,
) -> Option<(u32, u32, u32, u32)> {
    op.shift_merge_rect(rect)
}

fn shift_delta_merges_batch(
    delta_merges: &Mutex<DeltaMergeLog>,
    sheet: usize,
    batch: &sheetcore::sync::StructuralBatch,
) {
    if batch.is_empty() {
        return;
    }
    let mut dm = delta_merges.lock().unwrap_or_else(|e| e.into_inner());
    if dm.is_empty() {
        return;
    }
    let mut next = DeltaMergeLog::with_capacity(dm.len());
    for (msh, r1, c1, r2, c2, on) in dm.drain(..) {
        if msh == sheet {
            if let Some((nr1, nc1, nr2, nc2)) = batch.map_merge_rect((r1, c1, r2, c2)) {
                next.push_back((msh, nr1, nc1, nr2, nc2, on));
            }
        } else {
            next.push_back((msh, r1, c1, r2, c2, on));
        }
    }
    *dm = next;
}

fn shift_grid_batch<V>(
    grid: &SharedGrid<V>,
    sheet: usize,
    batch: &sheetcore::sync::StructuralBatch,
    mut relocate: impl FnMut(&mut Arc<V>, u32, u32),
) {
    if batch.is_empty() {
        return;
    }
    let mut root = grid.lock().unwrap_or_else(|e| e.into_inner());
    if root.len() == 0 {
        return;
    }
    let last = (sheet, u32::MAX, u32::MAX);
    let has_rows = batch.has_row_ops();
    let has_cols = batch.has_col_ops();
    let first_probe = if has_rows && !has_cols {
        (sheet, batch.min_row_at().unwrap_or(0), 0)
    } else {
        (sheet, 0, 0)
    };
    if root.range(first_probe..=last).next().is_none() {
        return;
    }
    if has_rows && !has_cols {
        let has_before = root.range(..first_probe).next().is_some();
        let has_after = sheet
            .checked_add(1)
            .is_some_and(|ns| root.range((ns, 0, 0)..).next().is_some());
        if !has_before && !has_after {
            let mut moved = Vec::new();
            for (&key, value) in root.range(first_probe..=last) {
                if let Some((r, c)) = batch.map_coord(key.1, key.2) {
                    let mut value = value.clone();
                    relocate(&mut value, r, c);
                    moved.push(((sheet, r, c), value));
                }
            }
            *root = Arc::new(if moved.is_empty() {
                Grid::new()
            } else {
                Grid::new().insert_many(moved)
            });
            return;
        }
    }
    let mut removed_keys = Vec::new();
    let mut moved = Vec::new();
    {
        let mut collect = |first, range_last| {
            for (&key, value) in root.range(first..=range_last) {
                removed_keys.push(key);
                if let Some((r, c)) = batch.map_coord(key.1, key.2) {
                    let mut value = value.clone();
                    relocate(&mut value, r, c);
                    moved.push(((sheet, r, c), value));
                }
            }
        };
        if has_rows && !has_cols {
            collect(first_probe, last);
        } else if !has_rows && has_cols {
            let min_c = batch.min_col_at().unwrap_or(0);
            if min_c == 0 {
                collect((sheet, 0, 0), last);
            } else {
                let mut from = 0u32;
                while let Some((&(_, row, _), _)) = root.range((sheet, from, 0)..=last).next() {
                    collect((sheet, row, min_c), (sheet, row, u32::MAX));
                    let Some(next) = row.checked_add(1) else {
                        break;
                    };
                    from = next;
                }
            }
        } else {
            collect((sheet, 0, 0), last);
        }
    }
    if removed_keys.len() > 64 {
        let without = root.remove_many(removed_keys);
        *root = Arc::new(if moved.is_empty() {
            without
        } else {
            without.insert_many(moved)
        });
    } else {
        let target = Arc::make_mut(&mut root);
        for key in &removed_keys {
            target.remove_cow(key);
        }
        for (key, value) in moved {
            target.insert_cow(key, value);
        }
    }
}

fn materialize_shared_baseline(baseline: &SharedBaseline) {
    let mut base_guard = baseline.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(base_arc) = base_guard.as_mut()
        && base_arc.has_pending_structural()
    {
        Arc::make_mut(base_arc).materialize();
    }
}

#[allow(clippy::too_many_arguments)]
fn shift_state_batch(
    baseline: &SharedBaseline,
    formula_keys: &Mutex<BTreeSet<(usize, u32, u32)>>,
    state: &SharedGrid<Op>,
    delta_ops: &SharedGrid<Op>,
    base_hash: &Arc<Mutex<String>>,
    styles: &SharedStyles,
    delta_styles: &SharedStyles,
    locks: &Arc<Mutex<sheetcore::sync::LockTable>>,
    cursors: &Arc<Mutex<HashMap<u32, Cursor>>>,
    names: &[String],
    sheet: usize,
    batch: &sheetcore::sync::StructuralBatch,
) {
    base_hash.lock().unwrap_or_else(|e| e.into_inner()).clear();
    if batch.is_empty() {
        return;
    }
    let biff8 = {
        let mut base_guard = baseline.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(base_arc) = base_guard.as_mut() {
            Arc::make_mut(base_arc).shift_structural_batch(sheet, batch);
        }
        base_guard.as_ref().is_some_and(|base| base.biff8)
    };
    let active_formulas: Vec<(usize, u32, u32)> = {
        let mut fk = formula_keys.lock().unwrap_or_else(|e| e.into_inner());
        batch.shift_coord_set(&mut fk, sheet);
        fk.iter().copied().collect()
    };
    let shared_ops = {
        let s = lock_unpoison(state);
        let mut d = lock_unpoison(delta_ops);
        let eq = Arc::ptr_eq(&s, &d);
        if eq {
            *d = Default::default();
        }
        eq
    };
    let op_grids: &[&SharedGrid<Op>] = if shared_ops { &[state] } else { &[state, delta_ops] };
    for &cells in op_grids {
        shift_grid_batch(cells, sheet, batch, |value, row, col| {
            let cell = Arc::make_mut(value);
            cell.row = row;
            cell.col = col;
        });
        if !active_formulas.is_empty()
            && let Some(target_name) = names.get(sheet)
        {
            let mut grid = cells.lock().unwrap_or_else(|e| e.into_inner());
            let mut updates = Vec::new();
            for &key in &active_formulas {
                if let Some(cell) = grid.get(&key)
                    && let Some(own_name) = names.get(cell.sheet)
                    && let Some(formula) = cell.formula.as_deref()
                    && let Some(rewritten) =
                        batch.rewrite_formula(formula, own_name, target_name, biff8)
                {
                    let mut changed = (**cell).clone();
                    changed.formula = Some(Arc::from(rewritten));
                    updates.push((key, Arc::new(changed)));
                }
            }
            if !updates.is_empty() {
                let target = Arc::make_mut(&mut grid);
                for (key, changed) in updates {
                    target.insert_cow(key, changed);
                }
            }
        }
    }
    if shared_ops {
        let s = lock_unpoison(state);
        *lock_unpoison(delta_ops) = Arc::clone(&s);
    }
    let shared_styles = {
        let s = lock_unpoison(styles);
        let mut d = lock_unpoison(delta_styles);
        let eq = Arc::ptr_eq(&s, &d);
        if eq {
            *d = Default::default();
        }
        eq
    };
    if shared_styles {
        shift_grid_batch(styles, sheet, batch, |_, _, _| {});
        let s = lock_unpoison(styles);
        *lock_unpoison(delta_styles) = Arc::clone(&s);
    } else {
        for styles in [styles, delta_styles] {
            shift_grid_batch(styles, sheet, batch, |_, _, _| {});
        }
    }
    locks
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .shift_structural_batch(sheet, batch);
    {
        let mut cm = cursors.lock().unwrap_or_else(|e| e.into_inner());
        for cur in cm.values_mut() {
            if cur.sheet == sheet
                && let Some((nr, nc)) = batch.map_coord(cur.row, cur.col)
            {
                cur.row = nr;
                cur.col = nc;
            }
        }
    }
}

fn shift_delta_merges(
    delta_merges: &Mutex<DeltaMergeLog>,
    sheet: usize,
    op: &sheetcore::structural::Structural,
) {
    let mut dm = delta_merges.lock().unwrap_or_else(|e| e.into_inner());
    if dm.is_empty() {
        return;
    }
    let mut next = DeltaMergeLog::with_capacity(dm.len());
    for (msh, r1, c1, r2, c2, on) in dm.drain(..) {
        if msh == sheet {
            if let Some((nr1, nc1, nr2, nc2)) =
                shift_structural_merge_rect((r1, c1, r2, c2), op)
            {
                next.push_back((msh, nr1, nc1, nr2, nc2, on));
            }
        } else {
            next.push_back((msh, r1, c1, r2, c2, on));
        }
    }
    *dm = next;
}

fn shift_state(
    baseline: &SharedBaseline,
    formula_keys: &Mutex<BTreeSet<(usize, u32, u32)>>,
    state: &SharedGrid<Op>,
    delta_ops: &SharedGrid<Op>,
    base_hash: &Arc<Mutex<String>>,
    styles: &SharedStyles,
    delta_styles: &SharedStyles,
    locks: &Arc<Mutex<sheetcore::sync::LockTable>>,
    cursors: &Arc<Mutex<HashMap<u32, Cursor>>>,
    names: &[String],
    sheet: usize,
    op: &sheetcore::structural::Structural,
) {
    let map = |r: u32, c: u32| sheetcore::sync::shift_structural_coord(r, c, op);
    base_hash.lock().unwrap_or_else(|e| e.into_inner()).clear();
    let biff8 = {
        let mut base_guard = baseline.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(base_arc) = base_guard.as_mut() {
            Arc::make_mut(base_arc).shift_structural(sheet, op);
        }
        base_guard.as_ref().is_some_and(|base| base.biff8)
    };
    let shifts = sheetcore::sync::structural_reference_shifts(names, sheet, op);
    let active_formulas: Vec<(usize, u32, u32)> = {
        let mut fk = formula_keys.lock().unwrap_or_else(|e| e.into_inner());
        sheetcore::sync::shift_coord_set(&mut fk, sheet, op);
        fk.iter().copied().collect()
    };
    let shared_ops = {
        let s = lock_unpoison(state);
        let mut d = lock_unpoison(delta_ops);
        let eq = Arc::ptr_eq(&s, &d);
        if eq {
            *d = Default::default();
        }
        eq
    };
    let op_grids: &[&SharedGrid<Op>] = if shared_ops { &[state] } else { &[state, delta_ops] };
    for &cells in op_grids {
        shift_grid(cells, sheet, op, |value, row, col| {
            let cell = Arc::make_mut(value);
            cell.row = row;
            cell.col = col;
        });
        if !active_formulas.is_empty() {
            let mut grid = cells.lock().unwrap_or_else(|e| e.into_inner());
            let mut updates = Vec::new();
            for &key in &active_formulas {
                if let Some(cell) = grid.get(&key) {
                    if let Some(formula) = cell.shifted_formula_for_source(&shifts, biff8) {
                        let mut changed = (**cell).clone();
                        changed.formula = Some(Arc::from(formula));
                        updates.push((key, Arc::new(changed)));
                    }
                }
            }
            if !updates.is_empty() {
                let target = Arc::make_mut(&mut grid);
                for (key, changed) in updates {
                    target.insert_cow(key, changed);
                }
            }
        }
    }
    if shared_ops {
        let s = lock_unpoison(state);
        *lock_unpoison(delta_ops) = Arc::clone(&s);
    }
    let shared_styles = {
        let s = lock_unpoison(styles);
        let mut d = lock_unpoison(delta_styles);
        let eq = Arc::ptr_eq(&s, &d);
        if eq {
            *d = Default::default();
        }
        eq
    };
    if shared_styles {
        shift_grid(styles, sheet, op, |_, _, _| {});
        let s = lock_unpoison(styles);
        *lock_unpoison(delta_styles) = Arc::clone(&s);
    } else {
        for styles in [styles, delta_styles] {
            shift_grid(styles, sheet, op, |_, _, _| {});
        }
    }
    locks.lock().unwrap_or_else(|e| e.into_inner()).shift_structural(sheet, op);
    {
        let mut cm = cursors.lock().unwrap_or_else(|e| e.into_inner());
        for cur in cm.values_mut() {
            if cur.sheet == sheet {
                if let Some((nr, nc)) = map(cur.row, cur.col) {
                    cur.row = nr;
                    cur.col = nc;
                }
            }
        }
    }
}

fn permute_grid<T: Clone>(
    grid: &SharedGrid<T>,
    sheet: usize,
    axis: sheetcore::refs::Axis,
    from: u32,
    n: u32,
    at: u32,
    mut relocate: impl FnMut(&mut Arc<T>, u32, u32),
) {
    let lo = from.min(at);
    let hi = from
        .saturating_add(n)
        .max(at.saturating_add(n))
        .saturating_sub(1);
    let mut guard = grid.lock().unwrap_or_else(|e| e.into_inner());
    let source = guard.clone();
    let mut moved = Vec::new();
    let target = Arc::make_mut(&mut guard);
    let mut permute = |first, last| {
        for (&key, val) in source.range(first..=last) {
            target.remove_cow(&key);
            if let Some((r, c)) =
                sheetcore::sync::permute_axis_coord(key.1, key.2, axis, from, n, at)
            {
                let mut next = val.clone();
                relocate(&mut next, r, c);
                moved.push(((sheet, r, c), next));
            }
        }
    };
    match axis {
        sheetcore::refs::Axis::Row => permute((sheet, lo, 0), (sheet, hi, u32::MAX)),
        sheetcore::refs::Axis::Col => {
            let last = (sheet, u32::MAX, u32::MAX);
            let mut row_from = 0u32;
            while let Some((&(_, row, _), _)) = source.range((sheet, row_from, 0)..=last).next() {
                permute((sheet, row, lo), (sheet, row, hi));
                let Some(next) = row.checked_add(1) else {
                    break;
                };
                row_from = next;
            }
        }
    }
    for (key, val) in moved {
        target.insert_cow(key, val);
    }
}

fn host_structural_tail_overflow(
    baseline: &SharedBaseline,
    state: &SharedGrid<Op>,
    styles: &SharedStyles,
    merges: &Mutex<DeltaMergeLog>,
    threads: &HostThreads,
    wm: &Mutex<HostWatermark>,
    sheet: usize,
    op: &sheetcore::structural::Structural,
) -> Option<String> {
    use sheetcore::structural::{CellShiftConflict, Structural as S};
    use sheetcore::sync::{MAX_COLS, MAX_ROWS, ValueWire};

    let overflow = || Some(CellShiftConflict::Overflow.message().to_string());
    let (is_row, at, n, limit) = match *op {
        S::InsertRows { at, n } => (true, at, n, MAX_ROWS),
        S::InsertCols { at, n } => (false, at, n, MAX_COLS),
        S::DeleteRows { .. } | S::DeleteCols { .. } => return None,
    };
    if n == 0 {
        return None;
    }
    if at >= limit || n > limit || at.saturating_add(n) > limit {
        return overflow();
    }
    let first = at.max(limit - n);
    let last_row = MAX_ROWS - 1;
    let last_col = MAX_COLS - 1;

    // 1. Live ops grid
    let state_guard = lock_unpoison(state);
    if is_row {
        if state_guard
            .range((sheet, first, 0)..=(sheet, last_row, last_col))
            .any(|(_, op)| !matches!(op.value, ValueWire::Empty) || op.formula.is_some())
        {
            return overflow();
        }
    } else if state_guard
        .range((sheet, 0, 0)..=(sheet, last_row, last_col))
        .any(|(&(_, _, c), op)| {
            c >= first && (!matches!(op.value, ValueWire::Empty) || op.formula.is_some())
        })
    {
        return overflow();
    }

    // 2. Baseline workbook cells & explicit styles (respecting live blank overwrites)
    if let Some(base) = lock_unpoison(baseline).as_ref()
        && sheet < base.sheet_count()
    {
        let rect = if is_row {
            (first, 0, last_row, last_col)
        } else {
            (0, first, last_row, last_col)
        };
        let cell_overflow = base.any_cell_in_rect(sheet, rect, |row, col, cell| {
            if cell.is_blank() {
                return false;
            }
            let cleared = state_guard
                .get(&(sheet, row, col))
                .is_some_and(|op| matches!(op.value, ValueWire::Empty) && op.formula.is_none());
            !cleared
        });
        if cell_overflow || base.has_any_style_in_rect(sheet, rect) {
            return overflow();
        }
    }
    drop(state_guard);

    // 3. Live explicit cell styles
    {
        let styles_guard = lock_unpoison(styles);
        let style_hit = if is_row {
            styles_guard
                .range((sheet, first, 0)..=(sheet, last_row, last_col))
                .next()
                .is_some()
        } else {
            styles_guard
                .range((sheet, 0, 0)..=(sheet, last_row, last_col))
                .any(|(&(_, _, c), _)| c >= first)
        };
        if style_hit {
            return overflow();
        }
    }

    // 4. Active merges
    {
        let mut active: BTreeSet<(u32, u32, u32, u32)> = BTreeSet::new();
        for &(msh, r1, c1, r2, c2, on) in lock_unpoison(merges).iter() {
            if msh == sheet {
                if on {
                    active.insert((r1, c1, r2, c2));
                } else {
                    active.remove(&(r1, c1, r2, c2));
                }
            }
        }
        if active
            .iter()
            .any(|&(_, _, r2, c2)| if is_row { r2 >= first } else { c2 >= first })
        {
            return overflow();
        }
    }

    // 5. Comments / threads
    if lock_unpoison(threads)
        .keys()
        .any(|&(s, r, c)| s == sheet && if is_row { r >= first } else { c >= first })
    {
        return overflow();
    }

    // 6. Axis default styles tracked in HostWatermark
    {
        let wm_guard = lock_unpoison(wm);
        let axis_hit = if is_row {
            wm_guard.axis_rows.get(&sheet).is_some_and(|m| {
                m.range(first..).any(|(_, (st, _))| st.is_some())
            })
        } else {
            wm_guard.axis_cols.get(&sheet).is_some_and(|m| {
                m.range(first..).any(|(_, (st, _))| st.is_some())
            })
        };
        if axis_hit {
            return overflow();
        }
    }

    None
}

#[allow(clippy::too_many_arguments)]
fn permute_state(
    baseline: &SharedBaseline,
    formula_keys: &Mutex<BTreeSet<(usize, u32, u32)>>,
    state: &SharedGrid<Op>,
    delta_ops: &SharedGrid<Op>,
    base_hash: &Arc<Mutex<String>>,
    styles: &SharedStyles,
    delta_styles: &SharedStyles,
    locks: &Arc<Mutex<sheetcore::sync::LockTable>>,
    cursors: &Arc<Mutex<HashMap<u32, Cursor>>>,
    threads: &HostThreads,
    merges: &Arc<Mutex<DeltaMergeLog>>,
    names: &[String],
    sheet: usize,
    axis: sheetcore::refs::Axis,
    from: u32,
    n: u32,
    at: u32,
) {
    let map = |r: u32, c: u32| sheetcore::sync::permute_axis_coord(r, c, axis, from, n, at);
    base_hash.lock().unwrap_or_else(|e| e.into_inner()).clear();
    {
        let mut base_guard = baseline.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(base_arc) = base_guard.as_mut() {
            Arc::make_mut(base_arc).permute_axis(sheet, axis, from, n, at);
        }
    }
    let active_formulas: Vec<(usize, u32, u32)> = {
        let mut fk = formula_keys.lock().unwrap_or_else(|e| e.into_inner());
        sheetcore::sync::permute_coord_set(&mut fk, sheet, axis, from, n, at);
        fk.iter().copied().collect()
    };
    let shared_ops = {
        let s = lock_unpoison(state);
        let mut d = lock_unpoison(delta_ops);
        let eq = Arc::ptr_eq(&s, &d);
        if eq {
            *d = Default::default();
        }
        eq
    };
    let op_grids: &[&SharedGrid<Op>] = if shared_ops { &[state] } else { &[state, delta_ops] };
    for &cells in op_grids {
        permute_grid(cells, sheet, axis, from, n, at, |value, row, col| {
            let cell = Arc::make_mut(value);
            cell.row = row;
            cell.col = col;
        });
        if !active_formulas.is_empty() {
            let mut grid = cells.lock().unwrap_or_else(|e| e.into_inner());
            let mut updates = Vec::new();
            for &key in &active_formulas {
                if let Some(cell) = grid.get(&key) {
                    if let Some(formula) = cell.permuted_formula(names, sheet, axis, from, n, at) {
                        let mut changed = (**cell).clone();
                        changed.formula = Some(Arc::from(formula));
                        updates.push((key, Arc::new(changed)));
                    }
                }
            }
            if !updates.is_empty() {
                let target = Arc::make_mut(&mut grid);
                for (key, changed) in updates {
                    target.insert_cow(key, changed);
                }
            }
        }
    }
    if shared_ops {
        let s = lock_unpoison(state);
        *lock_unpoison(delta_ops) = Arc::clone(&s);
    }
    let shared_styles = {
        let s = lock_unpoison(styles);
        let mut d = lock_unpoison(delta_styles);
        let eq = Arc::ptr_eq(&s, &d);
        if eq {
            *d = Default::default();
        }
        eq
    };
    if shared_styles {
        permute_grid(styles, sheet, axis, from, n, at, |_, _, _| {});
        let s = lock_unpoison(styles);
        *lock_unpoison(delta_styles) = Arc::clone(&s);
    } else {
        for st in [styles, delta_styles] {
            permute_grid(st, sheet, axis, from, n, at, |_, _, _| {});
        }
    }
    locks
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .permute_axis(sheet, axis, from, n, at);
    {
        let mut cm = cursors.lock().unwrap_or_else(|e| e.into_inner());
        for cur in cm.values_mut() {
            if cur.sheet == sheet {
                if let Some((nr, nc)) = map(cur.row, cur.col) {
                    cur.row = nr;
                    cur.col = nc;
                }
                if let (Some(er), Some(ec)) = (cur.end_row, cur.end_col) {
                    if let Some((ner, nec)) = map(er, ec) {
                        cur.end_row = Some(ner);
                        cur.end_col = Some(nec);
                    }
                }
            }
        }
    }
    permute_host_threads(threads, sheet, axis, from, n, at);
    {
        let mut m = merges.lock().unwrap_or_else(|e| e.into_inner());
        if !m.is_empty() {
            let mut next = DeltaMergeLog::with_capacity(m.len());
            for (msh, r1, c1, r2, c2, on) in m.drain(..) {
                if msh == sheet {
                    if let Some((nr1, nc1, nr2, nc2)) = sheetcore::sync::permute_axis_merge_rect(
                        (r1, c1, r2, c2),
                        axis,
                        from,
                        n,
                        at,
                    ) {
                        next.push_back((msh, nr1, nc1, nr2, nc2, on));
                    }
                } else {
                    next.push_back((msh, r1, c1, r2, c2, on));
                }
            }
            *m = next;
        }
    }
}

fn remap_grid_sheets_insert<T: Clone>(
    grid: &SharedGrid<T>,
    at: usize,
    count: usize,
    mut relocate: impl FnMut(&mut Arc<T>, usize),
) {
    if count == 0 {
        return;
    }
    let mut guard = grid.lock().unwrap_or_else(|e| e.into_inner());
    let source = guard.clone();
    let mut moved = Vec::new();
    let target = Arc::make_mut(&mut guard);
    for (&key, val) in source.range((at, 0, 0)..) {
        target.remove_cow(&key);
        let ns = key.0 + count;
        let mut next = val.clone();
        relocate(&mut next, ns);
        moved.push(((ns, key.1, key.2), next));
    }
    for (k, val) in moved {
        target.insert_cow(k, val);
    }
}

fn remap_grid_sheets_remove<T: Clone>(
    grid: &SharedGrid<T>,
    at: usize,
    count: usize,
    mut relocate: impl FnMut(&mut Arc<T>, usize),
) {
    if count == 0 {
        return;
    }
    let end = at.saturating_add(count);
    let mut guard = grid.lock().unwrap_or_else(|e| e.into_inner());
    let source = guard.clone();
    let mut moved = Vec::new();
    let target = Arc::make_mut(&mut guard);
    for (&key, val) in source.range((at, 0, 0)..) {
        target.remove_cow(&key);
        if key.0 >= end {
            let ns = key.0 - count;
            let mut next = val.clone();
            relocate(&mut next, ns);
            moved.push(((ns, key.1, key.2), next));
        }
    }
    for (k, val) in moved {
        target.insert_cow(k, val);
    }
}

fn remap_grid_sheets_reorder<T: Clone>(
    grid: &SharedGrid<T>,
    from: usize,
    to: usize,
    mut relocate: impl FnMut(&mut Arc<T>, usize),
) {
    if from == to {
        return;
    }
    let lo = from.min(to);
    let hi = from.max(to);
    let mut guard = grid.lock().unwrap_or_else(|e| e.into_inner());
    let source = guard.clone();
    let mut moved = Vec::new();
    let target = Arc::make_mut(&mut guard);
    for (&key, val) in source.range((lo, 0, 0)..=(hi, u32::MAX, u32::MAX)) {
        target.remove_cow(&key);
        let ns = sheetcore::sync::remap_sheet_index_reorder(key.0, from, to);
        let mut next = val.clone();
        relocate(&mut next, ns);
        moved.push(((ns, key.1, key.2), next));
    }
    for (k, val) in moved {
        target.insert_cow(k, val);
    }
}

fn remap_grid_sheets_duplicate<T: Clone>(
    grid: &SharedGrid<T>,
    from: usize,
    to: usize,
    mut relocate: impl FnMut(&mut Arc<T>, usize),
) {
    let mut guard = grid.lock().unwrap_or_else(|e| e.into_inner());
    let source = guard.clone();
    let mut cloned = Vec::new();
    for (&(_, r, c), val) in source.range((from, 0, 0)..=(from, u32::MAX, u32::MAX)) {
        let mut dup = val.clone();
        relocate(&mut dup, to);
        cloned.push(((to, r, c), dup));
    }
    let mut moved = Vec::new();
    let target = Arc::make_mut(&mut guard);
    for (&key, val) in source.range((to, 0, 0)..) {
        target.remove_cow(&key);
        let ns = key.0 + 1;
        let mut next = val.clone();
        relocate(&mut next, ns);
        moved.push(((ns, key.1, key.2), next));
    }
    for (k, val) in moved {
        target.insert_cow(k, val);
    }
    for (k, val) in cloned {
        target.insert_cow(k, val);
    }
}

#[allow(clippy::too_many_arguments)]
fn remap_host_sheets_insert(
    baseline: &SharedBaseline,
    formula_keys: &Mutex<BTreeSet<(usize, u32, u32)>>,
    state: &SharedGrid<Op>,
    delta_ops: &SharedGrid<Op>,
    base_hash: &Arc<Mutex<String>>,
    styles: &SharedStyles,
    delta_styles: &SharedStyles,
    locks: &Arc<Mutex<sheetcore::sync::LockTable>>,
    cursors: &Arc<Mutex<HashMap<u32, Cursor>>>,
    threads: &HostThreads,
    merges: &Arc<Mutex<DeltaMergeLog>>,
    meta_log: &Arc<Mutex<HostMetaLog>>,
    structs: &Arc<Mutex<HostStructHistory>>,
    sheet_names: &Arc<Mutex<Vec<String>>>,
    at: usize,
    name: &str,
) {
    base_hash.lock().unwrap_or_else(|e| e.into_inner()).clear();
    {
        let mut names = sheet_names.lock().unwrap_or_else(|e| e.into_inner());
        let pos = at.min(names.len());
        names.insert(pos, name.to_string());
    }
    {
        let mut base_guard = baseline.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(base_arc) = base_guard.as_mut() {
            Arc::make_mut(base_arc).insert_sheets(at, 1);
        }
    }
    {
        let mut fk = formula_keys.lock().unwrap_or_else(|e| e.into_inner());
        let old = std::mem::take(&mut *fk);
        *fk = old
            .into_iter()
            .map(|(s, r, c)| (if s >= at { s + 1 } else { s }, r, c))
            .collect();
    }
    for cells in [state, delta_ops] {
        remap_grid_sheets_insert(cells, at, 1, |value, ns| {
            Arc::make_mut(value).sheet = ns;
        });
    }
    for st in [styles, delta_styles] {
        remap_grid_sheets_insert(st, at, 1, |_, _| {});
    }
    locks
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .shift_sheets_insert(at, 1);
    {
        let mut cm = cursors.lock().unwrap_or_else(|e| e.into_inner());
        for cur in cm.values_mut() {
            if cur.sheet >= at {
                cur.sheet += 1;
            }
        }
    }
    {
        let mut tm = threads.lock().unwrap_or_else(|e| e.into_inner());
        if !tm.is_empty() {
            let old = std::mem::take(&mut *tm);
            *tm = old
                .into_iter()
                .map(|((s, r, c), v)| ((if s >= at { s + 1 } else { s }, r, c), v))
                .collect();
        }
    }
    {
        let mut m = merges.lock().unwrap_or_else(|e| e.into_inner());
        for (msh, ..) in m.iter_mut() {
            if *msh >= at {
                *msh += 1;
            }
        }
    }
    {
        let mut log = meta_log.lock().unwrap_or_else(|e| e.into_inner());
        for (msh, _) in log.iter_mut() {
            if *msh >= at {
                *msh += 1;
            }
        }
    }
    {
        let mut hist = structs.lock().unwrap_or_else(|e| e.into_inner());
        for (s, _) in hist.iter_mut() {
            if *s != usize::MAX && *s >= at {
                *s += 1;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn remap_host_sheets_remove(
    baseline: &SharedBaseline,
    formula_keys: &Mutex<BTreeSet<(usize, u32, u32)>>,
    state: &SharedGrid<Op>,
    delta_ops: &SharedGrid<Op>,
    base_hash: &Arc<Mutex<String>>,
    styles: &SharedStyles,
    delta_styles: &SharedStyles,
    locks: &Arc<Mutex<sheetcore::sync::LockTable>>,
    cursors: &Arc<Mutex<HashMap<u32, Cursor>>>,
    threads: &HostThreads,
    merges: &Arc<Mutex<DeltaMergeLog>>,
    meta_log: &Arc<Mutex<HostMetaLog>>,
    structs: &Arc<Mutex<HostStructHistory>>,
    sheet_names: &Arc<Mutex<Vec<String>>>,
    at: usize,
) {
    base_hash.lock().unwrap_or_else(|e| e.into_inner()).clear();
    let new_count = {
        let mut names = sheet_names.lock().unwrap_or_else(|e| e.into_inner());
        if at < names.len() {
            names.remove(at);
        }
        names.len()
    };
    {
        let mut base_guard = baseline.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(base_arc) = base_guard.as_mut() {
            Arc::make_mut(base_arc).remove_sheets(at, 1);
        }
    }
    {
        let mut fk = formula_keys.lock().unwrap_or_else(|e| e.into_inner());
        let old = std::mem::take(&mut *fk);
        *fk = old
            .into_iter()
            .filter_map(|(s, r, c)| {
                if s < at {
                    Some((s, r, c))
                } else if s > at {
                    Some((s - 1, r, c))
                } else {
                    None
                }
            })
            .collect();
    }
    for cells in [state, delta_ops] {
        remap_grid_sheets_remove(cells, at, 1, |value, ns| {
            Arc::make_mut(value).sheet = ns;
        });
    }
    for st in [styles, delta_styles] {
        remap_grid_sheets_remove(st, at, 1, |_, _| {});
    }
    locks
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .shift_sheets_delete(at, 1);
    {
        let mut cm = cursors.lock().unwrap_or_else(|e| e.into_inner());
        let clamp_max = new_count.saturating_sub(1);
        for cur in cm.values_mut() {
            if cur.sheet > at {
                cur.sheet -= 1;
            } else if cur.sheet == at {
                cur.sheet = at.min(clamp_max);
            }
        }
    }
    {
        let mut tm = threads.lock().unwrap_or_else(|e| e.into_inner());
        if !tm.is_empty() {
            let old = std::mem::take(&mut *tm);
            *tm = old
                .into_iter()
                .filter_map(|((s, r, c), v)| {
                    if s < at {
                        Some(((s, r, c), v))
                    } else if s > at {
                        Some(((s - 1, r, c), v))
                    } else {
                        None
                    }
                })
                .collect();
        }
    }
    {
        let mut m = merges.lock().unwrap_or_else(|e| e.into_inner());
        m.retain_mut(|(msh, ..)| {
            if *msh == at {
                false
            } else {
                if *msh > at {
                    *msh -= 1;
                }
                true
            }
        });
    }
    {
        let mut log = meta_log.lock().unwrap_or_else(|e| e.into_inner());
        log.retain_mut(|(msh, _)| {
            if *msh == at {
                false
            } else {
                if *msh > at {
                    *msh -= 1;
                }
                true
            }
        });
    }
    {
        // Keep `structs.len()` monotonically non-decreasing so `structure_revision` never goes backward.
        let mut hist = structs.lock().unwrap_or_else(|e| e.into_inner());
        for (s, _) in hist.iter_mut() {
            if *s == at {
                *s = usize::MAX;
            } else if *s != usize::MAX && *s > at {
                *s -= 1;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn remap_host_sheets_rename(
    baseline: &SharedBaseline,
    formula_keys: &Mutex<BTreeSet<(usize, u32, u32)>>,
    state: &SharedGrid<Op>,
    delta_ops: &SharedGrid<Op>,
    base_hash: &Arc<Mutex<String>>,
    sheet_names: &Arc<Mutex<Vec<String>>>,
    idx: usize,
    old_name: &str,
    new_name: &str,
) {
    base_hash.lock().unwrap_or_else(|e| e.into_inner()).clear();
    {
        let mut names = sheet_names.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = names.get_mut(idx) {
            *slot = new_name.to_string();
        }
    }
    {
        let mut base_guard = baseline.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(base_arc) = base_guard.as_mut() {
            Arc::make_mut(base_arc).rename_sheet(idx, old_name, new_name);
        }
    }
    let keys: Vec<_> = formula_keys
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .copied()
        .collect();
    if keys.is_empty() {
        return;
    }
    for grid in [state, delta_ops] {
        let mut guard = grid.lock().unwrap_or_else(|e| e.into_inner());
        let mut updates = Vec::new();
        for key in &keys {
            if let Some(op) = guard.get(key)
                && let Some(formula) = op.sheet_renamed_formula(old_name, new_name)
            {
                let mut next = op.clone();
                Arc::make_mut(&mut next).formula = Some(Arc::from(formula));
                updates.push((*key, next));
            }
        }
        if !updates.is_empty() {
            let target = Arc::make_mut(&mut guard);
            for (k, v) in updates {
                target.insert_cow(k, v);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn remap_host_sheets_delete_with_formulas(
    baseline: &SharedBaseline,
    formula_keys: &Mutex<BTreeSet<(usize, u32, u32)>>,
    state: &SharedGrid<Op>,
    delta_ops: &SharedGrid<Op>,
    base_hash: &Arc<Mutex<String>>,
    styles: &SharedStyles,
    delta_styles: &SharedStyles,
    locks: &Arc<Mutex<sheetcore::sync::LockTable>>,
    cursors: &Arc<Mutex<HashMap<u32, Cursor>>>,
    threads: &HostThreads,
    merges: &Arc<Mutex<DeltaMergeLog>>,
    meta_log: &Arc<Mutex<HostMetaLog>>,
    structs: &Arc<Mutex<HostStructHistory>>,
    sheet_names: &Arc<Mutex<Vec<String>>>,
    at: usize,
) {
    let pre_order = sheet_names.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let old_name = pre_order.get(at).cloned().unwrap_or_default();
    base_hash.lock().unwrap_or_else(|e| e.into_inner()).clear();
    let new_count = {
        let mut names = sheet_names.lock().unwrap_or_else(|e| e.into_inner());
        if at < names.len() {
            names.remove(at);
        }
        names.len()
    };
    {
        let mut base_guard = baseline.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(base_arc) = base_guard.as_mut() {
            Arc::make_mut(base_arc).delete_sheet_with_formulas(at, &old_name, &pre_order);
        }
    }
    let keys_after: Vec<_> = {
        let mut fk = formula_keys.lock().unwrap_or_else(|e| e.into_inner());
        let old = std::mem::take(&mut *fk);
        *fk = old
            .into_iter()
            .filter_map(|(s, r, c)| {
                if s < at {
                    Some((s, r, c))
                } else if s > at {
                    Some((s - 1, r, c))
                } else {
                    None
                }
            })
            .collect();
        fk.iter().copied().collect()
    };
    for cells in [state, delta_ops] {
        remap_grid_sheets_remove(cells, at, 1, |value, ns| {
            Arc::make_mut(value).sheet = ns;
        });
        if !old_name.is_empty() && !keys_after.is_empty() {
            let mut guard = cells.lock().unwrap_or_else(|e| e.into_inner());
            let mut updates = Vec::new();
            for key in &keys_after {
                if let Some(op) = guard.get(key)
                    && let Some(formula) = op.sheet_deleted_formula(&old_name, &pre_order)
                {
                    let mut next = op.clone();
                    Arc::make_mut(&mut next).formula = Some(Arc::from(formula));
                    updates.push((*key, next));
                }
            }
            if !updates.is_empty() {
                let target = Arc::make_mut(&mut guard);
                for (k, v) in updates {
                    target.insert_cow(k, v);
                }
            }
        }
    }
    for st in [styles, delta_styles] {
        remap_grid_sheets_remove(st, at, 1, |_, _| {});
    }
    locks
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .shift_sheets_delete(at, 1);
    {
        let mut cm = cursors.lock().unwrap_or_else(|e| e.into_inner());
        let clamp_max = new_count.saturating_sub(1);
        for cur in cm.values_mut() {
            if cur.sheet > at {
                cur.sheet -= 1;
            } else if cur.sheet == at {
                cur.sheet = at.min(clamp_max);
            }
        }
    }
    {
        let mut tm = threads.lock().unwrap_or_else(|e| e.into_inner());
        if !tm.is_empty() {
            let old = std::mem::take(&mut *tm);
            *tm = old
                .into_iter()
                .filter_map(|((s, r, c), v)| {
                    if s < at {
                        Some(((s, r, c), v))
                    } else if s > at {
                        Some(((s - 1, r, c), v))
                    } else {
                        None
                    }
                })
                .collect();
        }
    }
    {
        let mut m = merges.lock().unwrap_or_else(|e| e.into_inner());
        m.retain_mut(|(msh, ..)| {
            if *msh == at {
                false
            } else {
                if *msh > at {
                    *msh -= 1;
                }
                true
            }
        });
    }
    {
        let mut log = meta_log.lock().unwrap_or_else(|e| e.into_inner());
        log.retain_mut(|(msh, _)| {
            if *msh == at {
                false
            } else {
                if *msh > at {
                    *msh -= 1;
                }
                true
            }
        });
    }
    {
        let mut hist = structs.lock().unwrap_or_else(|e| e.into_inner());
        for (s, _) in hist.iter_mut() {
            if *s == at {
                *s = usize::MAX;
            } else if *s != usize::MAX && *s > at {
                *s -= 1;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn remap_host_sheets_reorder(
    baseline: &SharedBaseline,
    formula_keys: &Mutex<BTreeSet<(usize, u32, u32)>>,
    state: &SharedGrid<Op>,
    delta_ops: &SharedGrid<Op>,
    base_hash: &Arc<Mutex<String>>,
    styles: &SharedStyles,
    delta_styles: &SharedStyles,
    locks: &Arc<Mutex<sheetcore::sync::LockTable>>,
    cursors: &Arc<Mutex<HashMap<u32, Cursor>>>,
    threads: &HostThreads,
    merges: &Arc<Mutex<DeltaMergeLog>>,
    meta_log: &Arc<Mutex<HostMetaLog>>,
    structs: &Arc<Mutex<HostStructHistory>>,
    sheet_names: &Arc<Mutex<Vec<String>>>,
    from: usize,
    to: usize,
) {
    if from == to {
        return;
    }
    let map = |s: usize| sheetcore::sync::remap_sheet_index_reorder(s, from, to);
    base_hash.lock().unwrap_or_else(|e| e.into_inner()).clear();
    {
        let mut names = sheet_names.lock().unwrap_or_else(|e| e.into_inner());
        if from < names.len() && to < names.len() {
            let item = names.remove(from);
            names.insert(to, item);
        }
    }
    {
        let mut base_guard = baseline.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(base_arc) = base_guard.as_mut() {
            Arc::make_mut(base_arc).reorder_sheet(from, to);
        }
    }
    {
        let mut fk = formula_keys.lock().unwrap_or_else(|e| e.into_inner());
        let old = std::mem::take(&mut *fk);
        *fk = old.into_iter().map(|(s, r, c)| (map(s), r, c)).collect();
    }
    for cells in [state, delta_ops] {
        remap_grid_sheets_reorder(cells, from, to, |value, ns| {
            Arc::make_mut(value).sheet = ns;
        });
    }
    for st in [styles, delta_styles] {
        remap_grid_sheets_reorder(st, from, to, |_, _| {});
    }
    locks
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .reorder_sheet(from, to);
    {
        let mut cm = cursors.lock().unwrap_or_else(|e| e.into_inner());
        for cur in cm.values_mut() {
            cur.sheet = map(cur.sheet);
        }
    }
    {
        let mut tm = threads.lock().unwrap_or_else(|e| e.into_inner());
        if !tm.is_empty() {
            let old = std::mem::take(&mut *tm);
            *tm = old
                .into_iter()
                .map(|((s, r, c), v)| ((map(s), r, c), v))
                .collect();
        }
    }
    {
        let mut m = merges.lock().unwrap_or_else(|e| e.into_inner());
        for (msh, ..) in m.iter_mut() {
            *msh = map(*msh);
        }
    }
    {
        let mut log = meta_log.lock().unwrap_or_else(|e| e.into_inner());
        for (msh, _) in log.iter_mut() {
            *msh = map(*msh);
        }
    }
    {
        let mut hist = structs.lock().unwrap_or_else(|e| e.into_inner());
        for (s, _) in hist.iter_mut() {
            if *s != usize::MAX {
                *s = map(*s);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn remap_host_sheets_duplicate(
    baseline: &SharedBaseline,
    formula_keys: &Mutex<BTreeSet<(usize, u32, u32)>>,
    state: &SharedGrid<Op>,
    delta_ops: &SharedGrid<Op>,
    base_hash: &Arc<Mutex<String>>,
    styles: &SharedStyles,
    delta_styles: &SharedStyles,
    locks: &Arc<Mutex<sheetcore::sync::LockTable>>,
    cursors: &Arc<Mutex<HashMap<u32, Cursor>>>,
    threads: &HostThreads,
    merges: &Arc<Mutex<DeltaMergeLog>>,
    meta_log: &Arc<Mutex<HostMetaLog>>,
    structs: &Arc<Mutex<HostStructHistory>>,
    sheet_names: &Arc<Mutex<Vec<String>>>,
    from: usize,
    to: usize,
    new_name: &str,
) {
    base_hash.lock().unwrap_or_else(|e| e.into_inner()).clear();
    {
        let mut names = sheet_names.lock().unwrap_or_else(|e| e.into_inner());
        let pos = to.min(names.len());
        names.insert(pos, new_name.to_string());
    }
    {
        let mut base_guard = baseline.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(base_arc) = base_guard.as_mut() {
            Arc::make_mut(base_arc).duplicate_sheet(from, to, new_name);
        }
    }
    {
        let mut fk = formula_keys.lock().unwrap_or_else(|e| e.into_inner());
        let cloned: Vec<_> = fk
            .range((from, 0, 0)..=(from, u32::MAX, u32::MAX))
            .map(|&(_, r, c)| (to, r, c))
            .collect();
        let old = std::mem::take(&mut *fk);
        *fk = old
            .into_iter()
            .map(|(s, r, c)| (if s >= to { s + 1 } else { s }, r, c))
            .chain(cloned)
            .collect();
    }
    for cells in [state, delta_ops] {
        remap_grid_sheets_duplicate(cells, from, to, |value, ns| {
            Arc::make_mut(value).sheet = ns;
        });
    }
    for st in [styles, delta_styles] {
        remap_grid_sheets_duplicate(st, from, to, |_, _| {});
    }
    locks
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .shift_sheets_insert(to, 1);
    {
        let mut cm = cursors.lock().unwrap_or_else(|e| e.into_inner());
        for cur in cm.values_mut() {
            if cur.sheet >= to {
                cur.sheet += 1;
            }
        }
    }
    {
        let mut tm = threads.lock().unwrap_or_else(|e| e.into_inner());
        if !tm.is_empty() {
            let cloned: Vec<_> = tm
                .iter()
                .filter(|&(&(s, _, _), _)| s == from)
                .map(|(&(_, r, c), v)| ((to, r, c), v.clone()))
                .collect();
            let old = std::mem::take(&mut *tm);
            *tm = old
                .into_iter()
                .map(|((s, r, c), v)| ((if s >= to { s + 1 } else { s }, r, c), v))
                .chain(cloned)
                .collect();
        }
    }
    {
        let mut m = merges.lock().unwrap_or_else(|e| e.into_inner());
        let cloned: Vec<_> = m
            .iter()
            .filter(|&&(msh, ..)| msh == from)
            .map(|&(_, r1, c1, r2, c2, on)| (to, r1, c1, r2, c2, on))
            .collect();
        for (msh, ..) in m.iter_mut() {
            if *msh >= to {
                *msh += 1;
            }
        }
        m.extend(cloned);
        compact_and_cap_delta_merges(&mut m);
    }
    {
        let mut log = meta_log.lock().unwrap_or_else(|e| e.into_inner());
        let cloned: Vec<_> = log
            .iter()
            .filter(|(msh, kind)| {
                *msh == from && !matches!(kind, sheetcore::sync::SheetMetaKind::SheetTab(_))
            })
            .map(|(_, kind)| (to, kind.clone()))
            .collect();
        for (msh, _) in log.iter_mut() {
            if *msh >= to {
                *msh += 1;
            }
        }
        log.extend(cloned);
        while log.len() > MAX_WATERMARK_META_LOG {
            log.pop_front();
        }
    }
    {
        let mut hist = structs.lock().unwrap_or_else(|e| e.into_inner());
        for (s, _) in hist.iter_mut() {
            if *s != usize::MAX && *s >= to {
                *s += 1;
            }
        }
    }
}

// Allow for the authentication tag, sequence number and Base64 expansion.
pub(super) const MAX_PLAIN_LINE: usize = MAX_LINE / 4 * 3 - 64;
const SNAPSHOT_STYLE_CHUNK: usize = 1_024;
const SNAPSHOT_PALETTE_STYLE_CHUNK: usize = SNAPSHOT_STYLE_CHUNK * 2;
const SNAPSHOT_COMPACT_OP_CHUNK: usize = 8_192;

fn emit_style_snapshot_chunk(
    chunk: &[(usize, u32, u32, sheetcore::style::CellStyle)],
    palette_capable: bool,
    compact_v3: bool,
    tx: &std::sync::mpsc::SyncSender<IntroFrame>,
) -> bool {
    if chunk.is_empty() {
        return true;
    }
    if palette_capable {
        let (palette, items) = sheetcore::sync::encode_style_snapshot_palette(chunk);
        let msg = Msg::StylePaletteSnapshot { palette, items };
        if compact_v3 {
            return tx
                .send(IntroFrame::Compact(sheetcore::sync::encode_msg_compact(&msg)))
                .is_ok();
        }
        if let Ok(line) = serde_json::to_string(&msg) {
            if line.len() <= MAX_PLAIN_LINE {
                return tx.send(IntroFrame::Line(line)).is_ok();
            }
        }
    }
    style_frames(
        chunk,
        MAX_PLAIN_LINE,
        |batch| serde_json::to_string(&Msg::StyleSnapshot { items: batch.to_vec() }),
        |line| tx.send(IntroFrame::Line(line)).is_ok(),
    )
}

fn emit_style_palette_snapshot_chunk(
    palette: &mut Vec<sheetcore::style::CellStyle>,
    items: &mut Vec<(usize, u32, u32, u16)>,
    compact_v3: bool,
    tx: &std::sync::mpsc::SyncSender<IntroFrame>,
) -> bool {
    if items.is_empty() {
        palette.clear();
        return true;
    }
    let pal = std::mem::take(palette);
    let it = std::mem::take(items);
    if compact_v3 {
        let msg = Msg::StylePaletteSnapshot {
            palette: pal,
            items: it,
        };
        return tx
            .send(IntroFrame::Compact(sheetcore::sync::encode_msg_compact(&msg)))
            .is_ok();
    }
    if let Ok(line) = serde_json::to_string(&Msg::StylePaletteSnapshot {
        palette: pal.clone(),
        items: it.clone(),
    }) {
        if line.len() <= MAX_PLAIN_LINE {
            return tx.send(IntroFrame::Line(line)).is_ok();
        }
    }
    // 极端超长样式帧回退至逐条拆帧
    let expanded: Vec<(usize, u32, u32, sheetcore::style::CellStyle)> = it
        .into_iter()
        .filter_map(|(s, r, c, idx)| pal.get(idx as usize).map(|st| (s, r, c, st.clone())))
        .collect();
    style_frames(
        &expanded,
        MAX_PLAIN_LINE,
        |batch| serde_json::to_string(&Msg::StyleSnapshot { items: batch.to_vec() }),
        |line| tx.send(IntroFrame::Line(line)).is_ok(),
    )
}

/// 面向稀疏覆盖样式 `Arc<CellStyle>` 的流式调色板分片发送器：
/// 先按 `Arc` 指针身份 `O(1)` 命中，未命中再按内容哈希去重，避免逐格克隆 `CellStyle` 与重复哈希。
struct OverlayStylePaletteEmitter {
    palette: Vec<sheetcore::style::CellStyle>,
    ptr_to_pal: HashMap<usize, u16>,
    hash_buckets: HashMap<u64, Vec<u16>>,
    items: Vec<(usize, u32, u32, u16)>,
    chunk_limit: usize,
    compact_v3: bool,
}

impl OverlayStylePaletteEmitter {
    fn new(compact_v3: bool) -> Self {
        let chunk_limit = SNAPSHOT_PALETTE_STYLE_CHUNK;
        Self {
            palette: Vec::new(),
            ptr_to_pal: HashMap::new(),
            hash_buckets: HashMap::new(),
            items: Vec::with_capacity(chunk_limit.min(4096)),
            chunk_limit,
            compact_v3,
        }
    }

    fn push(
        &mut self,
        si: usize,
        row: u32,
        col: u32,
        style: &Arc<sheetcore::style::CellStyle>,
        tx: &std::sync::mpsc::SyncSender<IntroFrame>,
    ) -> bool {
        let ptr = Arc::as_ptr(style) as usize;
        let idx = if let Some(&id) = self.ptr_to_pal.get(&ptr) {
            id
        } else {
            let h = sheetcore::sync::cell_style_hash(style);
            let mut found = None;
            if let Some(cands) = self.hash_buckets.get(&h) {
                for &id in cands {
                    if &self.palette[id as usize] == style.as_ref() {
                        found = Some(id);
                        break;
                    }
                }
            }
            let id = match found {
                Some(id) => id,
                None => {
                    let id = u16::try_from(self.palette.len()).unwrap_or(u16::MAX);
                    if (id as usize) == self.palette.len() {
                        self.palette.push(style.as_ref().clone());
                        self.hash_buckets.entry(h).or_default().push(id);
                    }
                    id
                }
            };
            self.ptr_to_pal.insert(ptr, id);
            id
        };
        self.items.push((si, row, col, idx));
        if self.items.len() >= self.chunk_limit {
            return self.flush(tx);
        }
        true
    }

    fn flush(&mut self, tx: &std::sync::mpsc::SyncSender<IntroFrame>) -> bool {
        self.ptr_to_pal.clear();
        self.hash_buckets.clear();
        emit_style_palette_snapshot_chunk(&mut self.palette, &mut self.items, self.compact_v3, tx)
    }
}

/// 流式下发样式快照（合并只读 `BaselineBook` 与稀疏覆盖 `Grid<CellStyle>`，零百万级中间 Vec）：
/// 现代客户端按 `StyleId` / `Arc` 指针直接构造调色板分片，消除逐格克隆 `CellStyle` 与重复哈希。
#[cfg(test)]
fn stream_snapshot_styles(
    baseline: Option<&BaselineBook>,
    overlay: &Grid<sheetcore::style::CellStyle>,
    palette_capable: bool,
    compact_v3: bool,
    tx: &std::sync::mpsc::SyncSender<IntroFrame>,
) -> bool {
    let overlay_nonempty = overlay.range(..).next().is_some();
    if palette_capable {
        let chunk_limit = SNAPSHOT_PALETTE_STYLE_CHUNK;
        if let Some(base) = baseline {
            let mut palette: Vec<sheetcore::style::CellStyle> = Vec::new();
            let mut id_to_pal: HashMap<u16, u16> = HashMap::new();
            let mut items: Vec<(usize, u32, u32, u16)> =
                Vec::with_capacity(chunk_limit.min(4096));
            for si in 0..base.sheet_count() {
                let sheet_has_overlay = overlay_nonempty
                    && overlay
                        .range((si, 0, 0)..=(si, u32::MAX, u32::MAX))
                        .next()
                        .is_some();
                // Preserve explicit `sid == 0` entries as well: `sh.styles` only stores `0` when
                // masking a row/column default style (e.g. an unbolded cell inside a bold column).
                let ok = base.for_each_sheet_style_try(si, |row, col, id| {
                    if sheet_has_overlay && overlay.get(&(si, row, col)).is_some() {
                        return true;
                    }
                    let pal_idx = *id_to_pal.entry(id).or_insert_with(|| {
                        let idx = palette.len() as u16;
                        palette.push(base.styles.get(id).clone());
                        idx
                    });
                    items.push((si, row, col, pal_idx));
                    if items.len() >= chunk_limit {
                        id_to_pal.clear();
                        if !emit_style_palette_snapshot_chunk(&mut palette, &mut items, compact_v3, tx) {
                            return false;
                        }
                    }
                    true
                });
                if !ok {
                    return false;
                }
            }
            if !emit_style_palette_snapshot_chunk(&mut palette, &mut items, compact_v3, tx) {
                return false;
            }
        }
        if overlay_nonempty {
            let mut emitter = OverlayStylePaletteEmitter::new(compact_v3);
            for (&(si, r, c), style) in overlay.range(..) {
                if !emitter.push(si, r, c, style, tx) {
                    return false;
                }
            }
            return emitter.flush(tx);
        }
        return true;
    }

    let mut buf: Vec<(usize, u32, u32, sheetcore::style::CellStyle)> =
        Vec::with_capacity(SNAPSHOT_STYLE_CHUNK);
    if let Some(base) = baseline {
        for si in 0..base.sheet_count() {
            let sheet_has_overlay = overlay_nonempty
                && overlay
                    .range((si, 0, 0)..=(si, u32::MAX, u32::MAX))
                    .next()
                    .is_some();
            let ok = base.for_each_sheet_style_try(si, |row, col, id| {
                if sheet_has_overlay && overlay.get(&(si, row, col)).is_some() {
                    return true;
                }
                buf.push((si, row, col, base.styles.get(id).clone()));
                if buf.len() >= SNAPSHOT_STYLE_CHUNK {
                    if !emit_style_snapshot_chunk(&buf, false, false, tx) {
                        return false;
                    }
                    buf.clear();
                }
                true
            });
            if !ok {
                return false;
            }
        }
    }
    if overlay_nonempty {
        for (&(si, r, c), style) in overlay.range(..) {
            buf.push((si, r, c, style.as_ref().clone()));
            if buf.len() >= SNAPSHOT_STYLE_CHUNK {
                if !emit_style_snapshot_chunk(&buf, false, false, tx) {
                    return false;
                }
                buf.clear();
            }
        }
    }
    emit_style_snapshot_chunk(&buf, false, false, tx)
}

fn send_snapshot_chunk_refs(
    refs: &[&Op],
    compact_v3: bool,
    allow_utf16_tag: bool,
    tx: &std::sync::mpsc::SyncSender<IntroFrame>,
) -> bool {
    if refs.is_empty() {
        return true;
    }
    if compact_v3 {
        for raw in sheetcore::sync::encode_snapshot_chunk_ref_compact_frames(
            refs,
            false,
            allow_utf16_tag,
        ) {
            if tx.send(IntroFrame::Compact(raw)).is_err() {
                return false;
            }
        }
        true
    } else {
        let frame = sheetcore::sync::SnapshotChunkRef {
            t: "SnapshotChunk",
            ops: refs,
            last: false,
        };
        serde_json::to_string(&frame).is_ok_and(|line| tx.send(IntroFrame::Line(line)).is_ok())
    }
}

/// 流式下发单元格快照（直接借用 `&Op` 序列化，空覆盖表完全跳过 B-Tree 探查，紧凑模式下零 JSON 分配）
#[cfg(test)]
fn stream_snapshot_ops(
    baseline: Option<&BaselineBook>,
    overlay: &Grid<Op>,
    compact_v3: bool,
    tx: &std::sync::mpsc::SyncSender<IntroFrame>,
) -> bool {
    let chunk_cap = if compact_v3 {
        SNAPSHOT_COMPACT_OP_CHUNK
    } else {
        sheetcore::sync::SNAPSHOT_CHUNK_OPS
    };
    let byte_cap = if compact_v3 { 1024 * 1024 } else { 512 * 1024 };
    let overlay_nonempty = overlay.range(..).next().is_some();

    let flush_owned = |chunk: &[Op]| -> bool {
        if chunk.is_empty() {
            return true;
        }
        let refs: Vec<&Op> = chunk.iter().collect();
        send_snapshot_chunk_refs(&refs, compact_v3, false, tx)
    };

    if let Some(base) = baseline {
        let mut chunk: Vec<Op> = Vec::with_capacity(chunk_cap.min(4096));
        let mut bytes = 0usize;
        for si in 0..base.sheet_count() {
            let sheet_has_overlay = overlay_nonempty
                && overlay
                    .range((si, 0, 0)..=(si, u32::MAX, u32::MAX))
                    .next()
                    .is_some();
            let ok = base.for_each_sheet_cell_try(si, |row, col, cell| {
                if sheet_has_overlay && overlay.get(&(si, row, col)).is_some() {
                    return true;
                }
                let op = Op {
                    sheet: si,
                    row,
                    col,
                    value: (&cell.value).into(),
                    formula: cell.formula.clone(),
                    ts: 1,
                    site: base.site,
                };
                let text_len = op.value.text_payload_len();
                let size = text_len + op.formula.as_deref().map_or(0, str::len) + 64;
                if !chunk.is_empty() && (chunk.len() >= chunk_cap || bytes + size > byte_cap) {
                    if !flush_owned(&chunk) {
                        return false;
                    }
                    chunk.clear();
                    bytes = 0;
                }
                bytes += size;
                chunk.push(op);
                true
            });
            if !ok {
                return false;
            }
        }
        if !flush_owned(&chunk) {
            return false;
        }
    }

    if overlay_nonempty {
        let mut refs: Vec<&Op> = Vec::with_capacity(chunk_cap.min(4096));
        let mut bytes = 0usize;
        for (_, op_arc) in overlay.range(..) {
            let op = op_arc.as_ref();
            let text_len = op.value.text_payload_len();
            let size = text_len + op.formula.as_deref().map_or(0, str::len) + 64;
            if !refs.is_empty() && (refs.len() >= chunk_cap || bytes + size > byte_cap) {
                if !send_snapshot_chunk_refs(&refs, compact_v3, false, tx) {
                    return false;
                }
                refs.clear();
                bytes = 0;
            }
            bytes += size;
            refs.push(op);
        }
        if !refs.is_empty() && !send_snapshot_chunk_refs(&refs, compact_v3, false, tx) {
            return false;
        }
    }
    true
}

fn style_frames<T>(items: &[T], max_bytes: usize, encode: impl Fn(&[T]) -> serde_json::Result<String>,
                   send: impl FnMut(String) -> bool) -> bool {
    indexed_frames(items, max_bytes, |_,part| encode(part), send)
}

fn indexed_frames<T>(items: &[T], max_bytes: usize, encode: impl Fn(usize,&[T]) -> serde_json::Result<String>,
                     mut send: impl FnMut(String) -> bool) -> bool {
    let mut from = 0;
    while from < items.len() {
        let mut count = (items.len() - from).min(256);
        loop {
            let Ok(line) = encode(from,&items[from..from + count]) else { return false };
            if line.len() <= max_bytes {
                if !send(line) { return false; }
                from += count;
                break;
            }
            if count == 1 { return false; }
            count /= 2;
        }
    }
    true
}

fn send_plain_palette_styles(site: u32, sheet: usize, ts: u64, palette: &[sheetcore::style::CellStyle],
    items: &[(u32, u32, u16)], limit: usize, mut send: impl FnMut(String) -> bool) -> bool {
    #[derive(serde::Serialize)]
    struct PlainFrame<'a> {
        t: &'static str, site: u32, sheet: usize, ts: u64,
        items: &'a [(u32, u32, &'a sheetcore::style::CellStyle)],
    }
    let mut from = 0;
    let mut encoded_sizes = vec![None; palette.len()];
    while from < items.len() {
        let mut refs = Vec::new();
        let mut bytes: usize = 128;
        for &(row, col, id) in &items[from..] {
            let Some(style) = palette.get(usize::from(id)) else { return false };
            let cost = *encoded_sizes[usize::from(id)].get_or_insert_with(||
                serde_json::to_vec(style).map_or(usize::MAX, |s| s.len().saturating_add(28)));
            if !refs.is_empty() && bytes.saturating_add(cost) > limit {
                break;
            }
            refs.push((row, col, style));
            bytes = bytes.saturating_add(cost);
            if refs.len() >= sheetcore::sync::STYLE_PALETTE_CHUNK_ITEMS {
                break;
            }
        }
        let frame = PlainFrame { t: "StyleOp", site, sheet, ts, items: &refs };
        let Ok(line) = serde_json::to_string(&frame) else { return false };
        if line.len() > limit || !send(line) {
            return false;
        }
        from += refs.len();
    }
    true
}

// A live edit and its rollback each use one message whenever the protocol permits
// it. This preserves the lock check and the receiver's single history entry.
fn send_room_message(msg: Msg, limit: usize, mut send: impl FnMut(String) -> bool,
                     on_split: impl FnOnce()) -> bool {
    struct Frame { data: Vec<u8>, limit: usize }
    impl Write for Frame {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if bytes.len() > self.limit - self.data.len() {
                return Err(std::io::ErrorKind::WriteZero.into());
            }
            self.data.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
    }

    let count = match &msg {
        Msg::StyleOp { items, .. } => items.len(),
        Msg::StylePaletteOp { items, .. } => items.len(),
        Msg::AxisStyleOp { patch, .. } => patch.rows.len() + patch.cols.len(),
        Msg::SortData { items, .. } => items.len(),
        Msg::SortRepairRequest { keys, .. } => keys.len(),
        Msg::SortRepairs { items, .. } => items.len(),
        Msg::WriteDeny {
            revert_styles,
            revert_axis_styles,
            revert_ops,
            revert_merge,
            ..
        } if revert_ops.is_empty() && revert_merge.is_none() => {
            if !revert_styles.is_empty() {
                revert_styles.len()
            } else if let Some(ax) = revert_axis_styles {
                ax.rows.len() + ax.cols.len()
            } else {
                0
            }
        }
        _ => return serde_json::to_string(&msg).is_ok_and(send),
    };
    if count <= sheetcore::sync::MAX_BATCH_ITEMS {
        let mut frame = Frame { data: Vec::new(), limit };
        if serde_json::to_writer(&mut frame, &msg).is_ok() {
            return send(String::from_utf8(frame.data).expect("JSON is UTF-8"));
        }
    }
    on_split();
    match msg {
        Msg::SortData { first_ts,items } => style_frames(&items,limit,|part|
            serde_json::to_string(&Msg::SortData { first_ts, items: part.to_vec() }),send),
        Msg::SortRepairRequest { sheet, first_ts, structural_revision, keys } => indexed_frames(&keys,limit,|i,keys|
            serde_json::to_string(&Msg::SortRepairRequest { sheet, first_ts: first_ts + i as u64, structural_revision, keys: keys.to_vec() }),send),
        Msg::SortRepairs { sheet, first_ts, items } => indexed_frames(&items,limit,|_,items|
            serde_json::to_string(&Msg::SortRepairs { sheet, first_ts, items: items.to_vec() }),send),
        Msg::StyleOp { site, sheet, ts, items } => style_frames(&items, limit, |batch| {
            serde_json::to_string(&Msg::StyleOp { site, sheet, ts, items: batch.to_vec() })
        }, send),
        Msg::AxisStyleOp { site, sheet, ts, patch } => {
            style_frames(&patch.rows, limit, |rows| serde_json::to_string(&Msg::AxisStyleOp {
                site, sheet, ts, patch: AxisStylePatch { rows: rows.to_vec(), cols: Vec::new() },
            }), &mut send) && style_frames(&patch.cols, limit, |cols| serde_json::to_string(&Msg::AxisStyleOp {
                site, sheet, ts, patch: AxisStylePatch { rows: Vec::new(), cols: cols.to_vec() },
            }), send)
        }
        Msg::StylePaletteOp { site, sheet, ts, palette, items } => {
            send_plain_palette_styles(site, sheet, ts, &palette, &items, limit, send)
        }
        Msg::WriteDeny {
            holder,
            holder_name,
            sheet,
            row,
            col,
            revert_styles,
            revert_axis_styles,
            ..
        } => {
            if !revert_styles.is_empty() {
                style_frames(&revert_styles, limit, |batch| serde_json::to_string(&Msg::WriteDeny {
                    holder, holder_name: holder_name.clone(), sheet, row, col,
                    revert_ops: Vec::new(), revert_styles: batch.to_vec(),
                    revert_axis_styles: None, revert_merge: None,
                }), send)
            } else if let Some(ax) = revert_axis_styles {
                let mut ok = true;
                if !ax.rows.is_empty() {
                    ok = style_frames(&ax.rows, limit, |batch| serde_json::to_string(&Msg::WriteDeny {
                        holder, holder_name: holder_name.clone(), sheet, row, col,
                        revert_ops: Vec::new(), revert_styles: Vec::new(),
                        revert_axis_styles: Some(AxisStylePatch { rows: batch.to_vec(), cols: Vec::new() }),
                        revert_merge: None,
                    }), &mut send);
                }
                if ok && !ax.cols.is_empty() {
                    ok = style_frames(&ax.cols, limit, |batch| serde_json::to_string(&Msg::WriteDeny {
                        holder, holder_name: holder_name.clone(), sheet, row, col,
                        revert_ops: Vec::new(), revert_styles: Vec::new(),
                        revert_axis_styles: Some(AxisStylePatch { rows: Vec::new(), cols: batch.to_vec() }),
                        revert_merge: None,
                    }), &mut send);
                }
                ok
            } else {
                serde_json::to_string(&Msg::WriteDeny {
                    holder, holder_name, sheet, row, col,
                    revert_ops: Vec::new(), revert_styles: Vec::new(),
                    revert_axis_styles: None, revert_merge: None,
                }).is_ok_and(send)
            }
        }
        _ => unreachable!(),
    }
}

fn latest_cell_op(
    baseline: Option<&SharedBaseline>,
    state: &Mutex<Arc<Grid<Op>>>,
    sheet: usize,
    row: u32,
    col: u32,
) -> Option<Op> {
    if let Some(op) = state.lock().unwrap_or_else(|e| e.into_inner()).get(&(sheet, row, col)) {
        return Some(op.as_ref().clone());
    }
    baseline
        .and_then(|b| b.lock().unwrap_or_else(|e| e.into_inner()).clone())
        .and_then(|b| b.cell_op(sheet, row, col))
}

fn latest_cell_style(
    baseline: Option<&SharedBaseline>,
    axis_styles: Option<&AxisStylesMap>,
    styles: &SharedStyles,
    delta: Option<&SharedStyles>,
    sheet: usize,
    row: u32,
    col: u32,
) -> Option<sheetcore::style::CellStyle> {
    if let Some(st) = styles.lock().unwrap_or_else(|e| e.into_inner()).get(&(sheet, row, col)) {
        return Some(st.as_ref().clone());
    }
    // A delta marker without a live entry is an explicit style cleared by a cell shift.
    if delta.is_some_and(|d| lock_unpoison(d).get(&(sheet, row, col)).is_some()) {
        return None;
    }
    if let Some(st) = baseline
        .and_then(|b| b.lock().unwrap_or_else(|e| e.into_inner()).clone())
        .and_then(|b| b.cell_style(sheet, row, col))
    {
        return Some(st);
    }
    axis_styles
        .and_then(|m| m.get(&sheet))
        .and_then(|ax| ax.get(row, col))
        .map(|s| (**s).clone())
}

fn emit_room_watermark(
    cmd: &Sender<Cmd>,
    roster: &Mutex<RoomRoster>,
    seq: u64,
    structure_revision: usize,
) {
    emit_room_watermark_ack(cmd, roster, seq, structure_revision, 0, 0);
}

fn emit_room_watermark_ack(
    cmd: &Sender<Cmd>,
    roster: &Mutex<RoomRoster>,
    seq: u64,
    structure_revision: usize,
    ack_site: u32,
    ack_ts: u64,
) {
    queue_room_change(
        cmd,
        roster,
        None,
        RoomChange::Message(Msg::Watermark {
            seq,
            structure_revision,
            ack_site,
            ack_ts,
        }),
    );
}

/// 入房证明的定长比较（避免按字节提前退出泄露时序）
fn proof_matches(got: &str, expect: &str) -> bool {
    let (a, b) = (got.as_bytes(), expect.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

impl Net {
    pub(crate) fn handle_id(&self) -> u64 { self.handle_id }

    pub fn is_live(&self) -> bool {
        self.hosting || self.connected.load(Ordering::SeqCst)
    }

    /// 供 `CollabOutbox` 绑定分片的会话级唯一标识：宿主绑定 `(handle_id, session_id)`，
    /// 访客绑定 `(handle_id, site, connection_generation, connected_room_id)`，
    /// 跨房间、重连换代或新会话均不可复用旧分片。
    pub(crate) fn outbox_session_id(&self) -> String {
        if self.hosting {
            if !self.session_id.is_empty() {
                format!("host:{}:{}", self.handle_id, self.session_id)
            } else {
                format!("host:{}:{}", self.handle_id, self.site)
            }
        } else {
            let conn_gen = self.connection_generation.load(Ordering::Acquire);
            let room = self.connected_room_id();
            format!("guest:{}:{}:{}:{}", self.handle_id, self.site, conn_gen, room)
        }
    }

    /// 本连接迄今观测到的写拒绝次数（宿主本地仲裁拒写 + 访客收到 `Msg::WriteDeny`/`Msg::Denied`）。
    pub(crate) fn write_deny_count(&self) -> u64 {
        self.write_deny_count.load(Ordering::Acquire)
    }

    pub(crate) fn dispatch_outbox_meta(&self, sheet: usize, kind: sheetcore::sync::SheetMetaKind) {
        // Invalid or conflicting metadata is a terminal rejection. Putting it
        // back on the FIFO would block every subsequent valid edit forever.
        if !self.broadcast_sheet_meta(sheet, kind) {
            self.write_deny_count.fetch_add(1, Ordering::AcqRel);
            let _ = self.evt_tx.send(NetEvent::Error("协作元数据未能提交，当前更改未同步".into()));
        }
    }

    #[cfg(test)]
    pub(crate) fn set_block_exit_flush_for_test(&self, block: bool) {
        self.block_exit_flush_for_test
            .store(block, Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) fn set_host_sort_reply_timeout_for_test(&self, timeout: Duration) {
        self.host_sort_reply_timeout_ms
            .store(timeout.as_millis().max(1) as u64, Ordering::Release);
    }

    /// 供宿主后台心跳线程监听 `Net::shutdown()`，确保即便测试或异常路径直接关闭 `Net`，心跳线程也会立即停写退出。
    pub fn alive_flag(&self) -> Arc<AtomicBool> {
        self.alive.clone()
    }

    /// 宿主当前在线人数（含宿主自身及已准入/正在同步的访客），供后台心跳写入占用卡与脑裂人数裁决。
    pub fn host_peer_count(&self) -> Option<u32> {
        if !self.hosting {
            return None;
        }
        let n = self
            .host_roster
            .as_ref()
            .map(|r| r.lock().unwrap_or_else(|e| e.into_inner()).names.len().max(1))
            .unwrap_or(1);
        Some(n.min(u32::MAX as usize) as u32)
    }

    /// 可跨线程共享的实时房间人数读取器（即使宿主标签页处于后台挂起状态，心跳线程也能拿到真实人数）。
    pub fn host_peer_counter(&self) -> Option<Arc<dyn Fn() -> u32 + Send + Sync>> {
        if !self.hosting {
            return None;
        }
        let roster = self.host_roster.clone()?;
        Some(Arc::new(move || {
            roster
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .names
                .len()
                .max(1)
                .min(u32::MAX as usize) as u32
        }))
    }

    pub fn set_wake_ctx(&self, ctx: &eframe::egui::Context) {
        let replay = if let Ok(mut guard) = self.wake_ctx.lock() {
            if guard.ctx.is_none() {
                guard.ctx = Some(ctx.clone());
                std::mem::take(&mut guard.missed_wake)
            } else {
                false
            }
        } else {
            false
        };
        if replay {
            ctx.request_repaint();
        }
    }

    #[cfg(test)]
    pub(crate) fn has_wake_ctx(&self) -> bool {
        self.wake_ctx
            .lock()
            .is_ok_and(|guard| guard.ctx.is_some())
    }

    /// 宿主启动时以 O(页数) CoW 快照建立只读基准（零百万格 B-Tree 建树、零样式全表克隆）
    pub fn seed_snapshot(
        &self,
        peer: &sheetcore::sync::Peer,
        workbook: &sheetcore::Workbook,
        mut host_cursor: Cursor,
    ) {
        let _order = self.room_order.as_ref().map(|m| m.lock().unwrap_or_else(|e| e.into_inner()));
        *self.sheet_names.lock().unwrap_or_else(|e| e.into_inner()) = workbook.sheets.iter().map(|s| s.name.clone()).collect();
        if let Some(hb) = &self.host_baseline {
            let base = peer
                .cells
                .baseline()
                .cloned()
                .unwrap_or_else(|| BaselineBook::from_workbook(self.site, workbook));
            *hb.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(base));
        }
        let mut seed_max_ts = 1u64;
        if peer.cells.iter().next().is_none() {
            let empty_ops: Arc<Grid<Op>> = Default::default();
            if let Some(st) = &self.state {
                *st.lock().unwrap_or_else(|e| e.into_inner()) = Arc::clone(&empty_ops);
            }
            if let Some(d) = &self.delta_ops {
                *d.lock().unwrap_or_else(|e| e.into_inner()) = empty_ops;
            }
        } else {
            if let Some(st) = &self.state {
                let mut map = st.lock().unwrap_or_else(|e| e.into_inner());
                *map = Arc::new(
                    peer.cells
                        .iter()
                        .map(|(k, v)| {
                            seed_max_ts = seed_max_ts.max(v.ts);
                            (*k, v.clone())
                        })
                        .collect(),
                );
            }
            if let Some(d) = &self.delta_ops {
                *d.lock().unwrap_or_else(|e| e.into_inner()) = Default::default();
            }
        }
        if let Some(mc) = &self.host_max_clock {
            mc.store(seed_max_ts.max(1), Ordering::Release);
        }
        if let Some(fk) = &self.formula_keys {
            let mut set = fk.lock().unwrap_or_else(|e| e.into_inner());
            set.clear();
            for (&k, op) in peer.cells.iter() {
                if op.formula.is_some() {
                    set.insert(k);
                }
            }
        }
        let empty_styles: Arc<Grid<sheetcore::style::CellStyle>> = Default::default();
        if let Some(ds) = &self.delta_styles {
            *ds.lock().unwrap_or_else(|e| e.into_inner()) = Arc::clone(&empty_styles);
        }
        if let Some(dm) = &self.delta_merges {
            dm.lock().unwrap_or_else(|e| e.into_inner()).clear();
        }
        if let Some(hs) = &self.host_styles {
            // 基准显式样式保留在只读 CoW `BaselineBook` 中，`host_styles` 仅存储建房后的增量改动
            *hs.lock().unwrap_or_else(|e| e.into_inner()) = empty_styles;
        }
        if let Some(hp) = &self.host_file_path {
            *hp.lock().unwrap_or_else(|e| e.into_inner()) = workbook.path.clone();
        }
        if let Some(ht) = &self.host_threads {
            let mut map = ht.lock().unwrap_or_else(|e| e.into_inner());
            map.clear();
            for (si, sh) in workbook.sheets.iter().enumerate() {
                for (k, note) in &sh.notes {
                    if !sh.threads.contains_key(k) {
                        map.insert((si, k.row, k.col), HostComment::Note(note.clone()));
                    }
                }
                for (k, tc) in &sh.threads {
                    map.insert((si, k.row, k.col), HostComment::Thread(tc.clone()));
                }
            }
        }
        if let Some(ha) = &self.host_acked_ts {
            ha.lock().unwrap_or_else(|e| e.into_inner()).clear();
        }
        *self.staged_save_cursor.lock().unwrap_or_else(|e| e.into_inner()) = None;
        if let Some(cache) = &self.host_snapshot_cache {
            cache.clear();
        }
        let mut seeded_wm_key = None;
        if let Some(wm) = &self.host_watermark {
            let mut w_guard = wm.lock().unwrap_or_else(|e| e.into_inner());
            let w = &mut *w_guard;
            w.reset();
            w.clean_since_seed_or_save = !workbook.dirty;
            if let Some(bh) = &self.host_base_hash {
                let initial_hash = bh.lock().unwrap_or_else(|e| e.into_inner()).clone();
                if !initial_hash.is_empty() {
                    w.record_checkpoint(initial_hash, 1, 0);
                }
            }
            let axis_rows = Arc::make_mut(&mut w.axis_rows);
            let axis_cols = Arc::make_mut(&mut w.axis_cols);
            for (si, sh) in workbook.sheets.iter().enumerate() {
                if !sh.row_styles.is_empty() {
                    let rm = axis_rows.entry(si).or_default();
                    for (&r, &id) in &sh.row_styles {
                        if id != 0 {
                            rm.insert(r, (Some(workbook.styles.get(id).clone()), 1));
                        }
                    }
                }
                if !sh.col_styles.is_empty() {
                    let cm = axis_cols.entry(si).or_default();
                    for (&c, &id) in &sh.col_styles {
                        if id != 0 {
                            cm.insert(c, (Some(workbook.styles.get(id).clone()), 1));
                        }
                    }
                }
            }
            seeded_wm_key = Some((w.overlay_rev, w.save_gen, w.current_overlay_tag()));
        }
        if let Some(host) = &self.shift_host {
            let (overlay_rev, save_gen, overlay_tag) = seeded_wm_key.unwrap_or_else(|| {
                let w = lock_unpoison(&host.wm);
                (w.overlay_rev, w.save_gen, w.current_overlay_tag())
            });
            host.store_seeded_overlay_with_wb(
                overlay_rev,
                save_gen,
                overlay_tag,
                CellShiftOverlay::capture(workbook),
                workbook,
            );
        }
        host_cursor.site = self.site;
        host_cursor.color = (self.site % 7) as u8;
        if let Some(roster) = &self.host_roster {
            host_cursor.name = roster.lock().unwrap_or_else(|e| e.into_inner()).name_of(self.site);
        }
        if let Some(hc) = &self.host_cursors {
            hc.lock().unwrap_or_else(|e| e.into_inner()).insert(host_cursor.site, host_cursor);
        }
        drop(_order);
        crate::recalc_sched::collect_current_thread_heap();
        sheetcore::formula::request_worker_heap_collect();
    }

    pub fn set_base_hash(&self, hash: String) {
        let _order = self.room_order.as_ref().map(|m| m.lock().unwrap_or_else(|e| e.into_inner()));
        if !hash.is_empty() && self.has_pending_host_writes() {
            return;
        }
        if let Some(wm) = &self.host_watermark
            && !hash.is_empty()
        {
            let srev = self
                .host_structs
                .as_ref()
                .map_or(0, |h| h.lock().unwrap_or_else(|e| e.into_inner()).len());
            let mut w = wm.lock().unwrap_or_else(|e| e.into_inner());
            let seq = w.seq;
            w.record_checkpoint(hash.clone(), seq, srev);
        }
        if let Some(bh) = &self.host_base_hash {
            *bh.lock().unwrap_or_else(|e| e.into_inner()) = hash;
        }
    }

    /// 绑定宿主当前托管的原文件路径，供保存完成后自动异步刷新增量入房检查点。
    #[allow(dead_code)]
    pub fn set_host_file_path(&self, path: Option<std::path::PathBuf>) {
        if let Some(hp) = &self.host_file_path {
            *hp.lock().unwrap_or_else(|e| e.into_inner()) = path;
        }
    }

    /// 显式记录一次宿主原文件保存对应的 `(file_sha256, watermark_seq, structure_revision)` 检查点。
    #[allow(dead_code)]
    pub fn record_save_checkpoint(&self, file_hash: String) {
        if !self.hosting || file_hash.is_empty() {
            return;
        }
        let _order = self.room_order.as_ref().map(|m| m.lock().unwrap_or_else(|e| e.into_inner()));
        if self.has_pending_host_writes() {
            return;
        }
        let srev = self
            .host_structs
            .as_ref()
            .map_or(0, |h| h.lock().unwrap_or_else(|e| e.into_inner()).len());
        if let Some(wm) = &self.host_watermark {
            let mut w = wm.lock().unwrap_or_else(|e| e.into_inner());
            let seq = w.seq;
            w.record_checkpoint(file_hash, seq, srev);
        }
    }

    /// 启用加入者后台列式工作簿快照直接移交，完成事件自带本次快照。
    #[allow(dead_code)]
    pub fn enable_fast_snapshot_handoff(&self) {
        self.fast_snapshot_handoff.store(true, Ordering::Release);
    }

    /// 以加入者现有工作簿样式表（含主题色 `themes`、图案填充 `patterns`、`quotePrefix`）为种子，
    /// 启用后台列式快照直接移交，使新样式追加在原样式表之后、安装时 `O(1)` 替换且不丢失任何 OOXML 样式扩展。
    #[allow(dead_code)]
    pub fn enable_fast_snapshot_handoff_with_styles(
        &self,
        base_styles: &sheetcore::style::StyleTable,
    ) {
        *self.seed_styles.lock().unwrap_or_else(|e| e.into_inner()) = Some(base_styles.clone());
        self.fast_snapshot_handoff.store(true, Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) fn set_lease_sweep_interval_for_test(&self, interval: Duration) {
        self.host_lease_sweep_ms
            .store(interval.as_millis().max(1) as u64, Ordering::Release);
        self.host_lease_sweep_epoch.fetch_add(1, Ordering::AcqRel);
        let (lock, cvar) = &*self.stop_signal;
        let _g = lock_unpoison(lock);
        cvar.notify_all();
    }

    fn host_now_ms(&self) -> u64 {
        self.t0.elapsed().as_millis() as u64
    }

    fn expire_host_locks(&self) {
        let Some(locks) = &self.host_locks else { return };
        let dead = locks.lock().unwrap_or_else(|e| e.into_inner()).expire(self.host_now_ms());
        if dead.is_empty() {
            return;
        }
        let peers = self
            .host_roster
            .as_ref()
            .map(|r| lock_unpoison(r).all_senders())
            .unwrap_or_default();
        for (sheet, row, col, site) in dead {
            let msg = Msg::LockRelease { site, sheet, row, col };
            if let Some(dispatch) = &self.host_dispatch {
                if !peers.is_empty() {
                    let _ = dispatch
                        .push_priority(Cmd::Deliver(peers.clone(), RoomChange::Message(msg)));
                }
            } else if let Ok(s) = serde_json::to_string(&msg) {
                let _ = self.cmd.send(Cmd::Broadcast(s));
            }
            let _ = self.evt_tx.send(NetEvent::LockRelease { site, sheet, row, col });
        }
    }

    /// 宿主侧直接查询权威租约表，消除 UI 线程与网络线程之间的事件延迟窗口
    pub fn host_lock_conflict_cells(
        &self,
        sheet: usize,
        keys: &[(u32, u32)],
    ) -> Option<(u32, String, u32, u32)> {
        if keys.is_empty() {return None;}
        if self.host_shift_pending_ack() {
            return Some((0,"工作表位置正在更新".into(),keys[0].0,keys[0].1));
        }
        let locks = self.host_locks.as_ref()?;
        self.expire_host_locks();
        let now = self.host_now_ms();
        let lt = locks.lock().unwrap_or_else(|e| e.into_inner());
        if lt.is_empty() {
            return None;
        }
        // 大范围选区而活跃锁极少时，先快速确认该表是否存在他人有效租约
        if keys.len() > lt.len().saturating_mul(4)
            && !lt.iter().any(|((sh, _, _), h)| {
                sh == sheet && h.site != self.site && now.saturating_sub(h.at_ms) < lt.ttl_ms
            })
        {
            return None;
        }
        for (r, c) in keys {
            if let Some(h) = lt.holder_other(sheet, *r, *c, self.site, now) {
                return Some((h.site, h.name.clone(), *r, *c));
            }
        }
        None
    }

    pub fn host_lock_conflict_rect(
        &self,
        sheet: usize,
        rect: (u32, u32, u32, u32),
    ) -> Option<(u32, String, u32, u32)> {
        if self.host_shift_pending_ack() {return Some((0,"工作表位置正在更新".into(),rect.0,rect.1));}
        let locks = self.host_locks.as_ref()?;
        self.expire_host_locks();
        let now = self.host_now_ms();
        let lt = locks.lock().unwrap_or_else(|e| e.into_inner());
        lt.conflicts_rect(sheet, rect.0, rect.1, rect.2, rect.3, self.site, now)
            .map(|((r, c), h)| (h.site, h.name.clone(), r, c))
    }

    pub fn host_lock_conflict_structural(
        &self,
        sheet: usize,
        op: &sheetcore::structural::Structural,
    ) -> Option<(u32, String, u32, u32)> {
        if self.host_shift_pending_ack() {
            let (row, col) = structural_anchor(op);
            return Some((0, "工作表位置正在更新".into(), row, col));
        }
        let locks = self.host_locks.as_ref()?;
        self.expire_host_locks();
        let now = self.host_now_ms();
        let lt = locks.lock().unwrap_or_else(|e| e.into_inner());
        lt.conflicts_structural(sheet, op, self.site, now)
            .map(|((r, c), h)| (h.site, h.name.clone(), r, c))
    }

    /// 客户端：宿主已确认提交的本站点最大单元格逻辑时间戳（重连时用于排除已确认 op，避免结构变更后错位重放）
    pub fn acked_op_ts(&self) -> u64 {
        self.acked_op_ts.load(Ordering::Acquire)
    }

    /// 客户端：当前/最近一次握手成功的房间 session ID
    pub fn connected_room_id(&self) -> String {
        self.connected_room_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// UI 校验并应用回执期间，读取线程不能切换房间或重置该房间的保存水位。
    pub(crate) fn save_receipt_room(&self) -> Arc<Mutex<String>> {
        self.connected_room_id.clone()
    }

    /// 客户端：宿主在 Welcome 握手中声明的共享工作簿标题（用于单文件协作标签页展示真实文件名）
    pub fn connected_doc_title(&self) -> Option<String> {
        let t = self
            .connected_doc_title
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .trim()
            .to_string();
        (!t.is_empty()).then_some(t)
    }

    /// 测试用：把一条事件塞进本连接的事件队列，模拟网络线程产生的事件（例如重连后的 Welcome）
    #[cfg(test)]
    pub(crate) fn inject_event_for_test(&self, ev: NetEvent) {
        let _ = self.evt_tx.send(ev);
    }

    pub fn broadcast_op(&self, op: Op) {
        self.broadcast_ops(vec![op]);
    }

    pub fn broadcast_ops(&self, mut ops: Vec<Op>) {
        if ops.is_empty() {
            return;
        }
        let _order = self.room_order.as_ref().map(|m| m.lock().unwrap_or_else(|e| e.into_inner()));
        if self.host_shift_pending_ack() {
            self.write_deny_count.fetch_add(1, Ordering::AcqRel);
            for op in &ops {
                let prev=self.state.as_ref().and_then(|st| latest_cell_op(self.host_baseline.as_ref(),st,op.sheet,op.row,op.col));
                let _=self.evt_tx.send(NetEvent::WriteRejected {holder:0,holder_name:"工作表位置正在更新".into(),
                    sheet:op.sheet,row:op.row,col:op.col,revert_ops:vec![(op.row,op.col,prev)],revert_styles:Vec::new(),
                    revert_axis_styles:None,revert_merge:None});
            }
            return;
        }
        let now = self.host_now_ms();
        let has_expired = self.host_locks.as_ref().is_some_and(|table| {
            let lt = table.lock().unwrap_or_else(|e| e.into_inner());
            !lt.is_empty() && lt.iter().any(|(_, h)| now.saturating_sub(h.at_ms) >= lt.ttl_ms)
        });
        if has_expired {
            self.expire_host_locks();
        }
        let locks = self.host_locks.as_ref().map(|table| table.lock().unwrap_or_else(|e| e.into_inner()));
        let has_other_locks = locks.as_ref().is_some_and(|lt| {
            !lt.is_empty()
                && lt
                    .iter()
                    .any(|(_, h)| h.site != self.site && now.saturating_sub(h.at_ms) < lt.ttl_ms)
        });
        if has_other_locks {
            ops.retain_mut(|op| {
                op.site = self.site;
                if let Some(holder) = locks
                    .as_ref()
                    .and_then(|lt| lt.holder_other(op.sheet, op.row, op.col, self.site, now))
                {
                    let prev = self.state.as_ref().and_then(|st| {
                        latest_cell_op(self.host_baseline.as_ref(), st, op.sheet, op.row, op.col)
                    });
                    self.write_deny_count.fetch_add(1, Ordering::AcqRel);
                    let _ = self.evt_tx.send(NetEvent::WriteRejected {
                        holder: holder.site,
                        holder_name: holder.name.clone(),
                        sheet: op.sheet,
                        row: op.row,
                        col: op.col,
                        revert_ops: vec![(op.row, op.col, prev)],
                        revert_styles: Vec::new(),
                        revert_axis_styles: None,
                        revert_merge: None,
                    });
                    return false;
                }
                true
            });
        } else {
            for op in &mut ops {
                op.site = self.site;
            }
        }
        drop(locks);
        if ops.is_empty() { return; }
        let shared: Vec<Arc<Op>> = ops.into_iter().map(Arc::new).collect();
        self.commit_and_dispatch_shared_ops(shared);
    }

    /// 零克隆批量广播已由 `Peer::local_set_shared` 构造的 `Arc<Op>` 切片。
    #[allow(dead_code)]
    pub fn broadcast_shared_ops(&self, mut ops: Vec<Arc<Op>>) {
        if ops.is_empty() {
            return;
        }
        let _order = self.room_order.as_ref().map(|m| m.lock().unwrap_or_else(|e| e.into_inner()));
        if self.host_shift_pending_ack() {
            self.write_deny_count.fetch_add(1, Ordering::AcqRel);
            for op in &ops {
                let prev=self.state.as_ref().and_then(|st| latest_cell_op(self.host_baseline.as_ref(),st,op.sheet,op.row,op.col));
                let _=self.evt_tx.send(NetEvent::WriteRejected {holder:0,holder_name:"工作表位置正在更新".into(),
                    sheet:op.sheet,row:op.row,col:op.col,revert_ops:vec![(op.row,op.col,prev)],revert_styles:Vec::new(),
                    revert_axis_styles:None,revert_merge:None});
            }
            return;
        }
        let now = self.host_now_ms();
        let has_expired = self.host_locks.as_ref().is_some_and(|table| {
            let lt = table.lock().unwrap_or_else(|e| e.into_inner());
            !lt.is_empty() && lt.iter().any(|(_, h)| now.saturating_sub(h.at_ms) >= lt.ttl_ms)
        });
        if has_expired {
            self.expire_host_locks();
        }
        let locks = self.host_locks.as_ref().map(|table| table.lock().unwrap_or_else(|e| e.into_inner()));
        let has_other_locks = locks.as_ref().is_some_and(|lt| {
            !lt.is_empty()
                && lt
                    .iter()
                    .any(|(_, h)| h.site != self.site && now.saturating_sub(h.at_ms) < lt.ttl_ms)
        });
        if has_other_locks {
            ops.retain_mut(|op_arc| {
                if op_arc.site != self.site {
                    Arc::make_mut(op_arc).site = self.site;
                }
                if let Some(holder) = locks.as_ref().and_then(|lt| {
                    lt.holder_other(op_arc.sheet, op_arc.row, op_arc.col, self.site, now)
                }) {
                    let prev = self.state.as_ref().and_then(|st| {
                        latest_cell_op(
                            self.host_baseline.as_ref(),
                            st,
                            op_arc.sheet,
                            op_arc.row,
                            op_arc.col,
                        )
                    });
                    self.write_deny_count.fetch_add(1, Ordering::AcqRel);
                    let _ = self.evt_tx.send(NetEvent::WriteRejected {
                        holder: holder.site,
                        holder_name: holder.name.clone(),
                        sheet: op_arc.sheet,
                        row: op_arc.row,
                        col: op_arc.col,
                        revert_ops: vec![(op_arc.row, op_arc.col, prev)],
                        revert_styles: Vec::new(),
                        revert_axis_styles: None,
                        revert_merge: None,
                    });
                    return false;
                }
                true
            });
        } else {
            for op_arc in &mut ops {
                if op_arc.site != self.site {
                    Arc::make_mut(op_arc).site = self.site;
                }
            }
        }
        drop(locks);
        if ops.is_empty() {
            return;
        }
        self.commit_and_dispatch_shared_ops(ops);
    }

    fn commit_and_dispatch_shared_ops(&self, ops: Vec<Arc<Op>>) {
        let mut touched_formula = false;
        if let (Some(state), Some(delta), Some(fk), Some(mc)) = (
            &self.state,
            &self.delta_ops,
            &self.formula_keys,
            &self.host_max_clock,
        ) {
            touched_formula = update_host_shared_ops(state, delta, fk, mc, ops.iter().cloned());
        }
        if let Some(roster) = &self.host_roster {
            let wm_seq = self.host_watermark.as_ref().map(|wm| {
                wm.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .record_ops_with_overlay(ops.iter().map(Arc::as_ref), touched_formula)
            });
            let struct_rev = self
                .host_structs
                .as_ref()
                .map_or(0, |h| h.lock().unwrap_or_else(|e| e.into_inner()).len());
            queue_room_change(&self.cmd, roster, None, RoomChange::SharedCells(ops));
            if let Some(seq) = wm_seq {
                emit_room_watermark(&self.cmd, roster, seq, struct_rev);
            }
        } else {
            let _ = self.cmd.send(Cmd::SharedCells(ops));
        }
    }

    pub fn supports_thread_changes(&self) -> bool { self.thread_changes_cap.load(Ordering::Acquire) }
    pub(crate) fn supports_room_tx(&self) -> bool { self.room_tx_cap.load(Ordering::Acquire) }
    pub(crate) fn supports_conditional_paste(&self) -> bool {
        self.conditional_paste_cap.load(Ordering::Acquire)
    }
    pub(crate) fn supports_full_tx_overlay(&self) -> bool {
        self.full_tx_overlay_cap.load(Ordering::Acquire)
    }
    pub(crate) fn supports_pivot_sync(&self) -> bool {
        self.pivot_sync_cap.load(Ordering::Acquire)
    }
    pub(crate) fn supports_table_filters(&self) -> bool {
        self.table_filter_cap.load(Ordering::Acquire)
    }
    pub(crate) fn supports_validation_sync(&self) -> bool {
        self.supports_conditional_paste() && self.validation_sync_cap.load(Ordering::Acquire)
    }
    pub(crate) fn supports_sheet_tab_tx(&self) -> bool {
        if self.hosting {
            self.shift_host.as_ref().is_none_or(|host| {
                lock_unpoison(&host.roster).all_peers_have_cap(|c| c.supports_sheet_tab_tx())
            })
        } else {
            self.supports_room_tx()
                && self.supports_full_tx_overlay()
                && self.protocol_negotiation().is_some_and(|n| {
                    n.is_allowed() && n.peer_gen() >= sheetcore::sync::PROTOCOL_GEN_SHEET_TAB_TX
                })
        }
    }
    pub(crate) fn supports_canvas_object_tx(&self) -> bool {
        if self.hosting {
            self.shift_host.as_ref().is_none_or(|host| {
                lock_unpoison(&host.roster).all_peers_have_cap(|c| c.supports_canvas_object_tx())
            })
        } else {
            self.supports_room_tx()
                && self.supports_full_tx_overlay()
                && self.protocol_negotiation().is_some_and(|n| {
                    n.is_allowed()
                        && n.peer_gen() >= sheetcore::sync::PROTOCOL_GEN_CANVAS_OBJECT_TX
                })
        }
    }
    pub(crate) fn supports_sheet_filter_sync(&self) -> bool {
        if self.hosting {
            self.shift_host.as_ref().is_none_or(|host| {
                lock_unpoison(&host.roster).all_peers_have_cap(|c| c.supports_sheet_filter_sync())
            })
        } else {
            self.supports_table_filters()
                && self.protocol_negotiation().is_some_and(|n| {
                    n.is_allowed()
                        && n.peer_gen() >= sheetcore::sync::PROTOCOL_GEN_SHEET_FILTER_SYNC
                })
        }
    }
    pub fn protocol_negotiation(&self) -> Option<sheetcore::sync::ProtocolNegotiation> {
        *lock_unpoison(&self.protocol_negotiation)
    }
    /// Gen 6 peer-equality metadata and guest-initiated workbook features. A host
    /// requires every online member to understand them; a guest requires the host to.
    pub(crate) fn supports_peer_eq_meta(&self) -> bool {
        if self.hosting {
            self.shift_host.as_ref().is_none_or(|host| {
                lock_unpoison(&host.roster).all_peers_have_cap(|c| c.supports_peer_eq_meta())
            })
        } else {
            self.supports_room_tx()
                && self.protocol_negotiation().is_some_and(|n| {
                    n.is_allowed() && n.peer_gen() >= sheetcore::sync::PROTOCOL_GEN_PEER_EQ_META
                })
        }
    }
    pub(crate) fn supports_dynamic_array_tx(&self) -> bool {
        if self.hosting {
            self.shift_host.as_ref().is_some_and(|host| {
                lock_unpoison(&host.roster).all_peers_have_cap(|c| c.supports_dynamic_array_tx())
            })
        } else {
            self.supports_room_tx() && self.protocol_negotiation().is_some_and(|n| {
                n.is_allowed() && n.peer_gen() >= sheetcore::sync::PROTOCOL_GEN_DYNAMIC_ARRAY_TX
            })
        }
    }
    pub fn protocol_upgrade_notice(&self) -> Option<String> {
        lock_unpoison(&self.protocol_upgrade_notice).clone()
    }
    #[cfg(test)]
    pub(crate) fn peer_protocol_gen(&self) -> Option<u16> {
        self.protocol_negotiation().map(|n| n.peer_gen())
    }
    #[cfg(test)]
    pub(crate) fn set_protocol_negotiation_for_test(
        &self,
        neg: Option<sheetcore::sync::ProtocolNegotiation>,
    ) {
        *lock_unpoison(&self.protocol_negotiation) = neg;
    }
    pub(crate) fn force_full_snapshot_on_reconnect(&self) {
        self.force_full.store(true, Ordering::Release);
    }

    pub fn pending_structure(&self) -> bool { self.pending_structure.load(Ordering::Acquire) }
    pub fn finish_structure(&self) {
        *lock_unpoison(&self.shift_pending) = None;
        *lock_unpoison(&self.room_tx_pending) = None;
        self.pending_structure.store(false, Ordering::Release);
    }
    #[cfg(test)]
    pub(crate) fn arm_room_tx_pending_for_test(
        &self,
        id: u64,
        phase: CellShiftPhase,
        patch: Arc<RoomTxPatch>,
    ) {
        *lock_unpoison(&self.room_tx_pending) = Some((id, phase, patch));
        self.pending_structure.store(true, Ordering::Release);
    }

    pub fn structure_seen(&self) -> usize { self.structure_seen.lock().unwrap_or_else(|e| e.into_inner()).seen }
    pub fn note_structure(&self, count: usize) { self.structure_seen.lock().unwrap_or_else(|e| e.into_inner()).consume(count); }
    pub fn set_structure_revision(&self, revision: usize) {
        *self.structure_seen.lock().unwrap_or_else(|e| e.into_inner()) = StructureProgress { seen:revision,..Default::default() };
    }
    pub fn reset_structure(&self) { self.set_structure_revision(0); }
    pub(crate) fn shift_seq(&self) -> u64 { self.shift_seq.load(Ordering::Acquire) }
    pub(crate) fn set_shift_seq(&self, seq: u64) { self.shift_seq.store(seq, Ordering::Release); }
    pub(crate) fn coord_epoch(&self) -> CoordEpoch {
        CoordEpoch {
            struct_rev: self.structure_seen(),
            shift_seq: self.shift_seq(),
        }
    }
    pub(crate) fn reset_coord_epoch(&self) {
        self.reset_structure();
        self.set_shift_seq(0);
    }

    pub fn sort_clock_ranges(&self) -> Vec<(u64,u64)> { self.local_sort_ranges.lock().unwrap_or_else(|e| e.into_inner()).clone() }

    #[cfg(test)]
    pub fn pending_sort_ranges(&self) -> Vec<(u64,u64)> {
        self.pending_sorts.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|(&first,b)| (first,first + b.ops.len() as u64)).collect()
    }

    pub fn finish_sort(&self, first_ts: u64) { self.pending_sorts.lock().unwrap_or_else(|e| e.into_inner()).remove(&first_ts); }

    pub fn discard_pending_sorts(&self) -> Vec<u64> {
        std::mem::take(&mut *self.pending_sorts.lock().unwrap_or_else(|e| e.into_inner())).into_keys().collect()
    }

    pub(crate) fn check_sort(&self, target: crate::net_sort::SortTarget, plan: sheetcore::sync::SortPermutation, sheet: sheetcore::Sheet,
                              styles: sheetcore::style::StyleTable, reply: SortVote) {
        let events = self.evt_tx.clone();
        spawn_collecting_thread(move || {
            let batch = crate::net_sort::from_sheet(&sheet,&styles,&plan,|| reply.pending()).map(Arc::new);
            let _ = events.send(NetEvent::SortReady(target,batch,reply));
        });
    }

    pub(crate) fn broadcast_sort(&self, batch: SortBatch) {
        let batch = Arc::new(batch);
        if let (
            Some(order),
            Some(roster),
            Some(baseline),
            Some(fk),
            Some(wm),
            Some(max_clock),
            Some(state),
            Some(delta),
            Some(styles),
            Some(delta_styles),
        ) = (
            &self.room_order,
            &self.host_roster,
            &self.host_baseline,
            &self.formula_keys,
            &self.host_watermark,
            &self.host_max_clock,
            &self.state,
            &self.delta_ops,
            &self.host_styles,
            &self.delta_styles,
        ) {
            let commit_host_sort = |batch: Arc<SortBatch>,
                                    order: &Arc<Mutex<()>>,
                                    roster: &Arc<Mutex<RoomRoster>>,
                                    baseline: &SharedBaseline,
                                    fk: &Arc<Mutex<BTreeSet<(usize, u32, u32)>>>,
                                    wm: &Arc<Mutex<HostWatermark>>,
                                    max_clock: &Arc<AtomicU64>,
                                    state: &SharedGrid<Op>,
                                    delta: &SharedGrid<Op>,
                                    styles: &SharedStyles,
                                    delta_styles: &SharedStyles,
                                    host_locks: &Arc<Mutex<sheetcore::sync::LockTable>>,
                                    host_structs: &Arc<Mutex<HostStructHistory>>,
                                    cmd: &Sender<Cmd>,
                                    evt_tx: &EvtTx,
                                    site: u32,
                                    t0: std::time::Instant| {
                for attempt in 0..3 {
                    let axis_snap = wm.lock().unwrap_or_else(|e| e.into_inner()).axis_styles_snapshot();
                    materialize_shared_baseline(baseline);
                    let current = RoomGrids::capture(baseline, axis_snap, state, delta, styles, delta_styles);
                    let next = current.apply(&batch);
                    let _order = order.lock().unwrap_or_else(|e| e.into_inner());
                    let leases = host_locks.lock().unwrap_or_else(|e| e.into_inner());
                    let (r1, c1, r2, c2) = batch.plan.region;
                    let history = host_structs.lock().unwrap_or_else(|e| e.into_inner());
                    let now = t0.elapsed().as_millis() as u64;
                    let allowed = history
                        .since_iter(batch.plan.structural_revision)
                        .is_some_and(|mut changes| changes.all(|(s, _)| *s != batch.plan.sheet))
                        && leases
                            .conflicts_rect(batch.plan.sheet, r1, c1, r2, c2, site, now)
                            .is_none();
                    if allowed && current.publish(&next, state, delta, styles, delta_styles) {
                        if let Some(m) = batch.ops.iter().map(|o| o.ts).max() {
                            max_clock.fetch_max(m, Ordering::AcqRel);
                        }
                        update_formula_keys_for_sort(fk, &batch.ops);
                        let seq = wm.lock().unwrap_or_else(|e| e.into_inner()).record_sort(&batch);
                        let struct_rev = history.len();
                        if !batch.styles.is_empty() {
                            let _ = evt_tx.send(NetEvent::CommittedSortStyles(batch.clone()));
                        }
                        queue_room_change(cmd, roster, None, RoomChange::Sort(batch));
                        emit_room_watermark(cmd, roster, seq, struct_rev);
                        return;
                    }
                    if !allowed || attempt == 2 {
                        let later = history
                            .since_vec(batch.plan.structural_revision)
                            .unwrap_or_default();
                        let axis_now = wm.lock().unwrap_or_else(|e| e.into_inner()).axis_styles_snapshot();
                        let correction = SortCorrection::capture(
                            batch,
                            baseline,
                            axis_now,
                            state,
                            styles,
                            &later,
                        );
                        let _ = evt_tx.send(NetEvent::LocalSortRepair(correction));
                        return;
                    }
                }
            };
            let host_locks = self.host_locks.as_ref().expect("host lease table");
            let host_structs = self
                .host_structs
                .as_ref()
                .expect("host structural history");
            if batch.ops.len() + batch.styles.len() > 4_096 {
                let order = order.clone();
                let roster = roster.clone();
                let baseline = baseline.clone();
                let fk = fk.clone();
                let wm = wm.clone();
                let max_clock = max_clock.clone();
                let state = state.clone();
                let delta = delta.clone();
                let styles = styles.clone();
                let delta_styles = delta_styles.clone();
                let host_locks = host_locks.clone();
                let host_structs = host_structs.clone();
                let cmd = self.cmd.clone();
                let evt_tx = self.evt_tx.clone();
                let site = self.site;
                let t0 = self.t0;
                spawn_collecting_thread(move || {
                    commit_host_sort(
                        batch,
                        &order,
                        &roster,
                        &baseline,
                        &fk,
                        &wm,
                        &max_clock,
                        &state,
                        &delta,
                        &styles,
                        &delta_styles,
                        &host_locks,
                        &host_structs,
                        &cmd,
                        &evt_tx,
                        site,
                        t0,
                    );
                });
            } else {
                commit_host_sort(
                    batch,
                    order,
                    roster,
                    baseline,
                    fk,
                    wm,
                    max_clock,
                    state,
                    delta,
                    styles,
                    delta_styles,
                    host_locks,
                    host_structs,
                    &self.cmd,
                    &self.evt_tx,
                    self.site,
                    self.t0,
                );
            }
        } else {
            let first = batch.plan.first_ts;
            let end = first + batch.ops.len() as u64;
            let mut ranges = self.local_sort_ranges.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(last) = ranges.last_mut() && last.1 == first { last.1 = end; }
            else { ranges.push((first,end)); }
            drop(ranges);
            self.pending_sorts.lock().unwrap_or_else(|e| e.into_inner()).insert(first,batch.clone());
            let generation = self.connection_generation.load(Ordering::Acquire);
            let _ = self.cmd.send(Cmd::Sort(generation,batch));
        }
    }

    /// 请求编辑某格
    pub fn request_lock(&self, sheet: usize, row: u32, col: u32, name: &str) {
        // 宿主自己也是参与者：走本地租约表，否则「自己锁不住自己」
        if let Some(locks) = &self.host_locks {
            self.expire_host_locks();
            let auth_name = self
                .host_roster
                .as_ref()
                .map(|r| r.lock().unwrap_or_else(|e| e.into_inner()).name_of(self.site))
                .unwrap_or_else(|| clean_member_name(name, self.site));
            let now = self.host_now_ms();
            let (outcome, evicted) = {
                let mut lt = locks.lock().unwrap_or_else(|e| e.into_inner());
                let outcome = lt.request(sheet, row, col, self.site, &auth_name, now);
                let evicted = match outcome {
                    sheetcore::sync::LockOutcome::Denied { .. } => Vec::new(),
                    _ => lt.release_all_except(self.site, (sheet, row, col)),
                };
                (outcome, evicted)
            };
            if !evicted.is_empty() {
                let peers = self
                    .host_roster
                    .as_ref()
                    .map(|r| lock_unpoison(r).all_senders())
                    .unwrap_or_default();
                for (psh, pr, pc) in evicted {
                    let msg = Msg::LockRelease {
                        site: self.site,
                        sheet: psh,
                        row: pr,
                        col: pc,
                    };
                    if let Some(dispatch) = &self.host_dispatch {
                        if !peers.is_empty() {
                            let _ = dispatch.push_priority(Cmd::Deliver(
                                peers.clone(),
                                RoomChange::Message(msg),
                            ));
                        }
                    } else if let Ok(s) = serde_json::to_string(&msg) {
                        let _ = self.cmd.send(Cmd::Broadcast(s));
                    }
                    let _ = self.evt_tx.send(NetEvent::LockRelease {
                        site: self.site,
                        sheet: psh,
                        row: pr,
                        col: pc,
                    });
                }
            }
            match outcome {
                sheetcore::sync::LockOutcome::Denied { holder, name: hn } => {
                    let _ = self.evt_tx.send(NetEvent::LockDeny {
                        holder,
                        holder_name: hn,
                        sheet,
                        row,
                        col,
                    });
                }
                _ => {
                    let msg = Msg::LockOk {
                        site: self.site,
                        name: auth_name.clone(),
                        sheet,
                        row,
                        col,
                    };
                    if let (Some(dispatch), Some(roster)) = (&self.host_dispatch, &self.host_roster)
                    {
                        let peers = lock_unpoison(roster).all_senders();
                        if !peers.is_empty() {
                            let _ = dispatch
                                .push_priority(Cmd::Deliver(peers, RoomChange::Message(msg)));
                        }
                    } else if let Ok(s) = serde_json::to_string(&msg) {
                        let _ = self.cmd.send(Cmd::Broadcast(s));
                    }
                    let _ = self.evt_tx.send(NetEvent::LockOk {
                        site: self.site,
                        name: auth_name,
                        sheet,
                        row,
                        col,
                    });
                }
            }
            return;
        }
        let msg = Msg::LockReq {
            site: self.site,
            name: name.to_string(),
            sheet,
            row,
            col,
        };
        if let Ok(s) = serde_json::to_string(&msg) {
            let _ = self.cmd.send(Cmd::Broadcast(s));
        }
    }

    pub fn release_lock(&self, sheet: usize, row: u32, col: u32) {
        if let Some(locks) = &self.host_locks {
            if !locks.lock().unwrap_or_else(|e| e.into_inner()).release(sheet, row, col, self.site) {
                return;
            }
        }
        let msg = Msg::LockRelease { site: self.site, sheet, row, col };
        if let (Some(dispatch), Some(roster)) = (&self.host_dispatch, &self.host_roster) {
            let peers = lock_unpoison(roster).all_senders();
            if !peers.is_empty() {
                let _ = dispatch.push_priority(Cmd::Deliver(peers, RoomChange::Message(msg)));
            }
        } else if let Ok(s) = serde_json::to_string(&msg) {
            let _ = self.cmd.send(Cmd::Broadcast(s));
        }
    }

    /// 客户端请求宿主代为将权威合并状态写入共享原文件
    pub fn request_save(&self) {
        if self.hosting {
            return;
        }
        let msg = Msg::SaveReq { site: self.site };
        if let Ok(s) = serde_json::to_string(&msg) {
            let _ = self.cmd.send(Cmd::Broadcast(s));
        }
    }

    /// Gen 6 访客请求宿主开启编辑审计（`strict == false`）或升级严格防篡改模式（`strict == true`）。
    pub fn request_audit_mode(&self, strict: bool) -> bool {
        if self.hosting || !self.is_live() || !self.supports_peer_eq_meta() {
            return false;
        }
        let msg = Msg::AuditModeReq {
            site: self.site,
            strict,
        };
        serde_json::to_string(&msg)
            .ok()
            .is_some_and(|s| self.cmd.send(Cmd::Broadcast(s)).is_ok())
    }

    /// Gen 6 宿主单播拒绝指定访客的远程保存请求（仅向支持 Gen 6 的成员发送）。
    pub fn reject_save_request(&self, site: u32, reason: String) {
        let Some(host) = self.shift_host.as_ref() else {
            return;
        };
        let msg = Msg::SaveRejected { reason };
        if !msg.is_within_limits() {
            return;
        }
        let roster = lock_unpoison(&host.roster);
        let target = roster.peers.get(&site).and_then(|(conn, tx, _)| {
            roster
                .peer_has_cap(site, *conn, |c| c.supports_peer_eq_meta())
                .then(|| tx.clone())
        });
        drop(roster);
        if let Some(peer) = target {
            let _ = self.cmd.send(Cmd::Deliver(vec![peer], RoomChange::Message(msg)));
        }
    }

    /// Gen 6 宿主单播拒绝指定访客的审计模式变更请求（仅向支持 Gen 6 的成员发送）。
    pub fn reject_audit_mode_request(&self, site: u32, reason: String) {
        let Some(host) = self.shift_host.as_ref() else {
            return;
        };
        let msg = Msg::AuditModeRejected { reason };
        if !msg.is_within_limits() {
            return;
        }
        let roster = lock_unpoison(&host.roster);
        let target = roster.peers.get(&site).and_then(|(conn, tx, _)| {
            roster
                .peer_has_cap(site, *conn, |c| c.supports_peer_eq_meta())
                .then(|| tx.clone())
        });
        drop(roster);
        if let Some(peer) = target {
            let _ = self.cmd.send(Cmd::Deliver(vec![peer], RoomChange::Message(msg)));
        }
    }

    /// Gen 6 访客向宿主发起受保护区域密码解锁请求（宿主校验后按成员隔离授信）。
    pub(crate) fn request_range_unlock(
        &self,
        sheet: usize,
        title: String,
        password: String,
    ) -> bool {
        if self.hosting || !self.supports_peer_eq_meta() || !self.is_live() {
            return false;
        }
        let msg = Msg::RangeUnlockReq {
            site: self.site,
            sheet,
            title,
            password,
        };
        if !msg.is_within_limits() {
            return false;
        }
        let Ok(s) = serde_json::to_string(&msg) else {
            return false;
        };
        self.cmd.send(Cmd::Broadcast(s)).is_ok()
    }

    /// Gen 6 宿主单播回复指定访客的受保护区域密码解锁结果（仅向支持 Gen 6 的成员发送）。
    pub(crate) fn reply_range_unlock(
        &self,
        site: u32,
        sheet: usize,
        title: String,
        granted: bool,
        reason: String,
    ) {
        let Some(host) = self.shift_host.as_ref() else {
            return;
        };
        let msg = Msg::RangeUnlockResult {
            sheet,
            title,
            granted,
            reason,
        };
        if !msg.is_within_limits() {
            return;
        }
        let roster = lock_unpoison(&host.roster);
        let target = roster.peers.get(&site).and_then(|(conn, tx, _)| {
            roster
                .peer_has_cap(site, *conn, |c| c.supports_peer_eq_meta())
                .then(|| tx.clone())
        });
        drop(roster);
        if let Some(peer) = target {
            let _ = self.cmd.send(Cmd::Deliver(vec![peer], RoomChange::Message(msg)));
        }
    }

    /// Preflight wire-size and Gen 6 capability check matching `broadcast_sheet_meta` so callers
    /// can refuse oversize/unsendable Gen 6 metadata BEFORE mutating local state or marking synced.
    pub(crate) fn can_send_peer_eq_meta(
        &self,
        sheet: usize,
        kind: &sheetcore::sync::SheetMetaKind,
    ) -> bool {
        if !kind.valid(sheet) {
            return false;
        }
        if kind.is_peer_eq_meta() {
            if !self.supports_peer_eq_meta() || !self.is_live() {
                return false;
            }
            if !serde_json::to_vec(kind).is_ok_and(|bytes| bytes.len() < MAX_PLAIN_LINE - 1024) {
                return false;
            }
            if !self.hosting {
                let msg = Msg::SheetMetaOp {
                    site: self.site,
                    sheet,
                    ts: 0,
                    kind: kind.clone(),
                };
                if !serde_json::to_string(&msg).is_ok_and(|s| s.len() <= MAX_PLAIN_LINE) {
                    return false;
                }
            }
        }
        true
    }

    pub(crate) fn mark_event_applying(&self, event: &NetEvent) -> Option<ApplyingHostWrite> {
        let pending = self.evt_tx.pending_host_writes.as_ref()?;
        let units = event.host_write_units();
        (units != 0).then(|| ApplyingHostWrite { pending: pending.clone(), units })
    }

    pub(crate) fn has_pending_host_writes(&self) -> bool {
        self.evt_tx.pending_host_writes.as_ref().is_some_and(|n| n.load(Ordering::Acquire) != 0)
    }

    /// Only a caught-up workbook can be paired with the current room cursor.
    /// Check under the same lock as the watermark update and event enqueue.
    pub fn current_watermark_cursor(&self) -> Option<(u64, usize)> {
        if !self.hosting {
            return None;
        }
        let _order = self.room_order.as_ref().map(|m| m.lock().unwrap_or_else(|e| e.into_inner()));
        if self.has_pending_host_writes() {
            return None;
        }
        let wm_seq = self.host_watermark.as_ref()?.lock().unwrap_or_else(|e| e.into_inner()).seq;
        let srev = self
            .host_structs
            .as_ref()
            .map_or(0, |h| h.lock().unwrap_or_else(|e| e.into_inner()).len());
        Some((wm_seq, srev))
    }

    fn note_local_watermark_edit(&self) {
        if self.hosting {
            return;
        }
        let _room = lock_unpoison(&self.connected_room_id);
        self.takeover.local_metadata.store(true, Ordering::Release);
        let cur_wm = self.last_watermark_seq.load(Ordering::Acquire);
        let _ = self.min_saved_watermark.try_update(
            Ordering::AcqRel,
            Ordering::Acquire,
            |prev| Some(prev.max(cur_wm).saturating_add(1)),
        );
    }

    #[cfg(test)]
    pub(crate) fn mark_unconfirmed_guest_edit_for_test(&self) {
        self.note_local_watermark_edit();
    }

    pub(crate) fn has_unconfirmed_guest_edits(&self) -> bool {
        let _room = lock_unpoison(&self.connected_room_id);
        self.min_saved_watermark.load(Ordering::Acquire) > self.last_watermark_seq.load(Ordering::Acquire)
    }

    /// 远端的冻结、列宽等变更也会推进房间水位，即使本机没有待确认的编辑。
    pub fn save_watermark_satisfied(&self, saved_wm: Option<u64>) -> bool {
        let min_needed = self.min_saved_watermark.load(Ordering::Acquire);
        match saved_wm {
            Some(wm) => wm >= min_needed && wm >= self.last_watermark_seq.load(Ordering::Acquire),
            // 旧宿主不带水位时仍沿用原有的单元格时钟与本机待确认检查。
            None => min_needed == 0,
        }
    }

    /// 当宿主保存回执确认覆盖当前水位后，清理已落盘的最低水位要求（并发新编辑推进更高水位时自动保留）。
    pub fn clear_saved_watermark(&self, saved_wm: Option<u64>) {
        let Some(wm) = saved_wm else {
            return;
        };
        let _ = self.min_saved_watermark.try_update(
            Ordering::AcqRel,
            Ordering::Acquire,
            |cur| if cur <= wm { Some(0) } else { Some(cur) },
        );
    }

    /// 宣告并签名本机防篡改审计身份（宿主缓存并广播；访客用本连接随机 nonce 签名证明持有私钥）
    pub fn announce_audit_identity(
        &self,
        display_name: &str,
        kp: &sheetcore::audit::AuditKeyPair,
    ) {
        let author = crate::audit_store::current_author(display_name, kp);
        let nonce = if self.hosting {
            0
        } else {
            self.conn_nonce.load(Ordering::Acquire)
        };
        let Ok(sig_hex) = crate::audit_store::sign_collab_hello(kp, nonce, self.site, &author.display_name) else {
            return;
        };
        if let Some(ids) = &self.host_audit_identities {
            ids.lock().unwrap_or_else(|e| e.into_inner()).insert(self.site, author.clone());
        }
        let msg = Msg::AuditIdentity {
            site: self.site,
            name: author.display_name,
            os_user: author.os_user,
            machine: author.machine,
            pubkey_hex: author.pubkey_hex,
            sig_hex,
        };
        if let Ok(s) = serde_json::to_string(&msg) {
            let _ = self.cmd.send(Cmd::Broadcast(s));
        }
    }

    /// 访客对本轮自己所做变更的摘要进行 ECDSA P-256 联署并发送给宿主
    pub fn send_audit_attest(
        &self,
        doc_id: &str,
        base_seq: u64,
        changes_digest: &[u8; 32],
        kp: &sheetcore::audit::AuditKeyPair,
    ) {
        if self.hosting {
            return;
        }
        let Ok(sig_hex) = kp.sign_digest(changes_digest) else {
            return;
        };
        let msg = Msg::AuditAttest {
            site: self.site,
            doc_id: doc_id.to_string(),
            base_seq,
            changes_digest: sheetcore::audit::hex_encode(changes_digest),
            pubkey_hex: kp.pubkey_hex.clone(),
            sig_hex,
        };
        if let Ok(s) = serde_json::to_string(&msg) {
            let _ = self.cmd.send(Cmd::Broadcast(s));
        }
    }

    /// 宿主广播最新防篡改审计日志给全体在线成员（新入房成员亦自动补发）。
    /// 编码与序列化全部在单线程后台工作器中异步完成并自动去重/合并，绝不阻塞 UI 线程。
    pub fn broadcast_audit_sync(&self, log: &sheetcore::audit::AuditLog) {
        self.publish_audit_sync(log);
    }

    /// 宿主发布已签发的防篡改审计日志给全体在线成员（新入房成员亦自动补发）。
    pub(crate) fn publish_audit_sync(&self, log: &sheetcore::audit::AuditLog) {
        if !self.hosting {
            return;
        }
        let key = AuditSyncKey::from_log(log);
        if self.audit_sync_sender.is_duplicate(&key) {
            #[cfg(test)]
            self.audit_sync_sender
                .dedup_skips
                .fetch_add(1, Ordering::Relaxed);
            return;
        }
        self.audit_sync_sender.enqueue(
            key,
            Arc::new(log.clone()),
            self.host_audit_sync.clone(),
            self.host_roster.clone(),
            self.room_order.clone(),
            &self.cmd,
            &self.alive,
        );
    }

    /// 宿主以 `Arc<AuditLog>` 零拷贝发布最新防篡改审计日志（异步去重编码，O(1) 返回 UI 线程）。
    pub(crate) fn publish_audit_sync_arc(&self, log: Arc<sheetcore::audit::AuditLog>) {
        if !self.hosting {
            return;
        }
        let key = AuditSyncKey::from_log(&log);
        self.audit_sync_sender.enqueue(
            key,
            log,
            self.host_audit_sync.clone(),
            self.host_roster.clone(),
            self.room_order.clone(),
            &self.cmd,
            &self.alive,
        );
    }

    /// 在发起后台保存（拍摄 `Workbook` 快照）的同一时刻捕获权威房间水位 `(wm_seq, struct_rev)`，
    /// 杜绝写盘期间新编辑推进水位导致检查点超前；既可传给 `broadcast_saved_with_cursor`，也会自动暂存供同 `clock` 的 `broadcast_saved` 消费。
    #[allow(dead_code)]
    pub fn note_save_snapshot(&self, clock: u64) -> Option<(u64, usize)> {
        if !self.hosting {
            return None;
        }
        if let Some(wm) = &self.host_watermark {
            let mut w = lock_unpoison(wm);
            w.readback_gen = w.readback_gen.wrapping_add(1);
        }
        let cursor = self.current_watermark_cursor();
        *self.staged_save_cursor.lock().unwrap_or_else(|e| e.into_inner()) = Some((clock, cursor));
        cursor
    }

    /// 使用拍保存快照时刻捕获的 `(wm_seq, struct_rev)` 异步校验文件 `(len, modified)` 稳定后登记检查点并广播 `Saved`。
    #[allow(dead_code)]
    pub fn broadcast_saved_with_cursor(&self, clock: u64, cursor: Option<(u64, usize)>) {
        self.notify_saved_receipt_with_receipts(clock, cursor, None, None);
    }

    fn send_saved_receipt_impl(
        &self,
        clock: u64,
        cursor: Option<(u64, usize)>,
        explicit_cursor: bool,
        biff8: Option<sheetcore::sync::Biff8SaveReceipt>,
        ooxml_charts: Option<sheetcore::sync::OoxmlChartSaveReceipt>,
        digest: Option<String>,
        ooxml_revision: Option<sheetcore::sync::OoxmlSaveRevision>,
    ) {
        if !self.hosting {
            return;
        }
        let _order = self
            .room_order
            .as_ref()
            .map(|m| m.lock().unwrap_or_else(|e| e.into_inner()));
        {
            let mut staged = self.staged_save_cursor.lock().unwrap_or_else(|e| e.into_inner());
            if staged.is_some_and(|(c, _)| c <= clock) {
                *staged = None;
            }
        }
        let checkpoint_hash = biff8.as_ref().map(|r| hex::encode(r.new_source)).or_else(|| {
            digest.filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        });
        let mut readback_gen = None;
        if let Some(wm) = &self.host_watermark {
            let mut w = wm.lock().unwrap_or_else(|e| e.into_inner());
            w.save_gen = w.save_gen.saturating_add(1);
            w.bump_overlay_rev();
            w.clean_since_seed_or_save = true;
            w.readback_gen = w.readback_gen.wrapping_add(1);
            readback_gen = Some(w.readback_gen);
            if let (Some((saved_seq, saved_srev)), Some(mut hash)) = (cursor, checkpoint_hash) {
                let current_srev = || self.host_structs.as_ref().map_or(0, |h| lock_unpoison(h).len());
                if explicit_cursor || (w.seq == saved_seq && current_srev() == saved_srev) {
                    hash.make_ascii_lowercase();
                    w.record_checkpoint(hash, saved_seq, saved_srev);
                    readback_gen = None;
                }
            }
        }
        if let Some(generation) = readback_gen
            && let (Some((saved_seq, saved_srev)), Some(hp), Some(wm)) =
                (cursor, &self.host_file_path, &self.host_watermark)
            && let Some(path) = hp.lock().unwrap_or_else(|e| e.into_inner()).clone()
        {
            let wm_clone = wm.clone();
            let hs_clone = self.host_structs.clone();
            let alive = self.alive.clone();
            spawn_collecting_thread(move || {
                if !alive.load(Ordering::Acquire) {
                    return;
                }
                let Ok(md_before) = std::fs::metadata(&path) else {
                    return;
                };
                let expected_len = md_before.len();
                let Ok(mtime_before) = md_before.modified() else {
                    return;
                };
                if expected_len == 0 {
                    return;
                }
                let Ok(mut f) = std::fs::File::open(&path) else {
                    return;
                };
                let mut hasher = Sha256::new();
                let mut buf = vec![0u8; 256 * 1024];
                let mut total_read = 0u64;
                loop {
                    match std::io::Read::read(&mut f, &mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            total_read += n as u64;
                            hasher.update(&buf[..n]);
                        }
                        Err(_) => return,
                    }
                }
                drop(f);
                let Ok(md_after) = std::fs::metadata(&path) else {
                    return;
                };
                let Ok(mtime_after) = md_after.modified() else {
                    return;
                };
                // 仅当读盘前后文件大小与修改时间完全一致时才登记检查点，防止并发二次覆盖污染检查点环
                if total_read != expected_len
                    || md_after.len() != expected_len
                    || mtime_after != mtime_before
                    || !alive.load(Ordering::Acquire)
                {
                    return;
                }
                let hash = hex::encode(hasher.finalize());
                let cur_srev = hs_clone.as_ref().map_or(0, |h| h.lock().unwrap_or_else(|e| e.into_inner()).len());
                let mut wm_guard = wm_clone.lock().unwrap_or_else(|e| e.into_inner());
                if !explicit_cursor && (wm_guard.seq != saved_seq || cur_srev != saved_srev) {
                    return;
                }
                wm_guard.record_readback_checkpoint(generation, hash, saved_seq, saved_srev);
            });
        }
        // A save made while the workbook was behind cannot acknowledge
        // edits. Still forward physical file receipts when present so peers
        // can rebase BIFF8/OOXML metadata without clearing their edits. A
        // seeded workbook's clock starts at one.
        let clock = if explicit_cursor && cursor.is_none() {
            if biff8.is_none() && ooxml_charts.is_none() {
                return;
            }
            0
        } else {
            clock
        };
        let watermark_seq = cursor.map(|(seq, _)| seq);
        // Only the cursor captured with this save can bind its file revision.
        let ooxml_revision = ooxml_revision.filter(|_| {
            explicit_cursor && biff8.is_none() && watermark_seq.is_some_and(|wm| wm > 0)
        });
        let msg = Msg::Saved {
            site: self.site,
            clock,
            watermark_seq,
            biff8,
            ooxml_charts,
            ooxml_revision,
        };
        if let Some(roster) = &self.host_roster {
            queue_room_change(&self.cmd, roster, None, RoomChange::Message(msg));
        } else if let Ok(s) = serde_json::to_string(&msg) {
            let _ = self.cmd.send(Cmd::Broadcast(s));
        }
    }

    /// 宿主保存完成后的统一回执广播入口（按是否持有快照时刻游标自动分派，供活动与后台宿主复用）。
    #[allow(dead_code)]
    pub fn notify_saved_receipt(&self, clock: u64, cursor: Option<(u64, usize)>) {
        if cursor.is_some() {
            self.notify_saved_receipt_with_receipts(clock, cursor, None, None);
        } else {
            self.send_saved_receipt_auto(clock, None, None);
        }
    }

    /// 宿主保存完成后的统一回执广播入口（支持随附 BIFF8 `.xls` 新摘要与已落盘整行记录）。
    #[allow(dead_code)]
    pub fn notify_saved_receipt_with_biff8(
        &self,
        clock: u64,
        cursor: Option<(u64, usize)>,
        biff8: Option<sheetcore::sync::Biff8SaveReceipt>,
    ) {
        self.notify_saved_receipt_with_receipts(clock, cursor, biff8, None);
    }

    /// 宿主保存完成后的统一回执广播入口（支持随附 BIFF8 `.xls` 回执与 OOXML 图表部件分配回执）。
    pub fn notify_saved_receipt_with_receipts(
        &self,
        clock: u64,
        cursor: Option<(u64, usize)>,
        biff8: Option<sheetcore::sync::Biff8SaveReceipt>,
        ooxml_charts: Option<sheetcore::sync::OoxmlChartSaveReceipt>,
    ) {
        self.notify_saved_receipt_with_digest(clock, cursor, biff8, ooxml_charts, None, None);
    }

    /// digest 仅可来自本次成功写盘的整文件 SHA-256（十六进制），仅用于宿主本地检查点。
    /// BIFF8 优先使用自身回执。无可用摘要时沿用异步读盘校验。
    pub fn notify_saved_receipt_with_digest(
        &self,
        clock: u64,
        cursor: Option<(u64, usize)>,
        biff8: Option<sheetcore::sync::Biff8SaveReceipt>,
        ooxml_charts: Option<sheetcore::sync::OoxmlChartSaveReceipt>,
        digest: Option<String>,
        ooxml_revision: Option<sheetcore::sync::OoxmlSaveRevision>,
    ) {
        // A missing cursor here was captured before the disk write. Do not
        // infer one from a queue that may have drained during the save.
        self.send_saved_receipt_impl(clock, cursor, true, biff8, ooxml_charts, digest, ooxml_revision);
    }

    pub fn broadcast_saved(&self, clock: u64) {
        self.send_saved_receipt_auto(clock, None, None);
    }

    fn send_saved_receipt_auto(
        &self,
        clock: u64,
        biff8: Option<sheetcore::sync::Biff8SaveReceipt>,
        ooxml_charts: Option<sheetcore::sync::OoxmlChartSaveReceipt>,
    ) {
        if !self.hosting {
            return;
        }
        let staged = {
            let mut guard = self.staged_save_cursor.lock().unwrap_or_else(|e| e.into_inner());
            if guard.is_some_and(|(c, _)| c == clock) {
                guard.take().map(|(_, cursor)| cursor)
            } else {
                None
            }
        };
        if let Some(cur) = staged {
            self.send_saved_receipt_impl(clock, cur, true, biff8, ooxml_charts, None, None);
            return;
        }
        let cursor = {
            let _order = self.room_order.as_ref().map(|m| m.lock().unwrap_or_else(|e| e.into_inner()));
            if self.has_pending_host_writes() {
                return;
            }
            let max_clk = self
                .host_max_clock
                .as_ref()
                .map_or(0, |c| c.load(Ordering::Acquire));
            let Some(wm) = &self.host_watermark else { return };
            let wm_seq = wm.lock().unwrap_or_else(|e| e.into_inner()).seq;
            let srev = self
                .host_structs
                .as_ref()
                .map_or(0, |h| h.lock().unwrap_or_else(|e| e.into_inner()).len());
            // 未显式调 `note_save_snapshot` 时，仅在写盘期间逻辑时钟与房间水位均未越过快照时刻 `clock` 时才登记检查点
            (max_clk <= clock && wm_seq <= clock.max(1)).then_some((wm_seq, srev))
        };
        self.send_saved_receipt_impl(clock, cursor, false, biff8, ooxml_charts, None, None);
    }

    /// 广播格式变更（自动启用调色板字典编码，消除数十万格重复序列化 `CellStyle`）
    pub fn broadcast_style(&self, sheet: usize, items: Vec<(u32, u32, sheetcore::style::CellStyle)>) {
        let _order = self.room_order.as_ref().map(|m| m.lock().unwrap_or_else(|e| e.into_inner()));
        if items.is_empty() {
            return;
        }
        let keys: Vec<(u32, u32)> = items.iter().map(|(r, c, _)| (*r, *c)).collect();
        if let Some((holder, holder_name, row, col)) = self.host_lock_conflict_cells(sheet, &keys) {
            let axis_snap = self
                .host_watermark
                .as_ref()
                .map(|wm| wm.lock().unwrap_or_else(|e| e.into_inner()).axis_styles_snapshot());
            let revert_styles = if let Some(st) = &self.host_styles {
                keys.iter()
                    .map(|(r, c)| {
                        (
                            *r,
                            *c,
                            latest_cell_style(
                                self.host_baseline.as_ref(),
                                axis_snap.as_ref(),
                                st,
                                self.delta_styles.as_ref(),
                                sheet,
                                *r,
                                *c,
                            ),
                        )
                    })
                    .collect()
            } else {
                Vec::new()
            };
            self.write_deny_count.fetch_add(1, Ordering::AcqRel);
            let _ = self.evt_tx.send(NetEvent::WriteRejected {
                holder,
                holder_name,
                sheet,
                row,
                col,
                revert_ops: Vec::new(),
                revert_styles,
                revert_axis_styles: None,
                revert_merge: None,
            });
            return;
        }
        self.send_cell_styles_under_order(sheet, items);
    }

    fn send_cell_styles_under_order(&self, sheet: usize, items: Vec<(u32, u32, sheetcore::style::CellStyle)>) {
        if let (Some(state), Some(delta)) = (&self.host_styles, &self.delta_styles) {
            update_host_styles(state, delta, sheet, &items);
        }
        if self.hosting {
            let own = items.iter().map(|(r,c,s)| (sheet,*r,*c,s.clone())).collect();
            let _ = self.evt_tx.send(NetEvent::ConfirmedStyles(own));
        }
        let use_palette = self.hosting || self.palette_styles_cap.load(Ordering::Acquire);
        if let Some(roster) = &self.host_roster {
            let wm_seq = self
                .host_watermark
                .as_ref()
                .map(|wm| wm.lock().unwrap_or_else(|e| e.into_inner()).record_styles(sheet, &items));
            let struct_rev = self
                .host_structs
                .as_ref()
                .map_or(0, |h| h.lock().unwrap_or_else(|e| e.into_inner()).len());
            let msg = if use_palette && items.len() > 1 {
                let (palette, encoded) = sheetcore::sync::encode_style_palette(&items);
                Msg::StylePaletteOp {
                    site: self.site,
                    sheet,
                    ts: 0,
                    palette,
                    items: encoded,
                }
            } else {
                Msg::StyleOp {
                    site: self.site,
                    sheet,
                    ts: 0,
                    items,
                }
            };
            queue_room_change(&self.cmd, roster, None, RoomChange::Message(msg));
            if let Some(seq) = wm_seq {
                emit_room_watermark(&self.cmd, roster, seq, struct_rev);
            }
        } else {
            let msg = if use_palette && items.len() > 1 {
                let (palette, encoded) = sheetcore::sync::encode_style_palette(&items);
                Msg::StylePaletteOp {
                    site: self.site,
                    sheet,
                    ts: 0,
                    palette,
                    items: encoded,
                }
            } else {
                Msg::StyleOp {
                    site: self.site,
                    sheet,
                    ts: 0,
                    items,
                }
            };
            self.note_local_watermark_edit();
            let _ = self.cmd.send(Cmd::Style(msg));
        }
    }

    /// 广播整行 / 整列默认样式变更
    pub fn broadcast_axis_styles(&self, sheet: usize, patch: AxisStylePatch) {
        self.broadcast_local_axis_styles(sheet, patch, std::iter::empty());
    }

    pub(super) fn broadcast_local_axis_styles(&self, sheet: usize, patch: AxisStylePatch,
        cells: impl Iterator<Item = (u32, u32, sheetcore::style::CellStyle)>) -> bool {
        if patch.is_empty() {
            return true;
        }
        let _order = self.room_order.as_ref().map(|m| m.lock().unwrap_or_else(|e| e.into_inner()));
        if let Some(locks) = &self.host_locks {
            self.expire_host_locks();
            let now = self.host_now_ms();
            let lt = locks.lock().unwrap_or_else(|e| e.into_inner());
            let conflict = lt.iter().find_map(|((sh, r, c), h)| {
                if sh != sheet || h.site == self.site || now.saturating_sub(h.at_ms) >= lt.ttl_ms {
                    return None;
                }
                let hit_row = patch.rows.iter().any(|(pr, _)| *pr == r);
                let hit_col = patch.cols.iter().any(|(pc, _)| *pc == c);
                (hit_row || hit_col).then(|| (h.site, h.name.clone(), r, c))
            });
            if let Some((holder, holder_name, row, col)) = conflict {
                drop(lt);
                let revert_axis_styles = self.host_watermark.as_ref().map(|wm| {
                    wm.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .authoritative_axis_revert(sheet, &patch)
                });
                let _ = self.evt_tx.send(NetEvent::WriteRejected {
                    holder,
                    holder_name,
                    sheet,
                    row,
                    col,
                    revert_ops: Vec::new(),
                    revert_styles: Vec::new(),
                    revert_axis_styles,
                    revert_merge: None,
                });
                return false;
            }
        }
        self.send_axis_styles_under_order(sheet, patch);
        if self.hosting {
            self.send_axis_intersections_under_order(sheet, cells);
        }
        true
    }

    fn send_axis_intersections_under_order(&self, sheet: usize,
        mut cells: impl Iterator<Item = (u32, u32, sheetcore::style::CellStyle)>) {
        loop {
            let batch: Vec<_> = cells.by_ref().take(sheetcore::sync::STYLE_PALETTE_CHUNK_ITEMS).collect();
            if batch.is_empty() {
                break;
            }
            self.send_cell_styles_under_order(sheet, batch);
        }
    }

    /// The host already checked leases for the incoming guest operation. Publish
    /// its authoritative protection corrections together in that room's order.
    pub(super) fn broadcast_protected_axis_corrections(
        &self,
        sheet: usize,
        axes: AxisStylePatch,
        cells: impl Iterator<Item = (u32, u32, sheetcore::style::CellStyle)>,
        rejected_site: Option<u32>,
    ) {
        if !self.hosting {
            return;
        }
        let _order = self.room_order.as_ref().map(|m| m.lock().unwrap_or_else(|e| e.into_inner()));
        if !axes.is_empty() {
            self.send_axis_styles_under_order(sheet, axes);
        }
        self.send_axis_intersections_under_order(sheet, cells);
        if let Some(site) = rejected_site {
            let msg = Msg::WriteDeny {
                holder: 0, holder_name: crate::protected_axis::LIMIT_MESSAGE.into(),
                sheet, row: 0, col: 0, revert_ops: Vec::new(), revert_styles: Vec::new(),
                revert_axis_styles: None, revert_merge: None,
            };
            if let Ok(line) = serde_json::to_string(&msg) {
                let _ = self.cmd.send(Cmd::SendTo(site, line));
            }
        }
    }

    fn send_axis_styles_under_order(&self, sheet: usize, patch: AxisStylePatch) {
        let msg = Msg::AxisStyleOp {
            site: self.site,
            sheet,
            ts: 0,
            patch: patch.clone(),
        };
        if let Some(roster) = &self.host_roster {
            let wm_seq = self
                .host_watermark
                .as_ref()
                .map(|wm| wm.lock().unwrap_or_else(|e| e.into_inner()).record_axis(sheet, &patch));
            let struct_rev = self
                .host_structs
                .as_ref()
                .map_or(0, |h| h.lock().unwrap_or_else(|e| e.into_inner()).len());
            queue_room_change(&self.cmd, roster, None, RoomChange::Message(msg));
            if let Some(seq) = wm_seq {
                emit_room_watermark(&self.cmd, roster, seq, struct_rev);
            }
        } else {
            self.note_local_watermark_edit();
            let _ = self.cmd.send(Cmd::Style(msg));
        }
    }

    /// 广播合并/取消合并
    pub fn broadcast_merge(&self, sheet: usize, rect: (u32, u32, u32, u32), on: bool) {
        let _order = self.room_order.as_ref().map(|m| m.lock().unwrap_or_else(|e| e.into_inner()));
        if let Some((holder, holder_name, row, col)) = self.host_lock_conflict_rect(sheet, rect) {
            self.write_deny_count.fetch_add(1, Ordering::AcqRel);
            let _ = self.evt_tx.send(NetEvent::WriteRejected {
                holder,
                holder_name,
                sheet,
                row,
                col,
                revert_ops: Vec::new(),
                revert_styles: Vec::new(),
                revert_axis_styles: None,
                revert_merge: Some((rect.0, rect.1, rect.2, rect.3, !on)),
            });
            return;
        }
        if let Some(dm) = &self.delta_merges {
            let evicted = push_bounded_delta_merge(
                &mut dm.lock().unwrap_or_else(|e| e.into_inner()),
                (sheet, rect.0, rect.1, rect.2, rect.3, on),
            );
            if evicted && let Some(bh) = &self.host_base_hash {
                bh.lock().unwrap_or_else(|e| e.into_inner()).clear();
            }
        }
        let msg = Msg::MergeOp {
            site: self.site,
            sheet,
            ts: 0,
            r1: rect.0,
            c1: rect.1,
            r2: rect.2,
            c2: rect.3,
            on,
        };
        if let Some(roster) = &self.host_roster {
            let wm_seq = self
                .host_watermark
                .as_ref()
                .map(|wm| wm.lock().unwrap_or_else(|e| e.into_inner()).record_merge(sheet, rect, on));
            let struct_rev = self
                .host_structs
                .as_ref()
                .map_or(0, |h| h.lock().unwrap_or_else(|e| e.into_inner()).len());
            queue_room_change(&self.cmd, roster, None, RoomChange::Message(msg));
            if let Some(seq) = wm_seq {
                emit_room_watermark(&self.cmd, roster, seq, struct_rev);
            }
        } else {
            self.note_local_watermark_edit();
            let _ = self.cmd.send(Cmd::BroadcastMsg(msg));
        }
    }

    /// Full and delta introductions both carry the current table state in the
    /// overlay. Keeping filter events out of the generic metadata log also keeps
    /// clients predating this message variant able to decode the whole snapshot.
    pub(crate) fn publish_table_filter(
        &self,
        sheet: usize,
        author: Option<(u32, u64, usize)>,
        kind: Option<sheetcore::sync::SheetMetaKind>,
        accepted: bool,
    ) -> bool {
        let Some(host) = self.shift_host.as_ref() else { return false };
        let _order = lock_unpoison(&host.order);
        let revision = lock_unpoison(&host.structs).len();
        let roster = lock_unpoison(&host.roster);
        if let Some((site, conn, expected_rev)) = author {
            if !roster.peer_has_cap(site, conn, |c| c.supports_table_filter_bundle()) {
                return false;
            }
            let Some(peer) = roster.sender_of(site) else { return false };
            if revision != expected_rev || host.needs_ack(site, conn) || kind.is_none() {
                let _ = self.cmd.send(Cmd::Deliver(vec![peer], RoomChange::Message(Msg::CellShiftResync)));
                return false;
            }
            if !accepted {
                // The author reserved a save watermark for this edit. A correction
                // settles that reservation even though the table itself did not change.
                drop(roster);
                let Some(kind) = kind else { return false };
                let seq = lock_unpoison(&host.wm).bump();
                let msg = Msg::SheetMetaOp { site: 0, sheet, ts: 0, kind };
                let _ = self.cmd.send(Cmd::Deliver(vec![peer], RoomChange::Message(msg)));
                emit_room_watermark(&self.cmd, &host.roster, seq, revision);
                return false;
            }
        }
        let Some(kind) = kind else { return false };
        let site = author.map_or(self.site, |(site, ..)| site);
        let peers: Vec<_> = roster.peers.iter().filter_map(|(&id, (conn, tx, _))| {
            (id != site && roster.peer_has_cap(id, *conn, |c| c.supports_table_filter_bundle())).then(|| tx.clone())
        }).collect();
        drop(roster);
        let seq = lock_unpoison(&host.wm).bump();
        if !peers.is_empty() {
            let msg = Msg::SheetMetaOp { site, sheet, ts: 0, kind };
            let _ = self.cmd.send(Cmd::Deliver(peers, RoomChange::Message(msg)));
        }
        emit_room_watermark(&self.cmd, &host.roster, seq, revision);
        true
    }

    /// Host publication path for Gen 6 worksheet AutoFilter & in-place Advanced Filter.
    /// Keeps frames out of the generic metadata log and gates online rooms against Gen 5 peers.
    pub(crate) fn publish_sheet_filter(
        &self,
        sheet: usize,
        author: Option<(u32, u64, usize)>,
        kind: Option<sheetcore::sync::SheetMetaKind>,
        accepted: bool,
    ) -> bool {
        let Some(host) = self.shift_host.as_ref() else { return false };
        let _order = lock_unpoison(&host.order);
        let revision = lock_unpoison(&host.structs).len();
        let roster = lock_unpoison(&host.roster);
        if let Some((site, conn, expected_rev)) = author {
            if !roster.peer_has_cap(site, conn, |c| c.supports_sheet_filter_sync()) {
                return false;
            }
            let Some(peer) = roster.sender_of(site) else { return false };
            if revision != expected_rev || host.needs_ack(site, conn) || kind.is_none() {
                let _ = self.cmd.send(Cmd::Deliver(vec![peer], RoomChange::Message(Msg::CellShiftResync)));
                return false;
            }
            if !accepted {
                drop(roster);
                let Some(kind) = kind else { return false };
                let seq = lock_unpoison(&host.wm).bump();
                let msg = Msg::SheetMetaOp { site: 0, sheet, ts: 0, kind };
                let _ = self.cmd.send(Cmd::Deliver(vec![peer], RoomChange::Message(msg)));
                emit_room_watermark(&self.cmd, &host.roster, seq, revision);
                return false;
            }
            if !roster.all_peers_have_cap(|c| c.supports_sheet_filter_sync()) {
                let _ = self.cmd.send(Cmd::Deliver(vec![peer], RoomChange::Message(Msg::CellShiftResync)));
                return false;
            }
        } else if !roster.all_peers_have_cap(|c| c.supports_sheet_filter_sync()) {
            return false;
        }
        let Some(kind) = kind else { return false };
        let site = author.map_or(self.site, |(site, ..)| site);
        let peers: Vec<_> = roster.peers.iter().filter_map(|(&id, (conn, tx, _))| {
            (id != site && roster.peer_has_cap(id, *conn, |c| c.supports_sheet_filter_sync())).then(|| tx.clone())
        }).collect();
        drop(roster);
        host.note_sheet_filter_sync();
        let seq = lock_unpoison(&host.wm).bump();
        if !peers.is_empty() {
            let msg = Msg::SheetMetaOp { site, sheet, ts: 0, kind };
            let _ = self.cmd.send(Cmd::Deliver(peers, RoomChange::Message(msg)));
        }
        emit_room_watermark(&self.cmd, &host.roster, seq, revision);
        true
    }

    /// Host publication path for Gen 6 peer-equality metadata (`PageSetup`, `Outline`,
    /// `Sparklines`, `TabColor`, `Scenarios`, `IgnoredErrors`, `SheetView`,
    /// `SheetProtection`, `WorkbookProtection`, `ClearOpenPassword`, `CalcSettings`).
    /// Keeps frames out of the generic metadata log and gates online rooms against Gen 5 peers.
    pub(crate) fn publish_peer_eq_meta(
        &self,
        sheet: usize,
        author: Option<(u32, u64, usize)>,
        kind: Option<sheetcore::sync::SheetMetaKind>,
        accepted: bool,
        include_sender: bool,
    ) -> bool {
        let Some(host) = self.shift_host.as_ref() else { return false };
        let _order = lock_unpoison(&host.order);
        let revision = lock_unpoison(&host.structs).len();
        let roster = lock_unpoison(&host.roster);
        if let Some((site, conn, expected_rev)) = author {
            if !roster.peer_has_cap(site, conn, |c| c.supports_peer_eq_meta()) {
                return false;
            }
            let Some(peer) = roster.sender_of(site) else { return false };
            if revision != expected_rev || host.needs_ack(site, conn) {
                let _ = self.cmd.send(Cmd::Deliver(vec![peer], RoomChange::Message(Msg::CellShiftResync)));
                return false;
            }
            if !accepted {
                drop(roster);
                let seq = lock_unpoison(&host.wm).bump();
                if let Some(kind) = kind {
                    let msg = Msg::SheetMetaOp { site: 0, sheet, ts: 0, kind: kind.redacted() };
                    let _ = self.cmd.send(Cmd::Deliver(vec![peer], RoomChange::Message(msg)));
                } else {
                    let _ = self.cmd.send(Cmd::Deliver(vec![peer], RoomChange::Message(Msg::CellShiftResync)));
                }
                emit_room_watermark(&self.cmd, &host.roster, seq, revision);
                return false;
            }
            if !roster.all_peers_have_cap(|c| c.supports_peer_eq_meta()) {
                drop(roster);
                let seq = lock_unpoison(&host.wm).bump();
                let _ = self.cmd.send(Cmd::Deliver(vec![peer], RoomChange::Message(Msg::CellShiftResync)));
                emit_room_watermark(&self.cmd, &host.roster, seq, revision);
                return false;
            }
        } else if !roster.all_peers_have_cap(|c| c.supports_peer_eq_meta()) {
            return false;
        }
        let Some(kind) = kind else { return false };
        let site = author.map_or(self.site, |(site, ..)| site);
        let peers: Vec<_> = roster.peers.iter().filter_map(|(&id, (conn, tx, _))| {
            ((include_sender || id != site)
                && roster.peer_has_cap(id, *conn, |c| c.supports_peer_eq_meta()))
                .then(|| tx.clone())
        }).collect();
        drop(roster);
        host.note_peer_eq_meta_sync();
        let seq = lock_unpoison(&host.wm).bump();
        if !peers.is_empty() {
            let msg = Msg::SheetMetaOp { site, sheet, ts: 0, kind: kind.redacted() };
            let _ = self.cmd.send(Cmd::Deliver(peers, RoomChange::Message(msg)));
        }
        emit_room_watermark(&self.cmd, &host.roster, seq, revision);
        true
    }

    /// 广播工作表高频非单元格元数据变更（列宽/行高/隐藏/冻结/批注/超链接/筛选/工作表标签）。
    /// 返回 `true` 表示载荷合法并已提交发送队列；超限或非法载荷返回 `false`（调用方不得误标为已同步）。
    pub fn broadcast_sheet_meta(&self, sheet: usize, kind: sheetcore::sync::SheetMetaKind) -> bool {
        if !self.hosting && matches!(kind, sheetcore::sync::SheetMetaKind::SheetTab(_)) {
            return false;
        }
        if matches!(kind, sheetcore::sync::SheetMetaKind::TableFilter { .. }) {
            if !self.supports_table_filters() || !self.is_live() || !kind.valid(sheet)
                || !serde_json::to_vec(&kind).is_ok_and(|bytes| bytes.len() < MAX_PLAIN_LINE - 1024)
            {
                return false;
            }
            if self.hosting {
                return self.publish_table_filter(sheet, None, Some(kind), true);
            }
        }
        if matches!(kind, sheetcore::sync::SheetMetaKind::SheetFilter { .. }) {
            if !self.supports_sheet_filter_sync() || !self.is_live() || !kind.valid(sheet)
                || !serde_json::to_vec(&kind).is_ok_and(|bytes| bytes.len() < MAX_PLAIN_LINE - 1024)
            {
                return false;
            }
            if self.hosting {
                return self.publish_sheet_filter(sheet, None, Some(kind), true);
            }
        }
        if kind.is_peer_eq_meta() {
            if !self.supports_peer_eq_meta() || !self.is_live() || !kind.valid(sheet)
                || !serde_json::to_vec(&kind).is_ok_and(|bytes| bytes.len() < MAX_PLAIN_LINE - 1024)
            {
                return false;
            }
            if self.hosting {
                return self.publish_peer_eq_meta(sheet, None, Some(kind.redacted()), true, false);
            }
            let msg = Msg::SheetMetaOp { site: self.site, sheet, ts: 0, kind };
            let Ok(line) = serde_json::to_string(&msg) else { return false };
            if line.len() > MAX_PLAIN_LINE { return false; }
            self.note_local_watermark_edit();
            return self.cmd.send(Cmd::Broadcast(line)).is_ok();
        }
        if matches!(kind, sheetcore::sync::SheetMetaKind::ThreadChange { .. }) && !self.supports_thread_changes() {
            let _ = self.evt_tx.send(NetEvent::Error("请先升级协作宿主，当前操作包含需保护的批注会话更改".into()));
            return false;
        }
        if !kind.valid(sheet) {
            // Some callers commit a mixed undo step locally before queuing its metadata.
            // Restore the rejected cell and surface the failure just as for a host-side conflict.
            if let sheetcore::sync::SheetMetaKind::ThreadChange { row, col, before, before_note, .. } = kind {
                let correction = sheetcore::sync::SheetMetaKind::ThreadChange {
                    row, col, before: None, after: before, before_note: None, legacy_note: before_note,
                };
                let _ = self.evt_tx.send(NetEvent::SheetMeta { site: 0, sheet, kind: correction, snapshot: false });
                let _ = self.evt_tx.send(NetEvent::Error("批注会话超出协作同步上限，已保留原批注".into()));
            }
            return false;
        }
        if !self.alive.load(Ordering::Acquire) { return false; }
        let _order = self.room_order.as_ref().map(|m| m.lock().unwrap_or_else(|e| e.into_inner()));
        let (kind, echo_host_ui) = if let Some(threads) = &self.host_threads {
            match apply_host_thread_meta(threads, sheet, kind, false) {
                Ok(pair) => pair,
                Err(auth_kind) => {
                    let _ = self.evt_tx.send(NetEvent::SheetMeta {
                        site: 0,
                        sheet,
                        kind: auth_kind,
                        snapshot: false,
                    });
                    return false;
                }
            }
        } else {
            (kind, false)
        };
        if let Some(roster) = &self.host_roster {
            let struct_rev = self.host_structs.as_ref().map_or(0, |h| h.lock().unwrap_or_else(|e| e.into_inner()).len());
            let mut wm_seq = None;
            for kind in comment_frames(kind) {
                if let Some(log) = &self.host_meta_log {
                    let mut g = log.lock().unwrap_or_else(|e| e.into_inner());
                    push_bounded_meta_log(&mut g, sheet, kind.clone());
                }
                wm_seq = self.host_watermark.as_ref()
                    .map(|wm| wm.lock().unwrap_or_else(|e| e.into_inner()).record_sheet_meta(sheet, kind.clone()));
                let msg = Msg::SheetMetaOp { site: self.site, sheet, ts: 0, kind: kind.clone() };
                queue_room_change(&self.cmd, roster, None, RoomChange::Message(msg));
                if echo_host_ui {
                    let _ = self.evt_tx.send(NetEvent::SheetMeta { site: self.site, sheet, kind, snapshot: false });
                }
            }
            if let Some(seq) = wm_seq { emit_room_watermark(&self.cmd, roster, seq, struct_rev); }
            true
        } else {
            let msg = Msg::SheetMetaOp { site: self.site, sheet, ts: 0, kind };
            let Ok(line) = serde_json::to_string(&msg) else { return false };
            if line.len() > MAX_PLAIN_LINE { return false; }
            self.note_local_watermark_edit();
            self.cmd.send(Cmd::Broadcast(line)).is_ok()
        }
    }

    /// 广播结构性改动（宿主顺手把本地快照日志、租约与光标也搬家）
    pub fn broadcast_structural(&self, sheet: usize, op: &sheetcore::structural::Structural) -> Result<(), String> {
        let message = Msg::Structural { site: self.site, sheet, op: op.clone() };
        if !message.is_within_limits() { return Err("插删区域超出工作表范围".into()); }
        let generation = self.connection_generation.load(Ordering::Acquire);
        let _order = self.room_order.as_ref().map(|m| m.lock().unwrap_or_else(|e| e.into_inner()));
        if let Some(history) = &self.host_structs {
            let history = history.lock().unwrap_or_else(|e| e.into_inner());
            let progress = self.structure_seen.lock().unwrap_or_else(|e| e.into_inner());
            if history.since_iter(progress.seen).is_none_or(|later| {
                later.enumerate().any(|(i, (s, _))| {
                    *s == sheet && !progress.applied_out_of_order.contains(&(progress.seen + i))
                })
            }) {
                return Err("正在同步工作表结构，请稍后重新执行插删操作".into());
            }
        }
        if let Some((_, name, row, col)) = self.host_lock_conflict_structural(sheet, op) {
            return Err(format!("{name} 正在编辑 {}，请待其完成后再{}", sheetcore::model::cell_name(row, col), op.label()));
        }
        if !self.alive.load(Ordering::SeqCst) || !self.is_live() {
            return Err("协作连接已断开，结构修改尚未执行".into());
        }
        if !self.hosting {
            if !self.structural_ack.load(Ordering::Acquire) {
                return Err("当前宿主版本无法确认插删操作，请由宿主执行或升级宿主".into());
            }
            if self.pending_structure.swap(true, Ordering::AcqRel) {
                return Err("正在等待宿主确认上一项插删操作".into());
            }
            let msg = Msg::StructuralRequest { site: self.site, sheet, revision: self.structure_seen(), op: op.clone() };
            if self.cmd.send(Cmd::GuestStructure(generation,msg)).is_ok() {
                return Ok(());
            }
            self.finish_structure();
            return Err("协作连接已断开，结构修改尚未执行".into());
        }
        if let (
            Some(baseline),
            Some(state),
            Some(styles),
            Some(merges),
            Some(threads),
            Some(wm),
        ) = (
            &self.host_baseline,
            &self.state,
            &self.host_styles,
            &self.delta_merges,
            &self.host_threads,
            &self.host_watermark,
        ) && let Some(reason) =
            host_structural_tail_overflow(baseline, state, styles, merges, threads, wm, sheet, op)
        {
            return Err(reason);
        }
        let queued = queue_room_change(&self.cmd,self.host_roster.as_ref().unwrap(),None,RoomChange::Message(message));
        if !queued { return Err("协作发送队列已关闭，结构修改尚未执行".into()); }
        if let (
            Some(baseline),
            Some(fk),
            Some(state),
            Some(delta_ops),
            Some(bh),
            Some(st),
            Some(ds),
            Some(locks),
            Some(cursors),
        ) = (
            &self.host_baseline,
            &self.formula_keys,
            &self.state,
            &self.delta_ops,
            &self.host_base_hash,
            &self.host_styles,
            &self.delta_styles,
            &self.host_locks,
            &self.host_cursors,
        ) {
            shift_state(
                baseline,
                fk,
                state,
                delta_ops,
                bh,
                st,
                ds,
                locks,
                cursors,
                &self.sheet_names.lock().unwrap_or_else(|e| e.into_inner()),
                sheet,
                op,
            );
        }
        if let Some(dm) = &self.delta_merges {
            shift_delta_merges(dm, sheet, op);
        }
        if let Some(ht) = &self.host_threads {
            shift_host_threads(ht, sheet, op);
        }
        let mut struct_rev = 0usize;
        if let Some(h) = &self.host_structs {
            let mut history = h.lock().unwrap_or_else(|e| e.into_inner());
            let index = history.len();
            history.push((sheet, op.clone()));
            struct_rev = history.len();
            let mut progress = self.structure_seen.lock().unwrap_or_else(|e| e.into_inner());
            progress.applied_out_of_order.insert(index);
            progress.consume(0);
        }
        if let (Some(wm), Some(roster)) = (&self.host_watermark, &self.host_roster) {
            let seq = wm.lock().unwrap_or_else(|e| e.into_inner()).shift_structural(sheet, op);
            emit_room_watermark(&self.cmd, roster, seq, struct_rev);
        }
        Ok(())
    }

    pub fn broadcast_cursor(&self, mut cur: Cursor) {
        cur.site = self.site;
        cur.color = (self.site % 7) as u8;
        if let Some(roster) = &self.host_roster {
            let (auth_name, _) = lock_unpoison(roster).cursor_route(self.site);
            cur.name = auth_name.to_string();
            if let Some(hc) = &self.host_cursors {
                hc.lock().unwrap_or_else(|e| e.into_inner()).insert(cur.site, cur.clone());
            }
            let roster = Arc::clone(roster);
            let host_site = self.site;
            self.cursor_throttle.send_throttled_with(cur, &self.alive, move |latest| {
                let (_, peers_snap) = lock_unpoison(&roster).cursor_route(host_site);
                deliver_cursor_to_peers(host_site, &latest, &peers_snap);
                true
            });
            return;
        }
        if let Some(hc) = &self.host_cursors {
            hc.lock().unwrap_or_else(|e| e.into_inner()).insert(cur.site, cur.clone());
        }
        self.cursor_throttle
            .send_throttled(cur, &self.cmd, &self.alive);
    }

    /// 在线改显示名：客户端发给宿主，宿主做房间内唯一性消歧后转发给其他客户端；
    /// 本机也收一条事件让成员列表立刻更新。协议不改变 site，已有连接不需要重连。
    pub fn rename(&self, name: &str) {
        let canonical = if let Some(roster) = &self.host_roster {
            roster.lock().unwrap_or_else(|e| e.into_inner()).rename_member(self.site, name)
        } else {
            clean_member_name(name, self.site)
        };
        if let Some(locks) = &self.host_locks {
            locks.lock().unwrap_or_else(|e| e.into_inner()).rename_site(self.site, &canonical);
        }
        if let Some(hc) = &self.host_cursors {
            if let Some(cur) = hc.lock().unwrap_or_else(|e| e.into_inner()).get_mut(&self.site) {
                cur.name = canonical.clone();
            }
        }
        self.cursor_throttle.rename_pending(&canonical);
        let msg = Msg::Rename { site: self.site, name: canonical.clone() };
        if let Ok(s) = serde_json::to_string(&msg) {
            let _ = self.cmd.send(Cmd::Broadcast(s));
        }
        let _ = self.evt_tx.send(NetEvent::PeerRenamed(self.site, canonical));
    }

    /// 向房间成员宣告本机持有经过官方数字签名的版本（若本机为正式签名包；后台异步预热缓存绝不阻塞 UI 主线程）
    pub fn announce_local_signed_update(&self) {
        if let Ok(g) = self.update_seed_override.lock() {
            if let Some((_, manifest)) = g.as_ref() {
                self.announce_update(manifest);
                return;
            }
        }
        let my_site = self.site;
        let cmd = self.cmd.clone();
        let alive = self.alive.clone();
        crate::update::warm_local_signed_bundle_async(move |bundle| {
            if !alive.load(Ordering::Acquire) {
                return;
            }
            let Some((_, manifest)) = bundle else {
                return;
            };
            if !crate::update::verify_manifest_sig(&manifest) {
                return;
            }
            let msg = Msg::UpdateAnnounce {
                site: my_site,
                version: manifest.version,
                size: manifest.size,
                sha256: manifest.sha256,
                sig: manifest.sig,
                notes: manifest.notes,
            };
            if let Ok(s) = serde_json::to_string(&msg) {
                let _ = cmd.send(Cmd::Broadcast(s));
            }
        });
    }

    /// 向指定新加入成员单播本机的签名版本宣告（宿主在新成员入房后调用；后台异步预热缓存绝不阻塞 UI 主线程）
    pub fn announce_local_signed_update_to(&self, target_site: u32) {
        if let Ok(g) = self.update_seed_override.lock() {
            if let Some((_, manifest)) = g.clone() {
                let msg = Msg::UpdateAnnounce {
                    site: self.site,
                    version: manifest.version,
                    size: manifest.size,
                    sha256: manifest.sha256,
                    sig: manifest.sig,
                    notes: manifest.notes,
                };
                if let Ok(s) = serde_json::to_string(&msg) {
                    let _ = self.cmd.send(Cmd::SendTo(target_site, s));
                }
                return;
            }
        }
        let my_site = self.site;
        let cmd = self.cmd.clone();
        let alive = self.alive.clone();
        crate::update::warm_local_signed_bundle_async(move |bundle| {
            if !alive.load(Ordering::Acquire) {
                return;
            }
            let Some((_, manifest)) = bundle else {
                return;
            };
            let msg = Msg::UpdateAnnounce {
                site: my_site,
                version: manifest.version,
                size: manifest.size,
                sha256: manifest.sha256,
                sig: manifest.sig,
                notes: manifest.notes,
            };
            if let Ok(s) = serde_json::to_string(&msg) {
                let _ = cmd.send(Cmd::SendTo(target_site, s));
            }
        });
    }

    pub fn announce_update(&self, manifest: &crate::update::SignedManifest) {
        if !crate::update::verify_manifest_sig(manifest) {
            return;
        }
        let msg = Msg::UpdateAnnounce {
            site: self.site,
            version: manifest.version.clone(),
            size: manifest.size,
            sha256: manifest.sha256.clone(),
            sig: manifest.sig.clone(),
            notes: manifest.notes.clone(),
        };
        if let Ok(s) = serde_json::to_string(&msg) {
            let _ = self.cmd.send(Cmd::Broadcast(s));
        }
    }

    /// 向房间中持有新版签名包的成员发起拉取请求（无需对方额外监听新端口，不触发防火墙弹窗）
    pub fn request_peer_update(
        &self,
        peer_site: u32,
        manifest: &crate::update::SignedManifest,
    ) -> Result<(), String> {
        if peer_site == 0 || peer_site == self.site {
            return Err("无效的协作更新节点".into());
        }
        if !crate::update::is_newer(&manifest.version, crate::update::VERSION) {
            return Err(format!(
                "目标版本（v{}）不高于当前版本（v{}），已拒绝拉取",
                manifest.version,
                crate::update::VERSION
            ));
        }
        if !crate::update::verify_manifest_sig(manifest) {
            return Err("更新清单签名无效，已拒绝请求".into());
        }
        let part_name = format!("peer-{}.part", self.site);
        let part_path = crate::update::staging_file_path(&manifest.version, &part_name)
            .map_err(|e| format!("无法创建更新缓存目录：{e}"))?;
        let _ = std::fs::remove_file(&part_path);
        let file = std::fs::File::create(&part_path)
            .map_err(|e| format!("无法创建临时更新文件：{e}"))?;
        {
            let mut g = self.peer_update_dl.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(prev) = g.take() {
                drop(prev.file);
                let _ = std::fs::remove_file(&prev.part_path);
            }
            let expected_size = manifest.size;
            *g = Some(ActivePeerDownload {
                peer_site,
                manifest: manifest.clone(),
                file,
                part_path,
                prefix_hash: crate::update::PrefixSha256::new(expected_size),
                written: 0,
                last_pct: 0,
            });
        }
        let req = Msg::UpdatePull {
            from_site: self.site,
            to_site: peer_site,
            version: manifest.version.clone(),
        };
        let s = serde_json::to_string(&req).map_err(|e| format!("序列化更新请求失败：{e}"))?;
        self.cmd
            .send(Cmd::SendTo(peer_site, s))
            .map_err(|_| "协作连接已关闭".to_string())
    }

    #[cfg(test)]
    pub fn set_update_bundle_for_test(
        &self,
        exe_path: std::path::PathBuf,
        manifest: crate::update::SignedManifest,
    ) {
        *self.update_seed_override.lock().unwrap_or_else(|e| e.into_inner()) = Some((exe_path, manifest));
    }

    pub(crate) fn request_snapshot_resync(&self) {
        if self.hosting { return; }
        self.force_full.store(true,Ordering::Release);
        self.disconnect_socket();
    }
    #[cfg(test)]
    pub(crate) fn disconnect_socket_for_test(&self) { self.disconnect_socket(); }

    fn disconnect_socket(&self) {
        for s in self.sockets.lock().unwrap_or_else(|e| e.into_inner()).iter().filter_map(Weak::upgrade) {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
    }

    fn send_host_closing_and_flush(&self, timeout: Duration) {
        if !self.hosting || !self.alive.load(Ordering::Acquire) {
            return;
        }
        let msg = Msg::HostClosing {
            site: self.site,
            session: self.session_id.clone(),
        };
        if self.cmd.send(Cmd::BroadcastMsg(msg)).is_err() {
            return;
        }
        if timeout.is_zero() {
            return;
        }
        let (guard, finished, _state) = FlushGuard::new();
        if self.cmd.send(Cmd::Flush(guard)).is_ok() {
            let _ = finished.recv_timeout(timeout);
        }
    }

    /// 宿主优雅关闭快捷入口：向在线成员广播 `Msg::HostClosing` 并限时 flush 后关闭传输层；
    /// 共享目录宿主在调用前应先停止心跳并执行 `session_lock::withdraw_host_session(path, &session_id)`。
    pub fn shutdown_graceful(&self) {
        self.shutdown_graceful_with_timeout(Duration::from_millis(300));
    }

    pub fn shutdown_graceful_with_timeout(&self, timeout: Duration) {
        self.send_host_closing_and_flush(timeout);
        self.shutdown();
    }

    /// Voluntary exit only (must be called solely via `collaboration/session.rs` unified exit state machine).
    ///
    /// Drains the dispatcher + per-peer socket writers (and waits for host watermark ACK on guests)
    /// under a single bounded `timeout`, returning an explicit [`crate::collab_outbox::DeliveryFlushOutcome`]
    /// without ever masking timeouts, disconnects, or write rejections as success.
    pub(crate) fn shutdown_after_flush_with_timeout(
        &self,
        timeout: Duration,
        baseline_deny_count: u64,
        in_flight_ops_hint: usize,
    ) -> crate::collab_outbox::DeliveryFlushOutcome {
        self.shutdown_after_flush_with_hook(timeout, baseline_deny_count, in_flight_ops_hint, || {})
    }

    fn flush_outbound_for_exit(
        &self,
        timeout: Duration,
        baseline_deny_count: u64,
        in_flight_ops_hint: usize,
    ) -> (crate::collab_outbox::DeliveryFlushOutcome, bool) {
        use crate::collab_outbox::DeliveryFlushOutcome;

        if !self.alive.load(Ordering::Acquire) || !self.is_live() {
            let rejected = self.write_deny_count() > baseline_deny_count;
            let outcome = if rejected {
                DeliveryFlushOutcome::Rejected
            } else {
                DeliveryFlushOutcome::Disconnected
            };
            return (outcome, false);
        }

        let (guard, finished, state) = FlushGuard::new();
        if self.cmd.send(Cmd::Flush(guard)).is_err() {
            return (DeliveryFlushOutcome::Disconnected, false);
        }

        let outcome = match finished.recv_timeout(timeout) {
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                if self.write_deny_count() > baseline_deny_count => DeliveryFlushOutcome::Rejected,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                eprintln!(
                    "[net] timed out flushing pending edits on session exit ({:?})",
                    timeout
                );
                DeliveryFlushOutcome::TimedOut {
                    remaining_ops: in_flight_ops_hint.max(1),
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                if state.rejected.load(Ordering::Acquire)
                    || self.write_deny_count() > baseline_deny_count
                {
                    DeliveryFlushOutcome::Rejected
                } else if state.disconnected.load(Ordering::Acquire) {
                    DeliveryFlushOutcome::Disconnected
                } else {
                    DeliveryFlushOutcome::Delivered
                }
            }
            Ok(never) => match never {},
        };
        (outcome, true)
    }

    /// 统一主动退出排空状态机（带宿主撤卡回调）：
    /// 1. 排空出站业务编辑（及访客水位/样式回执）；
    /// 2. 宿主侧执行 `before_host_closing()`（供上层在 TCP 断开前先撤下 `.elect`/`.lock`）；
    /// 3. 宿主侧广播 `Msg::HostClosing` 并有限时 flush，让新客户端立即感知宿主优雅退场；
    /// 4. 执行 `shutdown()` 关闭监听端口与连接。
    #[allow(dead_code)]
    pub(crate) fn shutdown_after_flush_with_hook<F: FnOnce()>(
        &self,
        timeout: Duration,
        baseline_deny_count: u64,
        in_flight_ops_hint: usize,
        before_host_closing: F,
    ) -> crate::collab_outbox::DeliveryFlushOutcome {
        use crate::collab_outbox::DeliveryFlushOutcome;

        let started = std::time::Instant::now();
        let (outcome, can_send_closing) =
            self.flush_outbound_for_exit(timeout, baseline_deny_count, in_flight_ops_hint);
        if self.hosting {
            before_host_closing();
            if can_send_closing {
                let closing_wait = if matches!(outcome, DeliveryFlushOutcome::TimedOut { .. }) {
                    Duration::ZERO
                } else {
                    let rem = timeout.saturating_sub(started.elapsed());
                    let floor = timeout.min(Duration::from_millis(80));
                    rem.max(floor).min(Duration::from_millis(400))
                };
                self.send_host_closing_and_flush(closing_wait);
            }
        }
        self.shutdown();
        outcome
    }

    /// 统一主动退出排空状态机（支持将宿主 `.elect`/`.lock` 撤卡及随后的 `HostClosing` + `shutdown`
    /// 卸载到串行 `session_lock` 后台 I/O 队列，严格保持「写卡 -> 撤卡 -> HostClosing -> shutdown」
    /// FIFO 顺序且零 UI 线程 SMB 阻塞）。
    pub(crate) fn shutdown_after_flush_with_host_withdraw(
        self,
        timeout: Duration,
        baseline_deny_count: u64,
        in_flight_ops_hint: usize,
        withdraw: Option<(std::path::PathBuf, String)>,
        async_withdraw: bool,
    ) -> crate::collab_outbox::DeliveryFlushOutcome {
        use crate::collab_outbox::DeliveryFlushOutcome;

        let started = std::time::Instant::now();
        let (outcome, can_send_closing) =
            self.flush_outbound_for_exit(timeout, baseline_deny_count, in_flight_ops_hint);
        if self.hosting {
            let closing_wait = if matches!(outcome, DeliveryFlushOutcome::TimedOut { .. }) {
                Duration::ZERO
            } else {
                let rem = timeout.saturating_sub(started.elapsed());
                let floor = timeout.min(Duration::from_millis(80));
                rem.max(floor).min(Duration::from_millis(400))
            };
            if let Some((path, sess)) = withdraw {
                if async_withdraw {
                    crate::session_lock::enqueue_withdraw_host_session_then(
                        path,
                        sess,
                        Box::new(move || {
                            if can_send_closing {
                                self.send_host_closing_and_flush(closing_wait);
                            }
                            self.shutdown();
                        }),
                    );
                    return outcome;
                }
                crate::session_lock::enqueue_withdraw_host_session(path, sess);
                crate::session_lock::flush_io_queue();
            }
            if can_send_closing {
                self.send_host_closing_and_flush(closing_wait);
            }
        }
        self.shutdown();
        outcome
    }

    pub fn shutdown(&self) {
        if !self.alive.swap(false, Ordering::SeqCst) {
            return;
        }
        signal_stop(&self.stop_signal);
        if let Ok(mut guard) = self.wake_ctx.lock() {
            guard.ctx = None;
            guard.missed_wake = false;
        }
        if let Some(addr) = self.host_wake_addr {
            // 唤醒阻塞在 accept() 的宿主监听线程，避免 40ms 轮询且确保端口即时释放
            let _ = TcpStream::connect_timeout(&addr, Duration::from_millis(100));
        }
        if let Some(ref closed) = self.listener_closed {
            let (lock, cvar) = &**closed;
            let g = lock_unpoison(lock);
            if !*g {
                let _ = cvar.wait_timeout_while(g, Duration::from_millis(200), |done| !*done);
            }
        }
        for socket in self.sockets.lock().unwrap_or_else(|e| e.into_inner()).drain(..).filter_map(|s| s.upgrade()) {
            let _ = socket.shutdown(std::net::Shutdown::Write);
            let _ = socket.shutdown(std::net::Shutdown::Both);
        }
        self.seeder_queue.stop();
        if let Some(ref relay) = self.host_relay_queue {
            relay.stop();
        }
        if let Some(ref cache) = self.host_snapshot_cache {
            cache.clear();
        }
        self.cursor_throttle.shutdown();
        self.audit_sync_sender.shutdown();
        self.finish_structure();
        self.pending_sorts.lock().unwrap_or_else(|e| e.into_inner()).clear();
        if let Some(ref dispatch) = self.host_dispatch {
            dispatch.stop_and_clear();
        }
        let _ = self.cmd.send(Cmd::Stop);
        crate::recalc_sched::collect_current_thread_heap();
        sheetcore::formula::request_worker_heap_collect();
    }
}

/// 启动宿主：监听指定端口，校验口令，转发所有操作
pub fn host(
    site: u32,
    name: String,
    doc: String,
    port: u16,
    password: String,
) -> std::io::Result<Net> {
    let listener = TcpListener::bind(("0.0.0.0", port))?;
    host_on(listener, site, name, doc, password)
}

pub fn host_with_session(
    site: u32,
    name: String,
    doc: String,
    port: u16,
    password: String,
    session_id: String,
    started_ms: u64,
) -> std::io::Result<Net> {
    let listener = TcpListener::bind(("0.0.0.0", port))?;
    host_on_with_session(listener, site, name, doc, password, session_id, started_ms)
}

/// 启动宿主（支持多工作簿/同机多实例端口自动顺延）
pub fn host_auto(
    site: u32,
    name: String,
    doc: String,
    password: String,
) -> std::io::Result<Net> {
    host_auto_with_session(
        site,
        name,
        doc,
        password,
        crate::session_lock::new_session_id(),
        crate::session_lock::now_ms(),
    )
}

pub fn host_auto_with_session(
    site: u32, name: String, doc: String, password: String, session_id: String, started_ms: u64,
) -> std::io::Result<Net> {
    host_auto_initialized(site, name, doc, password, session_id, started_ms, |_| {})
}

pub fn host_auto_initialized(
    site: u32, name: String, doc: String, password: String, session_id: String, started_ms: u64,
    initialize: impl FnOnce(&Net),
) -> std::io::Result<Net> {
    let listener = if let Some(port) = std::env::var("SC_NET_PORT").ok()
        .and_then(|v| v.trim().parse::<u16>().ok())
    {
        TcpListener::bind(("0.0.0.0", port))?
    } else {
        let mut candidate = None;
        let mut last_error = None;
        for port in DEFAULT_PORT..=DEFAULT_PORT.saturating_add(20) {
            match TcpListener::bind(("0.0.0.0", port)) {
                Ok(listener) => { candidate = Some(listener); break; }
                Err(error) => last_error = Some(error),
            }
        }
        match candidate {
            Some(listener) => listener,
            None => TcpListener::bind(("0.0.0.0", 0)).map_err(|e| last_error.unwrap_or(e))?,
        }
    };
    host_initialized(listener, site, name, doc, password, session_id, started_ms, initialize)
}

/// 用调用方已经绑定好的 listener 起宿主。测试用它绑 `0.0.0.0:0`——
/// 既走真实的通配地址，又消灭「先探测端口、放开、再绑」的 TOCTOU 窗口。
pub fn host_on(
    listener: TcpListener,
    site: u32,
    name: String,
    doc: String,
    password: String,
) -> std::io::Result<Net> {
    host_on_with_session(
        listener,
        site,
        name,
        doc,
        password,
        crate::session_lock::new_session_id(),
        crate::session_lock::now_ms(),
    )
}

pub fn host_on_with_session(
    listener: TcpListener,
    site: u32,
    name: String,
    doc: String,
    password: String,
    session_id: String,
    started_ms: u64,
) -> std::io::Result<Net> {
    host_initialized(listener, site, name, doc, password, session_id, started_ms, |_| {})
}

fn host_initialized(
    listener: TcpListener, site: u32, name: String, doc: String, password: String,
    session_id: String, started_ms: u64, initialize: impl FnOnce(&Net),
) -> std::io::Result<Net> {
    crate::recalc_sched::ensure_worker_heap_collect_hook();
    if site == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "宿主站点号不能为 0",
        ));
    }
    let local_addr = listener.local_addr()?;
    let port = local_addr.port();
    let host_wake_addr = match local_addr {
        std::net::SocketAddr::V4(v4) if v4.ip().is_unspecified() => {
            std::net::SocketAddr::from(([127, 0, 0, 1], port))
        }
        std::net::SocketAddr::V6(v6) if v6.ip().is_unspecified() => {
            std::net::SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], port))
        }
        other => other,
    };
    listener.set_nonblocking(false)?;
    // 后台非阻塞预热本机签名包缓存，避免成员入房时在 UI 线程同步读自身 60 MB 算 SHA-256
    let _ = crate::update::try_cached_local_signed_bundle();
    // 协议 v2：开房时仅生成 16B 随机 salt（微秒级），20 万轮 PBKDF2 放入后台 accept 线程执行以绝不阻塞 UI 主线程
    let mut room_salt = [0u8; 16];
    getrandom::fill(&mut room_salt)
        .map_err(|e| std::io::Error::other(format!("系统随机数不可用：{e}")))?;
    let room_salt_b64 = sheetcore::wire::b64_encode(&room_salt);
    let sockets = Arc::new(Mutex::new(Vec::new()));
    let (cmd_tx, cmd_rx) = channel::<Cmd>();
    let host_dispatch = net_cursor::HostDispatchQueue::<Cmd>::new();
    let host_dispatch_for_self = host_dispatch.clone();
    let host_snapshot_cache = net_snapshot_cache::HostSnapshotCache::new();
    let host_snapshot_cache_for_self = host_snapshot_cache.clone();
    let host_relay_queue = UpdateRelayQueue::new();
    let host_relay_queue_for_self = host_relay_queue.clone();
    #[cfg(test)]
    let host_sort_reply_timeout_ms =
        Arc::new(AtomicU64::new(HOST_SORT_REPLY_TIMEOUT.as_millis() as u64));
    #[cfg(test)]
    let host_sort_reply_timeout_for_self = host_sort_reply_timeout_ms.clone();
    #[cfg(test)]
    let host_lease_sweep_ms = Arc::new(AtomicU64::new(5_000));
    #[cfg(test)]
    let host_lease_sweep_ms_for_self = host_lease_sweep_ms.clone();
    #[cfg(test)]
    let host_lease_sweep_epoch = Arc::new(AtomicU64::new(0));
    #[cfg(test)]
    let host_lease_sweep_epoch_for_self = host_lease_sweep_epoch.clone();
    let (evt_raw_tx, evt_rx) = channel::<NetEvent>();
    let (evt_tx, wake_ctx) = EvtTx::new(evt_raw_tx, true);
    let alive = Arc::new(AtomicBool::new(true));
    let connected = Arc::new(AtomicBool::new(true));
    let stop_signal = new_stop_signal();
    let listener_closed = new_stop_signal();

    let roster = Arc::new(Mutex::new(RoomRoster::new(site, name)));
    let roster_for_self = roster.clone();
    let room_order = Arc::new(Mutex::new(()));
    let sheet_names: Arc<Mutex<Vec<String>>> = Default::default();
    #[cfg(test)]
    let after_snapshot: Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>> = Default::default();
    #[cfg(test)]
    let before_sort_reply: Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>> = Default::default();
    #[cfg(test)]
    let before_sort_commit: Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>> = Default::default();
    let host_baseline: SharedBaseline = Default::default();
    let host_baseline_for_self = host_baseline.clone();
    let formula_keys: Arc<Mutex<BTreeSet<(usize, u32, u32)>>> = Default::default();
    let formula_keys_for_self = formula_keys.clone();
    let host_watermark: Arc<Mutex<HostWatermark>> = Default::default();
    let host_watermark_for_self = host_watermark.clone();
    let host_max_clock = Arc::new(AtomicU64::new(1));
    let host_max_clock_for_self = host_max_clock.clone();
    let empty_ops: Arc<Grid<Op>> = Default::default();
    let state: SharedGrid<Op> = Arc::new(Mutex::new(Arc::clone(&empty_ops)));
    let delta_ops: SharedGrid<Op> = Arc::new(Mutex::new(empty_ops));
    let host_base_hash: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let write_deny_count = Arc::new(AtomicU64::new(0));
    #[cfg(test)]
    let block_exit_flush_for_test = Arc::new(AtomicBool::new(false));

    // 命令桥接线程：零压缩零 I/O，仅按 FIFO 将 mpsc 批量命令送入 HostDispatchQueue 双通道队列
    {
        let bridge_dispatch = host_dispatch.clone();
        spawn_collecting_thread(move || {
            while let Ok(cmd) = cmd_rx.recv() {
                if matches!(cmd, Cmd::Stop) {
                    bridge_dispatch.stop();
                    return;
                }
                if is_priority_host_cmd(&cmd) {
                    let _ = bridge_dispatch.push_priority(cmd);
                } else {
                    let _ = bridge_dispatch.push_bulk(cmd);
                }
            }
            bridge_dispatch.stop();
        });
    }

    // 广播与定向单播分发（双车道：高优控制帧严格先于大批量压缩帧出队）
    {
        let roster = roster.clone();
        let dispatch_events = evt_tx.clone();
        let alive = alive.clone();
        let dispatch_rx = host_dispatch.clone();
        #[cfg(test)]
        let block_exit_flush_for_dispatcher = block_exit_flush_for_test.clone();
        spawn_collecting_thread(move || {
            while let Some(cmd) = dispatch_rx.recv_next() {
                if !alive.load(Ordering::SeqCst) {
                    break;
                }
                match cmd {
                    Cmd::Cells(ops) => {
                        let senders = roster.lock().unwrap_or_else(|e| e.into_inner()).all_senders();
                        if !senders.is_empty() {
                            let shared: Vec<Arc<Op>> = ops.into_iter().map(Arc::new).collect();
                            shared_cell_frames_to_peers(&shared, &senders);
                        }
                    }
                    Cmd::SharedCells(ops) => {
                        let senders = roster.lock().unwrap_or_else(|e| e.into_inner()).all_senders();
                        shared_cell_frames_to_peers(&ops, &senders);
                    }
                    Cmd::BroadcastMsg(msg) => {
                        let senders = roster.lock().unwrap_or_else(|e| e.into_inner()).all_senders();
                        fanout_msg_to(&senders, &msg);
                    }
                    Cmd::GuestStructure(..)
                    | Cmd::GuestStructureLine(..)
                    | Cmd::Sort(..)
                    | Cmd::PumpUpdate => {
                        unreachable!("guest command on host")
                    }
                    Cmd::Style(_) => unreachable!("client style dispatch is guest-only"),
                    Cmd::Deliver(peers, change) => {
                        let send = |line: String| {
                            fanout_line_to(&peers, line);
                        };
                        match change {
                            RoomChange::Sort(batch) => {
                                for peer in &peers {
                                    let _ = peer.send_frame(LiveFrame::Sort(batch.clone()));
                                }
                            }
                            RoomChange::Correction(correction) => {
                                for peer in &peers {
                                    let _ = peer.send_frame(LiveFrame::Correction(correction.clone()));
                                }
                            }
                            RoomChange::Cells(ops) => {
                                let shared: Vec<Arc<Op>> = ops.into_iter().map(Arc::new).collect();
                                shared_cell_frames_to_peers(&shared, &peers);
                            }
                            RoomChange::SharedCells(ops) => {
                                shared_cell_frames_to_peers(&ops, &peers);
                            }
                            RoomChange::PreEncodedLine(line) => {
                                send(line);
                            }
                            RoomChange::RoomTxCommittedPreEncoded {
                                site,
                                id,
                                phase,
                                first_ts,
                                seq,
                                patch_json,
                            } => {
                                send(cell_shift::encode_room_tx_committed_line(
                                    site,
                                    id,
                                    phase,
                                    first_ts,
                                    seq,
                                    &patch_json,
                                ));
                            }
                            RoomChange::Message(msg) => match &msg {
                                Msg::Watermark { .. } | Msg::CursorMsg(_) | Msg::MergeOp { .. } => {
                                    fanout_msg_to(&peers, &msg);
                                }
                                Msg::StylePaletteOp { site, sheet, ts, palette, items }
                                    if items.len() <= sheetcore::sync::MAX_BATCH_ITEMS =>
                                {
                                    let (palette_peers, plain_peers): (Vec<_>, Vec<_>) =
                                        peers.iter().cloned().partition(|p| p.palette_styles.load(Ordering::Acquire));
                                    let (compact_peers, legacy_peers): (Vec<_>, Vec<_>) =
                                        palette_peers.into_iter().partition(LiveSender::is_compact_v3);
                                    if !plain_peers.is_empty() && !send_plain_palette_styles(
                                        *site, *sheet, *ts, palette, items, MAX_PLAIN_LINE,
                                        |line| { fanout_line_to(&plain_peers, line); true },
                                    ) {
                                        let _ = dispatch_events.send(NetEvent::Error("协作修改未能完整发送".into()));
                                    }
                                    if !compact_peers.is_empty() {
                                        let mut raw = sheetcore::sync::encode_msg_compact(&msg);
                                        if raw.len() <= MAX_PLAIN_LINE {
                                            let any_lz4 =
                                                compact_peers.iter().any(LiveSender::uses_lz4);
                                            let any_deflate =
                                                compact_peers.iter().any(|p| !p.uses_lz4());
                                            let lz4_prep = any_lz4.then(|| {
                                                let bytes = if any_deflate {
                                                    raw.clone()
                                                } else {
                                                    std::mem::take(&mut raw)
                                                };
                                                sheetcore::wire::prepare_compact_payload_with_codec(
                                                    bytes,
                                                    sheetcore::wire::WireCompression::Lz4,
                                                )
                                            });
                                            let deflate_prep = any_deflate.then(|| {
                                                sheetcore::wire::prepare_compact_payload_with_codec(
                                                    raw,
                                                    sheetcore::wire::WireCompression::Deflate,
                                                )
                                            });
                                            for p in &compact_peers {
                                                let prep = if p.uses_lz4() {
                                                    lz4_prep.as_ref()
                                                } else {
                                                    deflate_prep.as_ref()
                                                };
                                                if let Some(prep) = prep {
                                                    let _ = p.send_prepared(Arc::clone(prep));
                                                }
                                            }
                                        } else {
                                            let send_c = |line: String| {
                                                fanout_line_to(&compact_peers, line);
                                                true
                                            };
                                            if !send_room_message(msg.clone(), MAX_PLAIN_LINE, send_c, || {}) {
                                                let _ = dispatch_events.send(NetEvent::Error("协作修改未能完整发送".into()));
                                            }
                                        }
                                    }
                                    if !legacy_peers.is_empty() {
                                        let send_l = |line: String| {
                                            fanout_line_to(&legacy_peers, line);
                                            true
                                        };
                                        if !send_room_message(msg, MAX_PLAIN_LINE, send_l, || {}) {
                                            let _ = dispatch_events.send(NetEvent::Error("协作修改未能完整发送".into()));
                                        }
                                    }
                                }
                                _ => {
                                    if !send_room_message(msg, MAX_PLAIN_LINE, |line| { send(line); true }, || {}) {
                                        let _ = dispatch_events.send(NetEvent::Error("协作修改未能完整发送".into()));
                                    }
                                }
                            },
                        }
                    }
                    Cmd::Broadcast(s) => {
                        let senders = roster.lock().unwrap_or_else(|e| e.into_inner()).all_senders();
                        fanout_line_to(&senders, s);
                    }
                    Cmd::SendTo(target_site, s) => {
                        let target = roster.lock().unwrap_or_else(|e| e.into_inner()).sender_of(target_site);
                        if let Some(tx) = target {
                            let _ = tx.send(s);
                        }
                    }
                    Cmd::SendPrepared(target_site, prepared) => {
                        let target = roster.lock().unwrap_or_else(|e| e.into_inner()).sender_of(target_site);
                        if let Some(tx) = target {
                            let _ = tx.send_prepared(prepared);
                        }
                    }
                    Cmd::Flush(guard) => {
                        #[cfg(test)]
                        if block_exit_flush_for_dispatcher.load(Ordering::Acquire) {
                            let alive_wait = alive.clone();
                            std::thread::spawn(move || {
                                while alive_wait.load(Ordering::Acquire) {
                                    std::thread::sleep(Duration::from_millis(5));
                                }
                                drop(guard);
                            });
                            continue;
                        }
                        // Deliver commands ahead of this marker have already handed
                        // their frames to these FIFO queues. Never wait on the dispatcher.
                        let peers = lock_unpoison(&roster).all_senders();
                        for peer in peers {
                            let _ = peer.send_frame(LiveFrame::Flush(PeerFlush(Some(guard.clone()))));
                        }
                    }
                    Cmd::Stop => break,
                }
            }
        });
    }

    // 编辑租约（宿主仲裁，同一格只批一个）
    // 样式表：新加入的人要靠它补齐格式（Op 里只有值）
    let empty_styles: Arc<Grid<sheetcore::style::CellStyle>> = Default::default();
    let styles: SharedStyles = Arc::new(Mutex::new(Arc::clone(&empty_styles)));
    let delta_styles: SharedStyles = Arc::new(Mutex::new(empty_styles));
    let delta_merges: Arc<Mutex<DeltaMergeLog>> = Arc::new(Mutex::new(DeltaMergeLog::new()));
    let meta_log: Arc<Mutex<HostMetaLog>> = Arc::new(Mutex::new(HostMetaLog::new()));
    let host_threads: HostThreads = Arc::new(Mutex::new(HashMap::new()));
    let host_acked_ts: Arc<Mutex<HashMap<u32, u64>>> = Arc::new(Mutex::new(HashMap::new()));
    let structs: Arc<Mutex<HostStructHistory>> = Arc::new(Mutex::new(HostStructHistory::default()));
    let structs_for_self = structs.clone();
    let locks: Arc<Mutex<sheetcore::sync::LockTable>> = Arc::new(Mutex::new(
        sheetcore::sync::LockTable::new(sheetcore::sync::DEFAULT_LEASE_TTL_MS),
    ));
    let cursors: Arc<Mutex<HashMap<u32, Cursor>>> = Arc::new(Mutex::new(HashMap::new()));
    let locks_for_self = locks.clone();
    let cursors_for_self = cursors.clone();
    let styles_for_self = styles.clone();
    let delta_ops_for_self = delta_ops.clone();
    let host_base_hash_for_self = host_base_hash.clone();
    let delta_styles_for_self = delta_styles.clone();
    let delta_merges_for_self = delta_merges.clone();
    let meta_log_for_self = meta_log.clone();
    let host_threads_for_self = host_threads.clone();
    let host_acked_ts_for_self = host_acked_ts.clone();
    let evt_tx_self = evt_tx.clone();
    let t0 = std::time::Instant::now();
    let wm_overlay_tag = host_watermark
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .overlay_tag
        .clone();
    let shift_host = Arc::new(CellShiftHost {
        order: room_order.clone(), roster: roster.clone(), events: evt_tx.clone(), cmd: cmd_tx.clone(),
        wm: host_watermark.clone(), clock: host_max_clock.clone(), structs: structs.clone(), locks: locks.clone(),
        baseline: host_baseline.clone(), base_hash: host_base_hash.clone(), cursors: cursors.clone(),
        sheet_names: sheet_names.clone(),
        state: state.clone(), delta: delta_ops.clone(), formula_keys: formula_keys.clone(), styles: styles.clone(),
        delta_styles: delta_styles.clone(), threads: host_threads.clone(), merges: delta_merges.clone(),
        meta_log: meta_log.clone(),
        acked_ts: host_acked_ts.clone(),
        transactions: Default::default(),
        overlay_cache: Default::default(),
        wm_overlay_tag,
        cached_overlay_tag: AtomicU64::new(0),
        has_app: Default::default(),
        app_tracks_overlay: Default::default(),
        app_overlay_uncacheable: Default::default(),
        app_overlay_rev: AtomicU64::new(0),
        app_overlay_fp: Default::default(),
        #[cfg(test)]
        overlay_capture_requests: AtomicU64::new(0),
        #[cfg(test)]
        overlay_cache_hits: AtomicU64::new(0),
        #[cfg(test)]
        overlay_coalesced_waits: AtomicU64::new(0),
        t0,
    });
    let shift_host_for_self = shift_host.clone();
    let now_ms = {
        let t0 = t0;
        move || t0.elapsed().as_millis() as u64
    };

    // 租约巡检 + 宿主快照缓存过期清理：断线/崩溃的人 20 秒后自动放锁，空闲超 TTL 的快照分片自动回收（可被 shutdown 立即唤醒退出）
    {
        let room_order = room_order.clone();
        let locks = locks.clone();
        let roster = roster.clone();
        let host_dispatch = host_dispatch.clone();
        let host_snapshot_cache = host_snapshot_cache.clone();
        let alive = alive.clone();
        let stop_signal = stop_signal.clone();
        let evt_tx = evt_tx.clone();
        let now_ms = now_ms;
        #[cfg(test)]
        let sweep_ms = host_lease_sweep_ms.clone();
        #[cfg(test)]
        let sweep_epoch = host_lease_sweep_epoch.clone();
        spawn_collecting_thread(move || loop {
            #[cfg(test)]
            let stopped = wait_or_stopped_lease(
                &stop_signal,
                &alive,
                Duration::from_millis(sweep_ms.load(Ordering::Acquire).max(1)),
                &sweep_epoch,
            );
            #[cfg(not(test))]
            let stopped = wait_or_stopped(&stop_signal, &alive, Duration::from_secs(5));
            if stopped {
                break;
            }
            let _ = host_snapshot_cache.evict_expired();
            if lock_unpoison(&locks).is_empty() {
                continue;
            }
            let _order = lock_unpoison(&room_order);
            let dead = lock_unpoison(&locks).expire(now_ms());
            if dead.is_empty() {
                continue;
            }
            let senders = lock_unpoison(&roster).all_senders();
            for (sheet, row, col, site) in dead {
                if !senders.is_empty() {
                    let _ = host_dispatch.push_priority(Cmd::Deliver(
                        senders.clone(),
                        RoomChange::Message(Msg::LockRelease { site, sheet, row, col }),
                    ));
                }
                let _ = evt_tx.send(NetEvent::LockRelease { site, sheet, row, col });
            }
        });
    }

    let host_update_dl: Arc<Mutex<Option<ActivePeerDownload>>> = Arc::new(Mutex::new(None));
    let host_update_dl_for_self = host_update_dl.clone();
    let host_seed_override: SharedUpdateSeed = Arc::new(Mutex::new(None));
    let host_seed_override_for_self = host_seed_override.clone();
    let host_seeder_queue = UpdateSeederQueue::default();
    let host_seeder_for_self = host_seeder_queue.clone();
    let host_file_path: Arc<Mutex<Option<std::path::PathBuf>>> = Arc::new(Mutex::new(None));
    let host_audit_identities: Arc<Mutex<HashMap<u32, sheetcore::audit::AuditAuthor>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let host_audit_identities_for_self = host_audit_identities.clone();
    let host_audit_sync: Arc<Mutex<Option<HostAuditSyncEntry>>> = Arc::new(Mutex::new(None));
    let host_audit_sync_for_self = host_audit_sync.clone();
    let host_protocol_negotiation: Arc<Mutex<Option<sheetcore::sync::ProtocolNegotiation>>> =
        Arc::new(Mutex::new(None));
    let host_protocol_negotiation_for_self = host_protocol_negotiation.clone();
    let host_protocol_upgrade_notice: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let host_protocol_upgrade_notice_for_self = host_protocol_upgrade_notice.clone();
    let host_site_id = site;

    let (ready, initialized) = channel();
    // accept 循环
    {
        let sockets = sockets.clone();
        let sheet_names = sheet_names.clone();
        let room_order = room_order.clone();
        #[cfg(test)]
        let after_snapshot = after_snapshot.clone();
        #[cfg(test)]
        let before_sort_reply = before_sort_reply.clone();
        #[cfg(test)]
        let before_sort_commit = before_sort_commit.clone();
        let cmd = cmd_tx.clone();
        let host_dispatch_outer = host_dispatch.clone();
        let snapshot_cache_outer = host_snapshot_cache.clone();
        let relay_queue_outer = host_relay_queue.clone();
        #[cfg(test)]
        let host_sort_reply_timeout_outer = host_sort_reply_timeout_ms.clone();
        let roster = roster.clone();
        let host_baseline_outer = host_baseline.clone();
        let formula_keys_outer = formula_keys.clone();
        let host_watermark_outer = host_watermark.clone();
        let host_max_clock_outer = host_max_clock.clone();
        let room_session_id = session_id.clone();
        let state = state.clone();
        let delta_ops_outer = delta_ops.clone();
        let host_base_hash_outer = host_base_hash.clone();
        let evt_tx = evt_tx.clone();
        let doc_name = doc.clone();
        let room_salt_b64 = room_salt_b64.clone();
        let alive = alive.clone();
        let locks_outer = locks.clone();
        let cursors_outer = cursors.clone();
        let styles_outer = styles.clone();
        let delta_styles_outer = delta_styles.clone();
        let delta_merges_outer = delta_merges.clone();
        let meta_log_outer = meta_log.clone();
        let host_threads_outer = host_threads.clone();
        let host_acked_ts_outer = host_acked_ts.clone();
        let structs_outer = structs.clone();
        let update_dl_outer = host_update_dl.clone();
        let seed_override_outer = host_seed_override.clone();
        let seeder_queue_outer = host_seeder_queue.clone();
        let audit_ids_outer = host_audit_identities.clone();
        let audit_sync_outer = host_audit_sync.clone();
        let host_protocol_negotiation_outer = host_protocol_negotiation.clone();
        let host_protocol_upgrade_notice_outer = host_protocol_upgrade_notice.clone();
        let listener_closed_outer = listener_closed.clone();
        let now_ms_outer = now_ms;
        spawn_collecting_thread(move || {
            let listener_guard = AcceptExitGuard {
                listener: Some(listener),
                closed: listener_closed_outer,
            };
            if !alive.load(Ordering::SeqCst) {
                return;
            }
            let room_key = sheetcore::wire::RoomKey::derive(&password, &room_salt);
            drop(password);
            if !alive.load(Ordering::SeqCst) {
                return;
            }
            if initialized.recv().is_err() { return; }
            let active_conns = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let preauth_per_ip = Arc::new(Mutex::new(HashMap::<std::net::IpAddr, usize>::new()));
            while alive.load(Ordering::SeqCst) {
                let Some(listener) = listener_guard.listener.as_ref() else {
                    break;
                };
                let (stream, peer_addr) = match listener.accept() {
                    Ok(pair) => pair,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => {
                        if !alive.load(Ordering::SeqCst) {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(50));
                        continue;
                    }
                };
                if !alive.load(Ordering::SeqCst) {
                    drop(stream);
                    break;
                }
                // 连接数封顶：每条连接两个线程，局域网里的扫描器不能把宿主线程耗尽
                let Some(slot) = ConnSlot::try_take(&active_conns) else {
                    drop(stream);
                    continue;
                };
                let Some(preauth_slot) = PreauthIpSlot::try_take(&preauth_per_ip, peer_addr.ip())
                else {
                    drop(stream);
                    continue;
                };
                if stream.set_nonblocking(false).is_err() {
                    continue;
                }
                let _ = stream.set_nodelay(true);
                let Some(stream) = track_socket(stream, &sockets, &alive) else { break };
                let roster = roster.clone();
                let sheet_names = sheet_names.clone();
                let room_order = room_order.clone();
                let shift_host = shift_host.clone();
                #[cfg(test)]
                let after_snapshot = after_snapshot.clone();
                #[cfg(test)]
                let before_sort_reply = before_sort_reply.clone();
                #[cfg(test)]
                let before_sort_commit = before_sort_commit.clone();
                let cmd = cmd.clone();
                let host_dispatch = host_dispatch_outer.clone();
                let snapshot_cache = snapshot_cache_outer.clone();
                let relay_queue = relay_queue_outer.clone();
                #[cfg(test)]
                let host_sort_reply_timeout_ms = host_sort_reply_timeout_outer.clone();
                let host_baseline = host_baseline_outer.clone();
                let formula_keys = formula_keys_outer.clone();
                let host_watermark = host_watermark_outer.clone();
                let host_max_clock = host_max_clock_outer.clone();
                let room_session_id = room_session_id.clone();
                let state = state.clone();
                let delta_ops = delta_ops_outer.clone();
                let host_base_hash = host_base_hash_outer.clone();
                let evt_tx = evt_tx.clone();
                let doc_name = doc_name.clone();
                let room_salt_b64 = room_salt_b64.clone();
                let locks = locks_outer.clone();
                let cursors = cursors_outer.clone();
                let styles = styles_outer.clone();
                let delta_styles = delta_styles_outer.clone();
                let delta_merges = delta_merges_outer.clone();
                let meta_log = meta_log_outer.clone();
                let host_threads = host_threads_outer.clone();
                let host_acked_ts = host_acked_ts_outer.clone();
                let structs = structs_outer.clone();
                let update_dl = update_dl_outer.clone();
                let seed_override = seed_override_outer.clone();
                let seeder_queue = seeder_queue_outer.clone();
                let audit_ids = audit_ids_outer.clone();
                let audit_sync = audit_sync_outer.clone();
                let host_protocol_negotiation = host_protocol_negotiation_outer.clone();
                let host_protocol_upgrade_notice = host_protocol_upgrade_notice_outer.clone();
                let alive_conn = alive.clone();
                let now_ms = now_ms_outer;
                spawn_collecting_thread(move || {
                    let _slot = slot;
                    let write_raw = match stream.try_clone() {
                        Ok(s) => s,
                        Err(_) => return,
                    };
                    let _ = write_raw.set_write_timeout(Some(Duration::from_secs(10)));
                    let mut write_half = BufWriter::with_capacity(128 * 1024, write_raw);
                    // 未认证连接总截止时间：建连后 10 秒内必须完成 Hello，防慢速垃圾包重置读超时
                    let preauth_deadline = std::time::Instant::now() + PREAUTH_TIMEOUT;
                    let _ = stream.set_read_timeout(Some(PREAUTH_TIMEOUT));
                    let mut preauth_slot = Some(preauth_slot);
                    let mut salt = [0u8; 16];
                    let Ok(nonce) = getrandom::u64() else { return };
                    if getrandom::fill(&mut salt).is_err() {
                        return;
                    }
                    let challenge = Msg::ChallengeSalt {
                        nonce,
                        salt: sheetcore::wire::b64_encode(&salt),
                        room_salt: room_salt_b64,
                        protocol_gen: sheetcore::sync::PROTOCOL_GEN_CURRENT,
                        min_protocol_gen: sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
                    };
                    if write_line(&mut write_half, &serde_json::to_string(&challenge).unwrap()).is_err() {
                        return;
                    }
                    let mut sess = sheetcore::wire::Session::host_side(&room_key, &salt);
                    let output = Arc::new(Mutex::new(HostOutput::new(write_half, sess.fork_sender())));
                    let reader = BufReader::with_capacity(64 * 1024, &*stream);
                    let (live, rx) = std::sync::mpsc::sync_channel::<LiveFrame>(LIVE_FRAME_CHANNEL_CAP);
                    let peer_compact_flag = Arc::new(AtomicBool::new(false));
                    let (tx, low_prio_q) = LiveSender::with_stream(
                        live,
                        peer_compact_flag.clone(),
                        Some(Arc::clone(&stream)),
                    );
                    let (ack_tx, ack_rx) = channel::<(u64,SortResponse)>();
                    let can_sort = Arc::new(AtomicBool::new(false));
                    let write_sort = can_sort.clone();
                    let write_palette = tx.palette_styles.clone();
                    let writer_cursor_mailbox = tx.cursor_mailbox.clone();
                    let (intro, intro_rx) = std::sync::mpsc::sync_channel::<IntroFrame>(8);
                    let mut intro = Some(intro);
                    let write_out = output.clone();
                    #[cfg(test)]
                    let writer_sort_timeout_ms = host_sort_reply_timeout_ms.clone();
                    spawn_collecting_thread(move || {
                        let send_line_opt = |s: String, flush: bool| -> bool {
                            let mut out = write_out.lock().unwrap_or_else(|e| e.into_inner());
                            if s == CTRL_ENABLE_BINARY_V3 {
                                out.binary_v3 = true;
                                out.use_lz4 = false;
                                return !flush || out.writer.flush().is_ok();
                            }
                            if s == CTRL_ENABLE_COMPACT_V3 {
                                out.binary_v3 = true;
                                out.compact_v3 = true;
                                out.use_lz4 = false;
                                out.use_compact_v8 = false;
                                return !flush || out.writer.flush().is_ok();
                            }
                            if s == CTRL_ENABLE_BINARY_V3_LZ4 {
                                out.binary_v3 = true;
                                out.use_lz4 = true;
                                return !flush || out.writer.flush().is_ok();
                            }
                            if s == CTRL_ENABLE_COMPACT_V3_LZ4 {
                                out.binary_v3 = true;
                                out.compact_v3 = true;
                                out.use_lz4 = true;
                                out.use_compact_v8 = true;
                                return !flush || out.writer.flush().is_ok();
                            }
                            if let Some(denial) = s.strip_prefix(CTRL_RAW_LINE_PREFIX) {
                                return write_line_opt(&mut out.writer, denial, flush).is_ok();
                            }
                            out.write_plain_opt(&s, flush).is_ok()
                        };

                        let mut intro_ok = true;
                        let mut pending_intro = intro_rx.recv().ok();
                        while let Some(item) = pending_intro.take() {
                            let next = intro_rx.try_recv().ok();
                            let flush_now = next.is_none();
                            let ok = match item {
                                IntroFrame::Line(s) => send_line_opt(s, flush_now),
                                IntroFrame::Prepared(prepared) => {
                                    let mut out = write_out.lock().unwrap_or_else(|e| e.into_inner());
                                    out.write_prepared_opt(&prepared, flush_now).is_ok()
                                }
                                IntroFrame::Compact(raw) => {
                                    let mut out = write_out.lock().unwrap_or_else(|e| e.into_inner());
                                    out.write_compact_opt(&raw, flush_now).is_ok()
                                }
                            };
                            if !ok {
                                intro_ok = false;
                                break;
                            }
                            pending_intro = next.or_else(|| intro_rx.recv().ok());
                        }
                        {
                            let mut out = write_out.lock().unwrap_or_else(|e| e.into_inner());
                            if out.scratch.capacity() > 64 * 1024 {
                                out.scratch = Vec::new();
                            }
                        }
                        crate::recalc_sched::collect_current_thread_heap();

                        let mut cursor_batch: Vec<Arc<sheetcore::wire::PreparedPayload>> = Vec::new();
                        let drain_cursors = |batch: &mut Vec<Arc<sheetcore::wire::PreparedPayload>>,
                                             flush_end: bool|
                         -> bool {
                            batch.clear();
                            writer_cursor_mailbox.drain(batch);
                            if batch.is_empty() {
                                return true;
                            }
                            let last_idx = batch.len() - 1;
                            let mut out = write_out.lock().unwrap_or_else(|e| e.into_inner());
                            for (idx, payload) in batch.iter().enumerate() {
                                if out
                                    .write_prepared_opt(payload, flush_end && idx == last_idx)
                                    .is_err()
                                {
                                    return false;
                                }
                            }
                            true
                        };

                        if intro_ok {
                            let mut next_frame = rx.recv().ok();
                            while let Some(first) = next_frame.take() {
                                let mut cur = Some(first);
                                let mut batch_ok = true;
                                while let Some(frame) = cur.take() {
                                    let peek = rx.try_recv().ok();
                                    let flush_now = peek.is_none()
                                        && writer_cursor_mailbox.is_empty()
                                        && low_prio_q.0.lock().unwrap_or_else(|e| e.into_inner()).0.is_empty();
                                    let ok = match frame {
                                        LiveFrame::Line(line) => send_line_opt(line, flush_now),
                                        LiveFrame::Compact(raw) => {
                                            let mut out = write_out.lock().unwrap_or_else(|e| e.into_inner());
                                            out.write_compact_opt(&raw, flush_now).is_ok()
                                        }
                                        LiveFrame::Prepared(prepared) => {
                                            let mut out = write_out.lock().unwrap_or_else(|e| e.into_inner());
                                            out.write_prepared_opt(&prepared, flush_now).is_ok()
                                        }
                                        LiveFrame::Correction(correction) => {
                                            correction.chunks(|sheet, first_ts, items| {
                                                send_room_message(
                                                    Msg::SortRepairs { sheet, first_ts, items },
                                                    MAX_PLAIN_LINE,
                                                    |s| send_line_opt(s, false),
                                                    || {},
                                                )
                                            }) && send_line_opt(
                                                serde_json::to_string(&Msg::SortRepairDone {
                                                    first_ts: correction.batch.plan.first_ts,
                                                })
                                                .unwrap(),
                                                true,
                                            )
                                        }
                                        LiveFrame::Sort(batch) => {
                                            let sort_capable = write_sort.load(Ordering::Acquire);
                                            let (use_compact_v3, use_lz4) = {
                                                let out = write_out
                                                    .lock()
                                                    .unwrap_or_else(|e| e.into_inner());
                                                (out.binary_v3 && out.compact_v3, out.use_lz4())
                                            };
                                            let use_palette =
                                                write_palette.load(Ordering::Acquire);
                                            let mut need_fallback = !sort_capable;
                                            let mut sort_ok = true;
                                            if sort_capable {
                                                let offer = batch.prepared_offer(use_lz4);
                                                sort_ok = {
                                                    let mut out = write_out
                                                        .lock()
                                                        .unwrap_or_else(|e| e.into_inner());
                                                    out.write_prepared_opt(&offer, true).is_ok()
                                                };
                                                if sort_ok {
                                                    let timeout = {
                                                        #[cfg(test)]
                                                        {
                                                            Duration::from_millis(
                                                                writer_sort_timeout_ms
                                                                    .load(Ordering::Acquire)
                                                                    .max(1),
                                                            )
                                                        }
                                                        #[cfg(not(test))]
                                                        {
                                                            HOST_SORT_REPLY_TIMEOUT
                                                        }
                                                    };
                                                    let deadline =
                                                        std::time::Instant::now() + timeout;
                                                    let target_ts = batch.plan.first_ts;
                                                    let outcome = loop {
                                                        let Some(rem) = deadline
                                                            .checked_duration_since(
                                                                std::time::Instant::now(),
                                                            )
                                                        else {
                                                            break Some(SortResponse::NeedCells);
                                                        };
                                                        match ack_rx.recv_timeout(rem) {
                                                            Ok((id, resp)) if id == target_ts => {
                                                                break Some(resp);
                                                            }
                                                            Ok(_) => continue,
                                                            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                                                                break Some(SortResponse::NeedCells);
                                                            }
                                                            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                                                                break None;
                                                            }
                                                        }
                                                    };
                                                    match outcome {
                                                        Some(SortResponse::Accepted) => {
                                                            need_fallback = false;
                                                        }
                                                        Some(_) => need_fallback = true,
                                                        None => sort_ok = false,
                                                    }
                                                }
                                            }
                                            if sort_ok && need_fallback {
                                                let profile =
                                                    crate::net_sort::SortFallbackProfile::from_peer_caps(
                                                        use_compact_v3,
                                                        use_lz4,
                                                        use_palette,
                                                    );
                                                let frames =
                                                    batch.prepared_fallback_frames(profile);
                                                let last_idx = frames.len().saturating_sub(1);
                                                for (idx, frame) in frames.iter().enumerate() {
                                                    let mut out = write_out
                                                        .lock()
                                                        .unwrap_or_else(|e| e.into_inner());
                                                    if out
                                                        .write_prepared_opt(frame, idx == last_idx)
                                                        .is_err()
                                                    {
                                                        sort_ok = false;
                                                        break;
                                                    }
                                                }
                                            }
                                            sort_ok
                                        }
                                        LiveFrame::Flush(mut marker) => {
                                            let ok = lock_unpoison(&write_out).writer.flush().is_ok();
                                            if ok {
                                                marker.0.take();
                                            }
                                            ok
                                        }
                                        LiveFrame::PumpCursors => {
                                            let flush_cursors = peek.is_none()
                                                && low_prio_q
                                                    .0
                                                    .lock()
                                                    .unwrap_or_else(|e| e.into_inner())
                                                    .0
                                                    .is_empty();
                                            drain_cursors(&mut cursor_batch, flush_cursors)
                                        }
                                        LiveFrame::PumpUpdate => true,
                                    };
                                    if !ok {
                                        batch_ok = false;
                                        break;
                                    }
                                    cur = peek;
                                }
                                if !batch_ok {
                                    break;
                                }
                                if !writer_cursor_mailbox.is_empty() {
                                    let flush_cursors = low_prio_q
                                        .0
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .0
                                        .is_empty();
                                    if !drain_cursors(&mut cursor_batch, flush_cursors) {
                                        break;
                                    }
                                }
                                // 高优通道已排空：穿插发送低优 P2P 更新分片，每发 1 片立即检查是否有新实时协作帧到达
                                let mut slice_ok = true;
                                loop {
                                    if let Ok(hp) = rx.try_recv() {
                                        next_frame = Some(hp);
                                        break;
                                    }
                                    let popped = {
                                        let (lock, cvar) = &*low_prio_q;
                                        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
                                        let item = g.0.pop_front();
                                        let empty = g.0.is_empty();
                                        if item.is_some() {
                                            cvar.notify_one();
                                        }
                                        (item, empty)
                                    };
                                    let (Some(slice), queue_empty) = popped else {
                                        let _ = write_out.lock().unwrap_or_else(|e| e.into_inner()).writer.flush();
                                        break;
                                    };
                                    let ok = {
                                        let mut out = write_out.lock().unwrap_or_else(|e| e.into_inner());
                                        out.write_prepared_opt(&slice, queue_empty).is_ok()
                                    };
                                    if !ok {
                                        slice_ok = false;
                                        break;
                                    }
                                    if queue_empty {
                                        break;
                                    }
                                }
                                if !slice_ok {
                                    break;
                                }
                                if next_frame.is_none() {
                                    next_frame = rx.recv().ok();
                                }
                            }
                        }
                        writer_cursor_mailbox.close();
                        {
                            let (lock, cvar) = &*low_prio_q;
                            let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
                            g.0.clear();
                            g.1 = true;
                            cvar.notify_all();
                        }
                        let _ = write_out.lock().unwrap_or_else(|e| e.into_inner()).writer.get_ref().shutdown(std::net::Shutdown::Both);
                    });

                    let expire_and_broadcast = || {
                        if lock_unpoison(&locks).is_empty() {
                            return;
                        }
                        let dead = lock_unpoison(&locks).expire(now_ms());
                        if dead.is_empty() {
                            return;
                        }
                        let senders = lock_unpoison(&roster).all_senders();
                        for (sheet, row, col, lsite) in dead {
                            if !senders.is_empty() {
                                let _ = host_dispatch.push_priority(Cmd::Deliver(
                                    senders.clone(),
                                    RoomChange::Message(Msg::LockRelease {
                                        site: lsite,
                                        sheet,
                                        row,
                                        col,
                                    }),
                                ));
                            }
                            let _ = evt_tx.send(NetEvent::LockRelease {
                                site: lsite,
                                sheet,
                                row,
                                col,
                            });
                        }
                    };

                    let commit_sort = |batch: Arc<SortBatch>, struct_rev: usize| {
                        if let Some(m) = batch.ops.iter().map(|o| o.ts).max() {
                            host_max_clock.fetch_max(m, Ordering::AcqRel);
                        }
                        update_formula_keys_for_sort(&formula_keys, &batch.ops);
                        let seq = host_watermark.lock().unwrap_or_else(|e| e.into_inner()).record_sort(&batch);
                        let site = batch.plan.site;
                        queue_room_change(&cmd,&roster,Some(site),RoomChange::Sort(batch.clone()));
                        let _ = cmd.send(Cmd::Deliver(vec![tx.clone()],RoomChange::Message(
                            Msg::SortCommitted { first_ts: batch.plan.first_ts })));
                        emit_room_watermark(&cmd, &roster, seq, struct_rev);
                        let _ = evt_tx.send(NetEvent::Sorted(batch));
                    };
                    let mut fallback: Option<SortBatch> = None;
                    let mut hello_site: Option<u32> = None;
                    let mut hello_conn_id: u64 = 0;
                    let mut saw_bye = false;
                    let mut reader = reader;
                    loop {
                        let allow_binary = hello_site.is_some();
                        let frame = if allow_binary {
                            read_wire_frame(&mut reader, MAX_LINE, true)
                        } else {
                            let mut timed = crate::read_deadline::DeadlineReader::new(&mut reader, preauth_deadline);
                            read_wire_frame(&mut timed, MAX_PREAUTH_LINE, false)
                        };
                        let Ok(Some(frame)) = frame else { break };
                        let mut raw_json_line: Option<String> = None;
                        let decoded_msg: Option<Msg> = match frame {
                            WireFrame::Text(line) => match sess.open(&line) {
                                Some(plain) => {
                                    let parsed = serde_json::from_str::<Msg>(&plain).ok();
                                    raw_json_line = Some(plain);
                                    parsed
                                }
                                None => {
                                    if hello_site.is_none() {
                                        let deny = serde_json::to_string(&Msg::Denied {
                                            reason: "口令不正确或客户端不支持加密协作".into(),
                                        }).unwrap();
                                        let _ = tx.send(format!("{CTRL_RAW_LINE_PREFIX}{deny}"));
                                    }
                                    break;
                                }
                            },
                            WireFrame::Binary(body) => match sess.open_binary_frame_owned(body) {
                                Some(sheetcore::wire::DecodedWireFrame::Text(plain)) => {
                                    let parsed = serde_json::from_str::<Msg>(&plain).ok();
                                    raw_json_line = Some(plain);
                                    parsed
                                }
                                Some(sheetcore::wire::DecodedWireFrame::Compact(bytes)) => {
                                    // 零 JSON 转发 P2P 二进制自更新分片：宿主仅校验头部站点号并直投目标低优队列
                                    if let Some(conn_site) = hello_site
                                        && let Some((from_s, to_s)) =
                                            sheetcore::sync::peek_compact_update_slice_target(&bytes)
                                        && from_s == conn_site
                                        && to_s != conn_site
                                        && to_s != host_site_id
                                        && bytes.len() <= 390_000
                                    {
                                        if let Some(target_tx) = roster.lock().unwrap_or_else(|e| e.into_inner()).sender_of(to_s)
                                            && target_tx.is_compact_v3()
                                        {
                                            let payload = sheetcore::wire::prepare_compact_payload(
                                                bytes,
                                                false,
                                            );
                                            let relay_target = target_tx.clone();
                                            let _ = relay_queue.try_relay_with(
                                                to_s,
                                                payload,
                                                |p| target_tx.try_send_update_slice(p),
                                                move || {
                                                    Arc::new(move |p, timeout| {
                                                        relay_target
                                                            .send_update_slice_timeout(p, timeout)
                                                    })
                                                },
                                            );
                                            continue;
                                        }
                                    }
                                    sheetcore::sync::decode_msg_compact(&bytes)
                                }
                                None => break,
                            },
                        };
                        let Some(msg) = decoded_msg else { continue };
                        // 坐标、数量、时间戳越界的报文整条丢弃，不进宿主状态、不转发
                        if !msg.is_within_limits() {
                            continue;
                        }
                        // A connection can introduce itself once. No workbook frames precede Hello.
                        if matches!(msg, Msg::Hello { .. }) != hello_site.is_none() {
                            break;
                        }
                        // Fail before touching the comment map, ACKs, watermark or any shared grid.
                        // Denied terminates optimistic writes, including pending sort/flush waiters.
                        if hello_site.is_some()
                            && let Err(reason) = msg.validate_guest_write(host_max_clock.load(Ordering::Acquire))
                        {
                            let denial = Msg::Denied { reason: reason.into() };
                            let _ = tx.send(serde_json::to_string(&denial).unwrap());
                            break;
                        }
                        match msg {
                            Msg::Hello {
                                site,
                                name,
                                proof: got,
                                doc: _,
                                auth,
                                protocol_gen,
                                min_protocol_gen,
                                base_hash: client_hash,
                                cell_shifts,
                                room_tx,
                                full_tx_overlay,
                                conditional_paste,
                                reorder_tx,
                                table_image_sync,
                                sort_permutation,
                                palette_styles,
                                resume_room,
                                resume_watermark,
                                resume_struct_rev,
                                binary_v3,
                                compact_v3,
                                overlay_unicode_labels,
                                pivot_sync,
                                validation_sync,
                                table_filter_sync,
                            } => {
                                let live_tx = tx.clone();
                                let tx = intro.take().expect("only one introduction");
                                if !proof_matches(&got, &room_key.proof(nonce)) {
                                    let _ = tx.send(IntroFrame::Line(
                                        serde_json::to_string(&Msg::Denied {
                                            reason: "口令不正确".into(),
                                        })
                                        .unwrap(),
                                    ));
                                    break;
                                }
                                let eff_gen = sheetcore::sync::infer_legacy_protocol_gen(
                                    protocol_gen,
                                    reorder_tx,
                                );
                                let eff_min = if min_protocol_gen > 0 {
                                    min_protocol_gen
                                } else {
                                    eff_gen.min(1)
                                };
                                let negotiation =
                                    sheetcore::sync::negotiate_with_current(eff_gen, eff_min);
                                if let Some(reason) =
                                    negotiation.denial_message(sheetcore::sync::ProtocolRole::Host)
                                {
                                    let _ = tx.send(IntroFrame::Line(
                                        serde_json::to_string(&Msg::Denied { reason }).unwrap(),
                                    ));
                                    break;
                                }
                                let caps = sheetcore::sync::ProtocolCapabilities::from_hello_fields(
                                    protocol_gen,
                                    reorder_tx,
                                    cell_shifts,
                                    sort_permutation,
                                    palette_styles,
                                    room_tx,
                                    full_tx_overlay,
                                    conditional_paste,
                                    table_image_sync,
                                    overlay_unicode_labels,
                                    pivot_sync,
                                    validation_sync,
                                    table_filter_sync,
                                    binary_v3,
                                    compact_v3,
                                );
                                can_sort.store(caps.sort_permutation, Ordering::Release);
                                let use_compact_v3 = caps.uses_compact_v3();
                                let use_lz4 = caps.supports_lz4_v3();
                                let use_compact_v8 = caps.supports_compact_perf_v8();
                                peer_compact_flag.store(use_compact_v3, Ordering::Release);
                                live_tx.use_lz4.store(use_lz4, Ordering::Release);
                                live_tx.use_compact_v8.store(use_compact_v8, Ordering::Release);
                                live_tx.palette_styles.store(caps.palette_styles, Ordering::Release);
                                let order = lock_unpoison(&room_order);
                                let (order, shift_intro) = match shift_host.capture_intro(
                                    order,
                                    site,
                                    caps,
                                ) {
                                    Ok(pair) => pair,
                                    Err(reason) => {
                                        let _ = tx.send(IntroFrame::Line(serde_json::to_string(&Msg::Denied { reason }).unwrap()));
                                        break;
                                    }
                                };
                                let admitted =
                                    lock_unpoison(&roster).admit(site, &name, &auth, &stream);
                                let (conn_id, canonical_name, known, evicted_stream) =
                                    match admitted {
                                        Ok(quad) => quad,
                                        Err(reason) => {
                                            let _ = tx.send(IntroFrame::Line(
                                                serde_json::to_string(&Msg::Denied {
                                                    reason: reason.into(),
                                                })
                                                .unwrap(),
                                            ));
                                            break;
                                        }
                                    };
                                if let Some(stale) = evicted_stream {
                                    let _ = stale.shutdown(std::net::Shutdown::Both);
                                }
                                hello_site = Some(site);
                                hello_conn_id = conn_id;
                                lock_unpoison(&roster).set_peer_caps(site, conn_id, caps);
                                // 已认证成员可以长时间不说话（只看不改），取消认证前的读超时
                                let _ = stream.set_read_timeout(None);
                                let color = (site % 7) as u8;
                                let hist = structs.lock().unwrap_or_else(|e| e.into_inner()).clone();
                                let struct_rev = hist.len();
                                let struct_base_rev = hist.base_rev();
                                let wm_snapshot = host_watermark.lock().unwrap_or_else(|e| e.into_inner()).clone();
                                let current_wm = wm_snapshot.seq;
                                let can_resume = !resume_room.is_empty()
                                    && resume_room == room_session_id
                                    && resume_watermark >= 1
                                    && resume_watermark >= wm_snapshot.meta_floor_seq
                                    && resume_watermark <= current_wm
                                    && resume_struct_rev >= struct_base_rev
                                    && resume_struct_rev <= struct_rev
                                    && (resume_struct_rev == struct_rev
                                        || (deque_partition_point(&wm_snapshot.merges, |(s, ..)| {
                                            *s <= resume_watermark
                                        }) == wm_snapshot.merges.len()
                                            && deque_partition_point(
                                                &wm_snapshot.sheet_meta,
                                                |(s, ..)| *s <= resume_watermark,
                                            ) == wm_snapshot.sheet_meta.len()));
                                let checkpoint_match = (!can_resume && !client_hash.is_empty())
                                    .then(|| wm_snapshot.find_checkpoint(&client_hash))
                                    .flatten();
                                let can_checkpoint_delta = !can_resume
                                    && checkpoint_match.is_some_and(|(cp_wm, cp_srev)| {
                                        cp_wm >= 1
                                            && cp_wm >= wm_snapshot.meta_floor_seq
                                            && cp_wm <= current_wm
                                            && cp_srev >= struct_base_rev
                                            && cp_srev <= struct_rev
                                            && (cp_srev == struct_rev
                                                || (deque_partition_point(
                                                    &wm_snapshot.merges,
                                                    |(s, ..)| *s <= cp_wm,
                                                ) == wm_snapshot.merges.len()
                                                    && deque_partition_point(
                                                        &wm_snapshot.sheet_meta,
                                                        |(s, ..)| *s <= cp_wm,
                                                    ) == wm_snapshot.sheet_meta.len()))
                                    });
                                let can_legacy_hash_delta = !can_resume
                                    && !can_checkpoint_delta
                                    && !client_hash.is_empty()
                                    && hist.is_empty()
                                    && *host_base_hash.lock().unwrap_or_else(|e| e.into_inner()) == client_hash;
                                let is_wm_delta = can_resume || can_checkpoint_delta;
                                let (delta_wm, delta_srev) = if can_resume {
                                    (resume_watermark, resume_struct_rev)
                                } else if let Some(pair) = checkpoint_match {
                                    pair
                                } else {
                                    (0, 0)
                                };
                                let is_delta = is_wm_delta || can_legacy_hash_delta;
                                if !is_delta && struct_base_rev > 0 && !caps.full_tx_overlay {
                                    drop(order);
                                    let _ = tx.send(IntroFrame::Line(
                                        serde_json::to_string(&Msg::Denied {
                                            reason: "房间结构变更历史已超出旧版本兼容窗口，请升级客户端后加入".into(),
                                        })
                                        .unwrap(),
                                    ));
                                    break;
                                }

                                // 锁内仅做 O(1) CoW 根指针克隆，绝不在 room_order 锁内遍历百万格！
                                let base_arc = if is_delta {
                                    None
                                } else {
                                    host_baseline.lock().unwrap_or_else(|e| e.into_inner()).clone()
                                };
                                let ops_grid = if can_legacy_hash_delta {
                                    delta_ops.lock().unwrap_or_else(|e| e.into_inner()).clone()
                                } else {
                                    state.lock().unwrap_or_else(|e| e.into_inner()).clone()
                                };
                                let styles_grid = if can_legacy_hash_delta {
                                    delta_styles.lock().unwrap_or_else(|e| e.into_inner()).clone()
                                } else {
                                    styles.lock().unwrap_or_else(|e| e.into_inner()).clone()
                                };
                                let host_clock = host_max_clock.load(Ordering::Acquire).max(1);
                                let site_acked_op_ts =
                                    lock_unpoison(&host_acked_ts).get(&site).copied().unwrap_or(0);
                                let merges: Vec<(usize, u32, u32, u32, u32, bool)> = if is_wm_delta {
                                    Vec::new()
                                } else {
                                    lock_unpoison(&delta_merges).iter().copied().collect()
                                };
                                let meta_items_snap: Vec<(usize, sheetcore::sync::SheetMetaKind)> = if is_wm_delta {
                                    Vec::new()
                                } else {
                                    lock_unpoison(&meta_log).iter().cloned().collect()
                                };
                                let known_ids_snap: Vec<(u32, sheetcore::audit::AuditAuthor)> =
                                    lock_unpoison(&audit_ids)
                                        .iter()
                                        .map(|(&s, a)| (s, a.clone()))
                                        .collect();
                                let audit_sync_snap = lock_unpoison(&audit_sync).clone();
                                expire_and_broadcast();
                                let active_locks: Vec<(usize, u32, u32, u32, String)> =
                                    lock_unpoison(&locks)
                                        .iter()
                                        .map(|((sh, r, c), h)| (sh, r, c, h.site, h.name.clone()))
                                        .collect();
                                let active_cursors: Vec<Cursor> =
                                    lock_unpoison(&cursors).values().cloned().collect();
                                let other_peers = lock_unpoison(&roster).finish_admit(
                                    site,
                                    hello_conn_id,
                                    live_tx,
                                    &stream,
                                );
                                drop(order);
                                preauth_slot.take();

                                #[cfg(test)]
                                {
                                    let hook = after_snapshot.lock().unwrap_or_else(|e| e.into_inner()).take();
                                    if let Some(run) = hook { run(); }
                                }
                                let _ = tx.send(IntroFrame::Line(
                                    serde_json::to_string(&Msg::Welcome {
                                        site,
                                        doc: doc_name.clone(),
                                        peers: known,
                                        protocol_gen: sheetcore::sync::PROTOCOL_GEN_CURRENT,
                                        min_protocol_gen: sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
                                        delta_sync: is_delta,
                                        clock: host_clock,
                                        batch_ops: true,
                                        cell_shifts: true,
                                        room_tx: true,
                                        full_tx_overlay: true,
                                        conditional_paste: true,
                                        reorder_tx: true,
                                        table_image_sync: true,
                                        pivot_sync: true,
                                        validation_sync: true,
                                        table_filter_sync: true,
                                        sort_permutation: true,
                                        structural_ack: true,
                                        thread_changes: true,
                                        palette_styles: true,
                                        room_id: room_session_id.clone(),
                                        watermark: current_wm,
                                        structure_revision: struct_rev,
                                        binary_v3: caps.binary_v3,
                                        compact_v3: use_compact_v3,
                                        acked_op_ts: site_acked_op_ts,
                                    })
                                    .unwrap(),
                                ));
                                // Welcome 仍按 v2 文本行发出；紧随 Welcome 之后切换为协商一致的 v3 流帧（含 Gen 8 LZ4）
                                if use_compact_v8 {
                                    let _ = tx.send(IntroFrame::Line(CTRL_ENABLE_COMPACT_V3_LZ4.to_string()));
                                } else if use_compact_v3 {
                                    let _ = tx.send(IntroFrame::Line(CTRL_ENABLE_COMPACT_V3.to_string()));
                                } else if use_lz4 {
                                    let _ = tx.send(IntroFrame::Line(CTRL_ENABLE_BINARY_V3_LZ4.to_string()));
                                } else if caps.binary_v3 {
                                    let _ = tx.send(IntroFrame::Line(CTRL_ENABLE_BINARY_V3.to_string()));
                                }
                                if canonical_name != name {
                                    let _ = tx.send(IntroFrame::Line(
                                        serde_json::to_string(&Msg::Rename {
                                            site,
                                            name: canonical_name.clone(),
                                        })
                                        .unwrap(),
                                    ));
                                }
                                if is_wm_delta {
                                    if delta_srev > 0 {
                                        let _ = tx.send(IntroFrame::Line(
                                            serde_json::to_string(&Msg::StructureRevision {
                                                revision: delta_srev,
                                            })
                                            .unwrap(),
                                        ));
                                    }
                                    let mut skipped_tombstone = false;
                                    if let Some(iter) = hist.since_iter(delta_srev) {
                                        for &(sh_i, ref op) in iter {
                                            if sh_i >= sheetcore::sync::MAX_SHEET_INDEX {
                                                skipped_tombstone = true;
                                                continue;
                                            }
                                            let _ = tx.send(IntroFrame::Line(
                                                serde_json::to_string(&Msg::Structural {
                                                    site: 0,
                                                    sheet: sh_i,
                                                    op: op.clone(),
                                                })
                                                .unwrap(),
                                            ));
                                        }
                                    }
                                    if skipped_tombstone {
                                        let _ = tx.send(IntroFrame::Line(
                                            serde_json::to_string(&Msg::StructureRevision {
                                                revision: struct_rev,
                                            })
                                            .unwrap(),
                                        ));
                                    }
                                } else if !is_delta && !hist.is_empty() {
                                    if struct_base_rev > 0 {
                                        // Truncated structural history cannot be indexed from rev 0 in
                                        // `Msg::StructuralLog`; full-overlay guests receive exact post-shift
                                        // workbook state and advance straight to `struct_rev`.
                                        let _ = tx.send(IntroFrame::Line(
                                            serde_json::to_string(&Msg::StructureRevision {
                                                revision: struct_rev,
                                            })
                                            .unwrap(),
                                        ));
                                    } else {
                                        let total_hist = hist.len();
                                        let filtered: Vec<_> = hist
                                            .since_iter(0)
                                            .into_iter()
                                            .flatten()
                                            .filter(|(sh_i, _)| *sh_i < sheetcore::sync::MAX_SHEET_INDEX)
                                            .cloned()
                                            .collect();
                                        let had_tombstones = filtered.len() != total_hist;
                                        if std::env::var("SC_DBG").is_ok() {
                                            eprintln!(
                                                "[dbg] 下发结构历史 {} 条（跳过已删表墓碑 {} 条）",
                                                filtered.len(),
                                                total_hist - filtered.len()
                                            );
                                        }
                                        if !filtered.is_empty() {
                                            let _ = tx.send(IntroFrame::Line(
                                                serde_json::to_string(&Msg::StructuralLog { items: filtered }).unwrap(),
                                            ));
                                        }
                                        if had_tombstones {
                                            let _ = tx.send(IntroFrame::Line(
                                                serde_json::to_string(&Msg::StructureRevision {
                                                    revision: struct_rev,
                                                })
                                                .unwrap(),
                                            ));
                                        }
                                    }
                                }
                                // 整行 / 整列默认样式快照（全量握手发全部非零轴样式，水位重连仅发断线期间增量）
                                {
                                    let min_seq = if is_wm_delta {
                                        delta_wm
                                    } else if can_legacy_hash_delta {
                                        1
                                    } else {
                                        0
                                    };
                                    let mut axis_sheets: BTreeSet<usize> = BTreeSet::new();
                                    axis_sheets.extend(wm_snapshot.axis_rows.keys().copied());
                                    axis_sheets.extend(wm_snapshot.axis_cols.keys().copied());
                                    for sh_idx in axis_sheets {
                                        let rows = wm_snapshot
                                            .axis_rows
                                            .get(&sh_idx)
                                            .map(|m| {
                                                m.iter()
                                                    .filter(|(_, (_, seq))| *seq > min_seq)
                                                    .map(|(&r, (st, _))| (r, st.clone()))
                                                    .collect::<Vec<_>>()
                                            })
                                            .unwrap_or_default();
                                        let cols = wm_snapshot
                                            .axis_cols
                                            .get(&sh_idx)
                                            .map(|m| {
                                                m.iter()
                                                    .filter(|(_, (_, seq))| *seq > min_seq)
                                                    .map(|(&c, (st, _))| (c, st.clone()))
                                                    .collect::<Vec<_>>()
                                            })
                                            .unwrap_or_default();
                                        let patch = AxisStylePatch { rows, cols };
                                        if !patch.is_empty() {
                                            let _ = tx.send(IntroFrame::Line(
                                                serde_json::to_string(&Msg::AxisStyleSnapshot {
                                                    sheet: sh_idx,
                                                    patch,
                                                })
                                                .unwrap(),
                                            ));
                                        }
                                    }
                                }
                                let snapshot_profile =
                                    net_snapshot_cache::SnapshotProfile::from_caps(&caps);
                                if is_wm_delta {
                                    // 水位增量重连/检查点入房：按 partition_point 切片 O(log N + Δ) 发送 seq > delta_wm 的变更样式与单元格
                                    let use_seq_log = delta_wm >= wm_snapshot.log_floor_seq;
                                    let mut style_ok = true;
                                    if caps.palette_styles {
                                        let mut emitter = OverlayStylePaletteEmitter::new(use_compact_v3);
                                        if use_seq_log {
                                            for (seq, key) in wm_snapshot.style_log.since(delta_wm) {
                                                if wm_snapshot.style_seqs.get(&key) != Some(&seq) {
                                                    continue;
                                                }
                                                if let Some(st) = styles_grid.get(&key) {
                                                    if !emitter.push(key.0, key.1, key.2, st, &tx) {
                                                        style_ok = false;
                                                        break;
                                                    }
                                                }
                                            }
                                        } else {
                                            for (&key, &seq) in wm_snapshot.style_seqs.range(..) {
                                                if seq <= delta_wm {
                                                    continue;
                                                }
                                                if let Some(st) = styles_grid.get(&key) {
                                                    if !emitter.push(key.0, key.1, key.2, st, &tx) {
                                                        style_ok = false;
                                                        break;
                                                    }
                                                }
                                            }
                                        }
                                        if style_ok && !emitter.flush(&tx) {
                                            style_ok = false;
                                        }
                                    } else {
                                        let mut style_buf = Vec::new();
                                        let mut push_legacy = |key: SeqKey| -> bool {
                                            if let Some(st) = styles_grid.get(&key) {
                                                style_buf.push((key.0, key.1, key.2, st.as_ref().clone()));
                                                if style_buf.len() >= SNAPSHOT_STYLE_CHUNK {
                                                    if !emit_style_snapshot_chunk(&style_buf, false, false, &tx) {
                                                        return false;
                                                    }
                                                    style_buf.clear();
                                                }
                                            }
                                            true
                                        };
                                        if use_seq_log {
                                            for (seq, key) in wm_snapshot.style_log.since(delta_wm) {
                                                if wm_snapshot.style_seqs.get(&key) == Some(&seq)
                                                    && !push_legacy(key)
                                                {
                                                    style_ok = false;
                                                    break;
                                                }
                                            }
                                        } else {
                                            for (&key, &seq) in wm_snapshot.style_seqs.range(..) {
                                                if seq > delta_wm && !push_legacy(key) {
                                                    style_ok = false;
                                                    break;
                                                }
                                            }
                                        }
                                        if style_ok && !emit_style_snapshot_chunk(&style_buf, false, false, &tx) {
                                            style_ok = false;
                                        }
                                    }
                                    if !style_ok {
                                        break;
                                    }
                                    let merge_start = deque_partition_point(
                                        &wm_snapshot.merges,
                                        |(seq, ..)| *seq <= delta_wm,
                                    );
                                    let mut merges_ok = true;
                                    net_snapshot_cache::build_snapshot_merges_iter(
                                        wm_snapshot
                                            .merges
                                            .iter()
                                            .skip(merge_start)
                                            .map(|&(_, msh, r1, c1, r2, c2, on)| {
                                                (msh, r1, c1, r2, c2, on)
                                            }),
                                        snapshot_profile,
                                        &mut |chunk| {
                                            if merges_ok
                                                && tx.send(IntroFrame::Prepared(chunk)).is_err()
                                            {
                                                merges_ok = false;
                                            }
                                        },
                                    );
                                    if !merges_ok {
                                        break;
                                    }
                                    let meta_start = deque_partition_point(
                                        &wm_snapshot.sheet_meta,
                                        |(seq, ..)| *seq <= delta_wm,
                                    );
                                    if meta_start < wm_snapshot.sheet_meta.len() {
                                        let meta_items: Vec<(usize, sheetcore::sync::SheetMetaKind)> =
                                            wm_snapshot
                                                .sheet_meta
                                                .iter()
                                                .skip(meta_start)
                                                .map(|(_, msh, kind)| (*msh, kind.clone()))
                                                .collect();
                                        let _ = tx.send(IntroFrame::Line(
                                            serde_json::to_string(&Msg::SheetMetaSnapshot {
                                                items: meta_items,
                                            })
                                            .unwrap(),
                                        ));
                                    }
                                    let op_chunk_cap = if use_compact_v3 {
                                        SNAPSHOT_COMPACT_OP_CHUNK
                                    } else {
                                        sheetcore::sync::LIVE_OP_BATCH
                                    };
                                    let mut op_refs: Vec<&Op> = Vec::new();
                                    let mut push_op = |key: SeqKey| -> bool {
                                        if let Some(op) = ops_grid.get(&key) {
                                            op_refs.push(op.as_ref());
                                            if op_refs.len() >= op_chunk_cap {
                                                if !send_snapshot_chunk_refs(
                                                    &op_refs,
                                                    use_compact_v3,
                                                    use_compact_v8,
                                                    &tx,
                                                ) {
                                                    return false;
                                                }
                                                op_refs.clear();
                                            }
                                        }
                                        true
                                    };
                                    let mut ops_ok = true;
                                    if use_seq_log {
                                        for (seq, key) in wm_snapshot.op_log.since(delta_wm) {
                                            if wm_snapshot.op_seqs.get(&key) == Some(&seq)
                                                && !push_op(key)
                                            {
                                                ops_ok = false;
                                                break;
                                            }
                                        }
                                    } else {
                                        for (&key, &seq) in wm_snapshot.op_seqs.range(..) {
                                            if seq > delta_wm && !push_op(key) {
                                                ops_ok = false;
                                                break;
                                            }
                                        }
                                    }
                                    if !ops_ok
                                        || !send_snapshot_chunk_refs(
                                            &op_refs,
                                            use_compact_v3,
                                            use_compact_v8,
                                            &tx,
                                        )
                                    {
                                        break;
                                    }
                                    if !shift_intro.send(&tx, use_compact_v8) {
                                        break;
                                    }
                                    let end_ok = if use_compact_v3 {
                                        tx.send(IntroFrame::Compact(
                                            sheetcore::sync::encode_snapshot_ref_compact(&[]),
                                        ))
                                        .is_ok()
                                    } else {
                                        tx.send(IntroFrame::Line(
                                            serde_json::to_string(&Msg::Snapshot { ops: Vec::new() })
                                                .unwrap(),
                                        ))
                                        .is_ok()
                                    };
                                    if !end_ok {
                                        break;
                                    }
                                } else if can_legacy_hash_delta {
                                    // 旧版哈希增量路径：不污染全量快照缓存，复用同档位分片构建器
                                    let mut ok = true;
                                    net_snapshot_cache::build_snapshot_styles_chunks(
                                        None,
                                        &styles_grid,
                                        snapshot_profile,
                                        &mut |chunk| {
                                            if ok && tx.send(IntroFrame::Prepared(chunk)).is_err() {
                                                ok = false;
                                            }
                                        },
                                    );
                                    if !ok {
                                        break;
                                    }
                                    net_snapshot_cache::build_snapshot_merges_chunks(
                                        &merges,
                                        snapshot_profile,
                                        &mut |chunk| {
                                            if ok && tx.send(IntroFrame::Prepared(chunk)).is_err() {
                                                ok = false;
                                            }
                                        },
                                    );
                                    if !ok {
                                        break;
                                    }
                                    if !meta_items_snap.is_empty() {
                                        let _ = tx.send(IntroFrame::Line(
                                            serde_json::to_string(&Msg::SheetMetaSnapshot {
                                                items: meta_items_snap,
                                            })
                                            .unwrap(),
                                        ));
                                    }
                                    net_snapshot_cache::build_snapshot_cells_chunks(
                                        None,
                                        &ops_grid,
                                        snapshot_profile,
                                        false,
                                        &mut |chunk| {
                                            if ok && tx.send(IntroFrame::Prepared(chunk)).is_err() {
                                                ok = false;
                                            }
                                        },
                                    );
                                    if !ok {
                                        break;
                                    }
                                    if !shift_intro.send(&tx, use_compact_v8) {
                                        break;
                                    }
                                    let end_ok = if use_compact_v3 {
                                        tx.send(IntroFrame::Compact(
                                            sheetcore::sync::encode_snapshot_ref_compact(&[]),
                                        ))
                                        .is_ok()
                                    } else {
                                        tx.send(IntroFrame::Line(
                                            serde_json::to_string(&Msg::Snapshot { ops: Vec::new() })
                                                .unwrap(),
                                        ))
                                        .is_ok()
                                    };
                                    if !end_ok {
                                        break;
                                    }
                                } else {
                                    // 全量快照单飞流式共享缓存：多成员并发入房仅遍历/压缩一次，后续成员零 CPU 复用
                                    let styles_key = net_snapshot_cache::SnapshotCacheKey {
                                        kind: net_snapshot_cache::SnapshotKind::Styles,
                                        seed_gen: wm_snapshot.seed_gen,
                                        rev: wm_snapshot.styles_rev,
                                        profile: snapshot_profile,
                                    };
                                    if !snapshot_cache.stream_or_build(
                                        styles_key,
                                        |emit| {
                                            net_snapshot_cache::build_snapshot_styles_chunks(
                                                base_arc.as_deref(),
                                                &styles_grid,
                                                snapshot_profile,
                                                emit,
                                            );
                                        },
                                        |chunk| tx.send(IntroFrame::Prepared(chunk)).is_ok(),
                                    ) {
                                        break;
                                    }
                                    let merges_key = net_snapshot_cache::SnapshotCacheKey {
                                        kind: net_snapshot_cache::SnapshotKind::Merges,
                                        seed_gen: wm_snapshot.seed_gen,
                                        rev: wm_snapshot.merges_rev,
                                        profile: snapshot_profile,
                                    };
                                    if !snapshot_cache.stream_or_build(
                                        merges_key,
                                        |emit| {
                                            net_snapshot_cache::build_snapshot_merges_chunks(
                                                &merges,
                                                snapshot_profile,
                                                emit,
                                            );
                                        },
                                        |chunk| tx.send(IntroFrame::Prepared(chunk)).is_ok(),
                                    ) {
                                        break;
                                    }
                                    if !meta_items_snap.is_empty() {
                                        let _ = tx.send(IntroFrame::Line(
                                            serde_json::to_string(&Msg::SheetMetaSnapshot {
                                                items: meta_items_snap,
                                            })
                                            .unwrap(),
                                        ));
                                    }
                                    let cells_key = net_snapshot_cache::SnapshotCacheKey {
                                        kind: net_snapshot_cache::SnapshotKind::Cells,
                                        seed_gen: wm_snapshot.seed_gen,
                                        rev: wm_snapshot.cells_rev,
                                        profile: snapshot_profile,
                                    };
                                    if !snapshot_cache.stream_or_build(
                                        cells_key,
                                        |emit| {
                                            net_snapshot_cache::build_snapshot_cells_chunks(
                                                base_arc.as_deref(),
                                                &ops_grid,
                                                snapshot_profile,
                                                false,
                                                emit,
                                            );
                                        },
                                        |chunk| tx.send(IntroFrame::Prepared(chunk)).is_ok(),
                                    ) {
                                        break;
                                    }
                                    if !shift_intro.send(&tx, use_compact_v8) {
                                        break;
                                    }
                                    let end_ok = if use_compact_v3 {
                                        tx.send(IntroFrame::Compact(
                                            sheetcore::sync::encode_snapshot_ref_compact(&[]),
                                        ))
                                        .is_ok()
                                    } else {
                                        tx.send(IntroFrame::Line(
                                            serde_json::to_string(&Msg::Snapshot { ops: Vec::new() })
                                                .unwrap(),
                                        ))
                                        .is_ok()
                                    };
                                    if !end_ok {
                                        break;
                                    }
                                }
                                {
                                    // 下发当前所有未过期的单元格编辑租约，确保后加入成员立即看到谁锁了哪格并禁用它
                                    for (sheet, row, col, lsite, lname) in active_locks {
                                        let _ = tx.send(IntroFrame::Line(
                                            serde_json::to_string(&Msg::LockOk {
                                                site: lsite,
                                                name: lname,
                                                sheet,
                                                row,
                                                col,
                                            })
                                            .unwrap(),
                                        ));
                                    }
                                }
                                {
                                    // 下发所有在线成员的实时选区光标，后加入者无需等待对方移动鼠标即可看见同事 ID 标签
                                    for cur in active_cursors {
                                        if cur.site != site {
                                            if use_compact_v3 {
                                                let _ = tx.send(IntroFrame::Compact(
                                                    sheetcore::sync::encode_msg_compact(&Msg::CursorMsg(cur)),
                                                ));
                                            } else {
                                                let _ = tx.send(IntroFrame::Line(
                                                    serde_json::to_string(&Msg::CursorMsg(cur)).unwrap(),
                                                ));
                                            }
                                        }
                                    }
                                }
                                // 补发房间内既有成员的已验证审计身份 + 当前最新防篡改审计日志
                                {
                                    for (psite, au) in known_ids_snap {
                                        let id_msg = Msg::AuditIdentity {
                                            site: psite,
                                            name: au.display_name,
                                            os_user: au.os_user,
                                            machine: au.machine,
                                            pubkey_hex: au.pubkey_hex,
                                            sig_hex: "0".repeat(128),
                                        };
                                        if let Ok(line) = serde_json::to_string(&id_msg) {
                                            let _ = tx.send(IntroFrame::Line(line));
                                        }
                                    }
                                    if let Some(entry) = audit_sync_snap {
                                        let resolved = match entry {
                                            HostAuditSyncEntry::Encoded {
                                                doc_id,
                                                head_seq,
                                                payload_b64,
                                                ..
                                            } => Some((doc_id, head_seq, payload_b64)),
                                            HostAuditSyncEntry::Pending { key, log } => {
                                                log.encode_base64().ok().map(|payload_b64| {
                                                    let doc_id = log.doc_id.clone();
                                                    let head_seq = log.head_seq();
                                                    let mut slot = lock_unpoison(&audit_sync);
                                                    if slot
                                                        .as_ref()
                                                        .is_some_and(|cur| cur.key() == &key)
                                                    {
                                                        *slot = Some(HostAuditSyncEntry::Encoded {
                                                            key,
                                                            doc_id: doc_id.clone(),
                                                            head_seq,
                                                            payload_b64: payload_b64.clone(),
                                                        });
                                                    }
                                                    (doc_id, head_seq, payload_b64)
                                                })
                                            }
                                        };
                                        if let Some((doc_id, head_seq, payload_b64)) = resolved {
                                            let sync_msg = Msg::AuditSync {
                                                doc_id,
                                                head_seq,
                                                payload_b64,
                                            };
                                            if let Ok(line) = serde_json::to_string(&sync_msg) {
                                                let _ = tx.send(IntroFrame::Line(line));
                                            }
                                        }
                                    }
                                }
                                let _ = evt_tx.send(NetEvent::PeerJoined(
                                    site,
                                    canonical_name.clone(),
                                    color,
                                ));
                                if let Some(message) = negotiation.upgrade_notice(
                                    sheetcore::sync::ProtocolRole::Host,
                                    Some(&canonical_name),
                                ) {
                                    *lock_unpoison(&host_protocol_negotiation) = Some(negotiation);
                                    *lock_unpoison(&host_protocol_upgrade_notice) =
                                        Some(message.clone());
                                    let _ = evt_tx.send(NetEvent::ProtocolUpgradeNotice {
                                        negotiation,
                                        message,
                                    });
                                } else {
                                    let mut neg_slot = lock_unpoison(&host_protocol_negotiation);
                                    if neg_slot.is_none() {
                                        *neg_slot = Some(negotiation);
                                    }
                                }
                                let hello = serde_json::to_string(&Msg::Hello {
                                    site,
                                    name: canonical_name,
                                    doc: doc_name.clone(),
                                    proof: String::new(),
                                    auth: String::new(),
                                    protocol_gen: caps.protocol_gen,
                                    min_protocol_gen: eff_min,
                                    base_hash: String::new(),
                                    cell_shifts: caps.cell_shifts,
                                    room_tx: caps.room_tx,
                                    full_tx_overlay: caps.full_tx_overlay,
                                    conditional_paste: caps.conditional_paste,
                                    reorder_tx: caps.reorder_tx,
                                    table_image_sync: caps.table_image_sync,
                                    sort_permutation: false,
                                    palette_styles: false,
                                    resume_room: String::new(),
                                    resume_watermark: 0,
                                    resume_struct_rev: 0,
                                    binary_v3: false,
                                    compact_v3: false,
                                    overlay_unicode_labels: false,
                                    pivot_sync: caps.pivot_sync,
                                    validation_sync: caps.validation_sync,
                                    table_filter_sync: caps.table_filter_sync,
                                })
                                .unwrap();
                                fanout_line_to(&other_peers, hello);
                                drop(base_arc);
                                drop(ops_grid);
                                drop(styles_grid);
                                drop(wm_snapshot);
                                drop(hist);
                                drop(tx);
                                crate::recalc_sched::collect_current_thread_heap();
                            }
                            Msg::CellShiftAck {site,seq} => {
                                if hello_site!=Some(site) {break;}
                                let _order=lock_unpoison(&room_order);
                                shift_host.ack(site,hello_conn_id,seq);
                            }
                            Msg::CellShiftRequest { site, id, phase, revision, patch } => {
                                if hello_site != Some(site) { break; }
                                if let Err(reason) = shift_host.validate_and_commit(site,id,phase,revision,patch,Some(hello_conn_id)) {
                                    let _ = host_dispatch.push_priority(Cmd::Deliver(vec![tx.clone()],RoomChange::Message(Msg::CellShiftRejected {id,phase,reason})));
                                }
                            }
                            Msg::RoomTxAck { site, seq } => {
                                if hello_site != Some(site) { break; }
                                let _order = lock_unpoison(&room_order);
                                shift_host.ack(site, hello_conn_id, seq);
                            }
                            Msg::RoomTxRequest { site, id, phase, revision, patch } => {
                                if hello_site != Some(site) { break; }
                                if let Err(reason) = shift_host.validate_and_commit_room_tx(site, id, phase, revision, patch, Some(hello_conn_id)) {
                                    let _ = host_dispatch.push_priority(Cmd::Deliver(vec![tx.clone()], RoomChange::Message(Msg::RoomTxRejected { id, phase, reason })));
                                }
                            }
                            Msg::PivotSyncAck { site, seq } => {
                                if hello_site != Some(site) { break; }
                                let _order = lock_unpoison(&room_order);
                                shift_host.ack(site, hello_conn_id, seq);
                            }
                            Msg::PivotSyncRequest { site, id, revision, patch } => {
                                if hello_site != Some(site) { break; }
                                if let Err(reason) = shift_host.validate_and_commit_pivot_sync(site, id, revision, patch, Some(hello_conn_id)) {
                                    let _ = host_dispatch.push_priority(Cmd::Deliver(vec![tx.clone()], RoomChange::Message(Msg::PivotSyncRejected { id, reason })));
                                }
                            }
                            Msg::SortReply { first_ts, outcome } if can_sort.load(Ordering::Acquire) => {
                                let _ = ack_tx.send((first_ts,outcome));
                            }
                            Msg::SortRepairDone { first_ts } if can_sort.load(Ordering::Acquire) => {
                                let _order = room_order.lock().unwrap_or_else(|e| e.into_inner());
                                let _ = cmd.send(Cmd::Deliver(vec![tx.clone()],RoomChange::Message(Msg::SortRepairDone { first_ts })));
                            }
                            Msg::SortData { first_ts, items } if can_sort.load(Ordering::Acquire) => {
                                let Some(batch) = fallback.as_mut() else { break };
                                let plan = &batch.plan;
                                let (r1,c1,r2,c2) = plan.region;
                                if first_ts != plan.first_ts { break; }
                                if !items.is_empty() {
                                    let area = u64::from(r2-r1+1) * u64::from(c2-c1+1);
                                    if (batch.ops.len()+items.len()) as u64 > area { break; }
                                    if items.iter().enumerate().any(|(i,(op,_))| op.site!=plan.site || op.sheet!=plan.sheet
                                        || !(r1..=r2).contains(&op.row) || !(c1..=c2).contains(&op.col)
                                        || op.ts != first_ts+(batch.ops.len()+i) as u64) { break; }
                                    for (op,style) in items {
                                        if let Some(style) = style { batch.styles.push((op.row,op.col,style)); }
                                        batch.ops.push(Arc::new(op));
                                    }
                                    continue;
                                }
                                let batch = fallback.take().unwrap();
                                if batch.offer().digest != batch.plan.digest { break; }
                                let batch = Arc::new(batch);
                                for attempt in 0..3 {
                                    let axis_snap = host_watermark.lock().unwrap_or_else(|e| e.into_inner()).axis_styles_snapshot();
                                    materialize_shared_baseline(&host_baseline);
                                    let current = RoomGrids::capture(&host_baseline,axis_snap,&state,&delta_ops,&styles,&delta_styles);
                                    let next = current.apply(&batch);
                                    let _order = room_order.lock().unwrap_or_else(|e| e.into_inner());
                                    let history = structs.lock().unwrap_or_else(|e| e.into_inner());
                                    let leases = locks.lock().unwrap_or_else(|e| e.into_inner());
                                    let sheet = batch.plan.sheet;
                                    let allowed = !shift_host.needs_ack(batch.plan.site, hello_conn_id)
                                        && history
                                            .since_iter(batch.plan.structural_revision)
                                            .is_some_and(|mut edits| edits.all(|(s, _)| *s != sheet))
                                        && leases.conflicts_rect(sheet,r1,c1,r2,c2,batch.plan.site,now_ms()).is_none();
                                    if allowed && current.publish(&next,&state,&delta_ops,&styles,&delta_styles) {
                                        commit_sort(batch.clone(), history.len());
                                        break;
                                    }
                                    if !allowed || attempt == 2 {
                                        let later = history
                                            .since_vec(batch.plan.structural_revision)
                                            .unwrap_or_default();
                                        let axis_now = host_watermark.lock().unwrap_or_else(|e| e.into_inner()).axis_styles_snapshot();
                                        let correction = SortCorrection::capture(batch.clone(),&host_baseline,axis_now,&state,&styles,&later);
                                        let _ = cmd.send(Cmd::Deliver(vec![tx.clone()],RoomChange::Correction(correction)));
                                        break;
                                    }
                                }
                            }
                            Msg::SortRepairRequest { sheet, first_ts, structural_revision, keys } if can_sort.load(Ordering::Acquire) => {
                                let _order = room_order.lock().unwrap_or_else(|e| e.into_inner());
                                let history = structs.lock().unwrap_or_else(|e| e.into_inner());
                                if structural_revision < history.base_rev() {
                                    let _ = host_dispatch.push_priority(Cmd::Deliver(
                                        vec![tx.clone()],
                                        RoomChange::Message(Msg::CellShiftResync),
                                    ));
                                    continue;
                                }
                                let edits = history.since_vec(structural_revision).unwrap_or_default();
                                if structural_revision > history.len() {
                                    let msg = Msg::StructureRevision { revision: history.len() };
                                    let _ = cmd.send(Cmd::Deliver(vec![tx.clone()],RoomChange::Message(msg)));
                                }
                                let base_arc = host_baseline.lock().unwrap_or_else(|e| e.into_inner()).clone();
                                let axis_snap = host_watermark.lock().unwrap_or_else(|e| e.into_inner()).axis_styles_snapshot();
                                let items = sort_repairs(base_arc.as_deref(),&axis_snap,&state.lock().unwrap_or_else(|e| e.into_inner()),&styles.lock().unwrap_or_else(|e| e.into_inner()),sheet,first_ts,keys,&edits);
                                let _ = cmd.send(Cmd::Deliver(vec![tx.clone()],RoomChange::Message(Msg::SortRepairs {sheet,first_ts,items})));
                            }
                            Msg::SortPermutation(plan) if can_sort.load(Ordering::Acquire) => {
                                let Some(site) = hello_site else { break };
                                if plan.site != site { break; }
                                let (r1,c1,r2,c2) = plan.region;
                                let axis_snap = host_watermark.lock().unwrap_or_else(|e| e.into_inner()).axis_styles_snapshot();
                                materialize_shared_baseline(&host_baseline);
                                let current = RoomGrids::capture(&host_baseline,axis_snap,&state,&delta_ops,&styles,&delta_styles);
                                let same_frame = structs.lock().unwrap_or_else(|e| e.into_inner()).since_iter(plan.structural_revision)
                                    .is_some_and(|mut later| later.all(|(s,_)| *s != plan.sheet));
                                let permitted = same_frame && locks.lock().unwrap_or_else(|e| e.into_inner())
                                    .conflicts_rect(plan.sheet,r1,c1,r2,c2,site,now_ms()).is_none();
                                let candidate = permitted.then(|| current.expand(&plan)).flatten().map(Arc::new);
                                let next = candidate.as_ref().map(|batch| current.apply(batch));
                                #[cfg(test)]
                                if let Some(hook) = before_sort_commit.lock().unwrap_or_else(|e| e.into_inner()).take() { hook(); }
                                let order = room_order.lock().unwrap_or_else(|e| e.into_inner());
                                let history = structs.lock().unwrap_or_else(|e| e.into_inner());
                                let leases = locks.lock().unwrap_or_else(|e| e.into_inner());
                                let allowed = !shift_host.needs_ack(site, hello_conn_id) && history.since_iter(plan.structural_revision)
                                    .is_some_and(|mut later| !later.any(|(s,_)| *s==plan.sheet))
                                    && leases.conflicts_rect(plan.sheet,r1,c1,r2,c2,site,now_ms()).is_none();
                                let outcome = if !allowed {
                                    if plan.structural_revision > history.len() {
                                        let msg = Msg::StructureRevision { revision: history.len() };
                                        let _ = cmd.send(Cmd::Deliver(vec![tx.clone()],RoomChange::Message(msg)));
                                    }
                                    SortResponse::Locked { structural_revision: plan.structural_revision.min(history.len()) }
                                } else if let (Some(batch),Some(next)) = (&candidate,&next)
                                    && current.publish(next,&state,&delta_ops,&styles,&delta_styles) {
                                    commit_sort(batch.clone(), history.len());
                                    SortResponse::Accepted
                                } else {
                                    fallback = Some(SortBatch::new(plan.clone(),Vec::new(),Vec::new()));
                                    SortResponse::NeedCells
                                };
                                drop(leases);
                                drop(history);
                                drop(order);
                                #[cfg(test)]
                                if let Some(hook) = before_sort_reply.lock().unwrap_or_else(|e| e.into_inner()).take() { hook(); }
                                let reply = serde_json::to_string(&Msg::SortReply { first_ts: plan.first_ts, outcome }).unwrap();
                                let mut out = output.lock().unwrap_or_else(|e| e.into_inner());
                                if out.write_plain(&reply).is_err() { break; }
                            }
                            message @ (Msg::Op(_) | Msg::Ops { .. }) => {
                                let Some(conn_site) = hello_site else { break };
                                let mut ops = match message {
                                    Msg::Op(op) => vec![op],
                                    Msg::Ops { ops } => ops,
                                    _ => unreachable!(),
                                };
                                if ops.iter().any(|op| op.site != conn_site) { continue; }
                                let _order = room_order.lock().unwrap_or_else(|e| e.into_inner());
                                expire_and_broadcast();
                                let lt = locks.lock().unwrap_or_else(|e| e.into_inner());
                                let stale=shift_host.needs_ack(conn_site,hello_conn_id);
                                let received_ts=ops.iter().map(|op|op.ts).max().unwrap_or(0);
                                if !lt.is_empty() || stale {
                                    let now = now_ms();
                                    ops.retain(|op| {
                                        let holder = lt.holder_other(op.sheet, op.row, op.col, conn_site, now);
                                        if !stale && holder.is_none() {return true;}
                                        let prev = latest_cell_op(Some(&host_baseline), &state, op.sheet, op.row, op.col);
                                        let deny = Msg::WriteDeny {
                                            holder: holder.map_or(0,|h|h.site),
                                            holder_name: holder.map_or_else(||"工作表位置已变更".to_string(),|h|h.name.clone()),
                                            sheet: op.sheet, row: op.row, col: op.col,
                                            revert_ops: vec![(op.row, op.col, prev)],
                                            revert_styles: Vec::new(), revert_axis_styles: None, revert_merge: None,
                                        };
                                        let _ = host_dispatch.push_priority(Cmd::Deliver(vec![tx.clone()], RoomChange::Message(deny)));
                                        false
                                    });
                                }
                                drop(lt);
                                if ops.is_empty() {
                                    if stale && received_ts>0 {
                                        let mut acks=lock_unpoison(&host_acked_ts);
                                        let entry=acks.entry(conn_site).or_insert(0); *entry=(*entry).max(received_ts);
                                        emit_room_watermark_ack(&cmd,&roster,lock_unpoison(&host_watermark).seq,lock_unpoison(&structs).len(),conn_site,received_ts);
                                    }
                                    continue;
                                }
                                let ack_max_ts = ops.iter().map(|o| o.ts).max().unwrap_or(0);
                                if ack_max_ts > 0 {
                                    let mut acks = lock_unpoison(&host_acked_ts);
                                    let entry = acks.entry(conn_site).or_insert(0);
                                    if ack_max_ts > *entry {
                                        *entry = ack_max_ts;
                                    }
                                }
                                let shared: Vec<Arc<Op>> = ops.iter().cloned().map(Arc::new).collect();
                                let touched_formula = update_host_shared_ops(&state, &delta_ops, &formula_keys, &host_max_clock, shared.iter().cloned());
                                let seq = host_watermark.lock().unwrap_or_else(|e| e.into_inner()).record_ops_with_overlay(shared.iter().map(Arc::as_ref), touched_formula);
                                let struct_rev = structs.lock().unwrap_or_else(|e| e.into_inner()).len();
                                queue_room_change(&cmd, &roster, Some(conn_site), RoomChange::SharedCells(shared));
                                emit_room_watermark_ack(&cmd, &roster, seq, struct_rev, conn_site, ack_max_ts);
                                let _ = evt_tx.send(NetEvent::Ops(ops));
                            }
                            Msg::CursorMsg(mut c) => {
                                let Some(conn_site) = hello_site else { break };
                                if c.site != conn_site {
                                    continue;
                                }
                                // Ephemeral presence updates bypass both `room_order` and `HostDispatchQueue`:
                                // single-lock roster lookup + direct per-peer `PeerCursorMailbox` coalescing.
                                c.site = conn_site;
                                c.color = (conn_site % 7) as u8;
                                let (auth_name, peers_snap) =
                                    lock_unpoison(&roster).cursor_route(conn_site);
                                c.name = auth_name.to_string();
                                lock_unpoison(&cursors).insert(conn_site, c.clone());
                                deliver_cursor_to_peers(conn_site, &c, &peers_snap);
                                let _ = evt_tx.send_cursor(NetEvent::Cursor(c));
                            }
                            Msg::Rename { site, name } => {
                                let Some(conn_site) = hello_site else { break };
                                if site != conn_site {
                                    continue;
                                }
                                let _order = lock_unpoison(&room_order);
                                let (canonical, others) = {
                                    let mut r = lock_unpoison(&roster);
                                    let canonical = r.rename_member(conn_site, &name);
                                    let others = r.other_senders(Some(conn_site));
                                    (canonical, others)
                                };
                                lock_unpoison(&locks).rename_site(conn_site, &canonical);
                                if let Some(cur) = lock_unpoison(&cursors).get_mut(&conn_site) {
                                    cur.name = canonical.clone();
                                }
                                let rename_msg = Msg::Rename {
                                    site: conn_site,
                                    name: canonical.clone(),
                                };
                                let mut targets = others;
                                if canonical != name {
                                    targets.push(tx.clone());
                                }
                                if !targets.is_empty() {
                                    let _ = cmd.send(Cmd::Deliver(
                                        targets,
                                        RoomChange::Message(rename_msg),
                                    ));
                                }
                                let _ = evt_tx.send(NetEvent::PeerRenamed(conn_site, canonical));
                            }
                            request @ (Msg::Structural { .. } | Msg::StructuralRequest { .. }) => {
                                let (site,sheet,op,revision) = match request {
                                    Msg::Structural { site,sheet,op } => (site,sheet,op,None),
                                    Msg::StructuralRequest { site,sheet,op,revision } => (site,sheet,op,Some(revision)),
                                    _ => unreachable!(),
                                };
                                let Some(conn_site) = hello_site else { break };
                                if site != conn_site {
                                    continue;
                                }
                                let mut attempts = 0usize;
                                loop {
                                    attempts += 1;
                                    let mut order = room_order.lock().unwrap_or_else(|e| e.into_inner());
                                    if revision.is_some_and(|rev| {
                                        structs.lock().unwrap_or_else(|e| e.into_inner()).since_iter(rev)
                                            .is_none_or(|mut later| later.any(|(s,_)| *s==sheet))
                                    }) {
                                        let revision = structs.lock().unwrap_or_else(|e| e.into_inner()).len();
                                        let _ = host_dispatch.push_priority(Cmd::Deliver(vec![tx.clone()],RoomChange::Message(Msg::StructureRevision { revision })));
                                        let msg = Msg::StructuralRejected { reason: "工作表结构已变更，请重新执行插删操作".into() };
                                        let _ = host_dispatch.push_priority(Cmd::Deliver(vec![tx.clone()],RoomChange::Message(msg)));
                                        break;
                                    }
                                    expire_and_broadcast();
                                    let conflict = locks
                                        .lock()
                                        .unwrap()
                                        .conflicts_structural(sheet, &op, conn_site, now_ms())
                                        .map(|((r, c), h)| (h.site, h.name.clone(), r, c));
                                    let conflict = conflict.or_else(|| shift_host.needs_ack(conn_site, hello_conn_id).then(|| {
                                        let (row, col) = structural_anchor(&op);
                                        (0, "工作表位置已变更".into(), row, col)
                                    }));
                                    if let Some((holder, holder_name, row, col)) = conflict {
                                        if revision.is_some() {
                                            let reason = if holder == 0 { format!("{holder_name}，请重新执行{}", op.label()) }
                                                else { format!("{holder_name} 正在编辑 {}，宿主未执行{}",sheetcore::model::cell_name(row,col),op.label()) };
                                            let _ = host_dispatch.push_priority(Cmd::Deliver(vec![tx.clone()],RoomChange::Message(Msg::StructuralRejected { reason })));
                                            break;
                                        }
                                        let _ = host_dispatch.push_priority(Cmd::Deliver(
                                            vec![tx.clone()],
                                            RoomChange::Message(Msg::LockDeny {
                                                site: conn_site,
                                                sheet,
                                                row,
                                                col,
                                                holder,
                                                holder_name,
                                            }),
                                        ));
                                        break;
                                    }
                                    if shift_host.has_app.load(Ordering::Acquire) {
                                        let observed_wm = host_watermark.lock().unwrap_or_else(|e| e.into_inner()).seq;
                                        let observed_rev = structs.lock().unwrap_or_else(|e| e.into_inner()).len();
                                        let (reply_tx, reply_rx) = channel();
                                        if evt_tx
                                            .send(NetEvent::CheckStructural {
                                                sheet,
                                                op: op.clone(),
                                                reply: reply_tx,
                                            })
                                            .is_err()
                                        {
                                            let _ = host_dispatch.push_priority(Cmd::Deliver(
                                                vec![tx.clone()],
                                                RoomChange::Message(Msg::StructuralRejected { reason: "宿主已关闭".into() }),
                                            ));
                                            break;
                                        }
                                        drop(order);
                                        let check_res = match reply_rx.recv_timeout(Duration::from_secs(12)) {
                                            Ok(res) => res,
                                            Err(_) => Err("宿主未能及时核对工作簿，请重试".into()),
                                        };
                                        if let Err(reason) = check_res {
                                            let _ = host_dispatch.push_priority(Cmd::Deliver(
                                                vec![tx.clone()],
                                                RoomChange::Message(Msg::StructuralRejected { reason }),
                                            ));
                                            break;
                                        }
                                        order = room_order.lock().unwrap_or_else(|e| e.into_inner());
                                        let rev_changed = structs.lock().unwrap_or_else(|e| e.into_inner()).len() != observed_rev;
                                        let wm_changed = host_watermark.lock().unwrap_or_else(|e| e.into_inner()).seq != observed_wm;
                                        if rev_changed || wm_changed {
                                            drop(order);
                                            if attempts < 2 {
                                                continue;
                                            }
                                            let _ = host_dispatch.push_priority(Cmd::Deliver(
                                                vec![tx.clone()],
                                                RoomChange::Message(Msg::StructuralRejected {
                                                    reason: "核对期间工作簿已有新编辑，请重新执行插删操作".into(),
                                                }),
                                            ));
                                            break;
                                        }
                                        expire_and_broadcast();
                                        let post_conflict = locks
                                            .lock()
                                            .unwrap()
                                            .conflicts_structural(sheet, &op, conn_site, now_ms())
                                            .map(|((r, c), h)| (h.site, h.name.clone(), r, c))
                                            .or_else(|| shift_host.needs_ack(conn_site, hello_conn_id).then(|| {
                                                let (row, col) = structural_anchor(&op);
                                                (0, "工作表位置已变更".into(), row, col)
                                            }));
                                        if let Some((holder, holder_name, row, col)) = post_conflict {
                                            let reason = if holder == 0 {
                                                format!("{holder_name}，请重新执行{}", op.label())
                                            } else {
                                                format!("{holder_name} 正在编辑 {}，宿主未执行{}", sheetcore::model::cell_name(row, col), op.label())
                                            };
                                            let _ = host_dispatch.push_priority(Cmd::Deliver(vec![tx.clone()], RoomChange::Message(Msg::StructuralRejected { reason })));
                                            break;
                                        }
                                    } else if let Some(reason) = host_structural_tail_overflow(
                                        &host_baseline,
                                        &state,
                                        &styles,
                                        &delta_merges,
                                        &host_threads,
                                        &host_watermark,
                                        sheet,
                                        &op,
                                    ) {
                                        let _ = host_dispatch.push_priority(Cmd::Deliver(
                                            vec![tx.clone()],
                                            RoomChange::Message(Msg::StructuralRejected { reason }),
                                        ));
                                        break;
                                    }
                                    shift_state(&host_baseline, &formula_keys, &state, &delta_ops, &host_base_hash, &styles, &delta_styles, &locks, &cursors, &sheet_names.lock().unwrap_or_else(|e| e.into_inner()), sheet, &op);
                                    shift_delta_merges(&delta_merges, sheet, &op);
                                    shift_host_threads(&host_threads, sheet, &op);
                                    let struct_rev = {
                                        let mut h = structs.lock().unwrap_or_else(|e| e.into_inner());
                                        h.push((sheet, op.clone()));
                                        h.len()
                                    };
                                    let seq = host_watermark.lock().unwrap_or_else(|e| e.into_inner()).shift_structural(sheet, &op);
                                    queue_room_change(&cmd, &roster, revision.is_none().then_some(conn_site), RoomChange::Message(Msg::Structural {
                                        site: conn_site,
                                        sheet,
                                        op: op.clone(),
                                    }));
                                    emit_room_watermark(&cmd, &roster, seq, struct_rev);
                                    let _ = evt_tx.send(NetEvent::Structural {
                                        site: conn_site,
                                        sheet,
                                        op,
                                    });
                                    drop(order);
                                    break;
                                }
                            }
                            Msg::StylePaletteOp { site, sheet, ts, palette, items } => {
                                let Some(conn_site) = hello_site else { break };
                                if site != conn_site {
                                    continue;
                                }
                                let _order = room_order.lock().unwrap_or_else(|e| e.into_inner());
                                expire_and_broadcast();
                                let conflict = {
                                    let now = now_ms();
                                    let lt = locks.lock().unwrap_or_else(|e| e.into_inner());
                                    if lt.is_empty()
                                        || (items.len() > lt.len().saturating_mul(4)
                                            && !lt.iter().any(|((sh, _, _), h)| {
                                                sh == sheet
                                                    && h.site != conn_site
                                                    && now.saturating_sub(h.at_ms) < lt.ttl_ms
                                            }))
                                    {
                                        None
                                    } else {
                                        items.iter().find_map(|(r, c, _)| {
                                            lt.holder_other(sheet, *r, *c, conn_site, now)
                                                .map(|h| (h.site, h.name.clone(), *r, *c))
                                        })
                                    }
                                };
                                let conflict = conflict.or_else(|| shift_host.needs_ack(conn_site, hello_conn_id).then(|| {
                                    let (row, col) = items.first().map(|&(r, c, _)| (r, c)).unwrap_or_default();
                                    (0, "工作表位置已变更".into(), row, col)
                                }));
                                if let Some((holder, holder_name, row, col)) = conflict {
                                    let axis_snap = host_watermark.lock().unwrap_or_else(|e| e.into_inner()).axis_styles_snapshot();
                                    let revert_styles: Vec<_> = items
                                        .iter()
                                        .map(|(r, c, _)| {
                                            (
                                                *r,
                                                *c,
                                                latest_cell_style(
                                                    Some(&host_baseline), Some(&axis_snap),
                                                    &styles, Some(&delta_styles), sheet, *r, *c,
                                                ),
                                            )
                                        })
                                        .collect();
                                    let deny = Msg::WriteDeny {
                                        holder, holder_name, sheet, row, col,
                                        revert_ops: Vec::new(), revert_styles, revert_axis_styles: None, revert_merge: None,
                                    };
                                    let _ = host_dispatch.push_priority(Cmd::Deliver(vec![tx.clone()], RoomChange::Message(deny)));
                                    continue;
                                }
                                // 直接按调色板写入宿主共享样式并原样透传 `StylePaletteOp`，彻底消除 decode -> re-encode 与逐格哈希！
                                update_host_palette_styles(&styles, &delta_styles, sheet, &palette, &items);
                                let seq = host_watermark
                                    .lock()
                                    .unwrap()
                                    .record_style_coords(sheet, items.iter().map(|&(r, c, _)| (r, c)));
                                let struct_rev = structs.lock().unwrap_or_else(|e| e.into_inner()).len();
                                let exclude = (!can_sort.load(Ordering::Acquire)).then_some(conn_site);
                                let net_ev = if items.len() > STYLE_PALETTE_EVENT_THRESHOLD {
                                    // Preserve compact palette representation for large batches:
                                    // eliminates 200k per-cell `CellStyle::clone()` under `room_order`.
                                    NetEvent::StylePalette {
                                        site: conn_site,
                                        sheet,
                                        palette: palette.clone(),
                                        items: items.clone(),
                                        snapshot: false,
                                    }
                                } else {
                                    let ev: Vec<(usize, u32, u32, sheetcore::style::CellStyle)> = items
                                        .iter()
                                        .filter_map(|&(r, c, idx)| {
                                            palette
                                                .get(idx as usize)
                                                .map(|st| (sheet, r, c, st.clone()))
                                        })
                                        .collect();
                                    NetEvent::Styles {
                                        site: conn_site,
                                        items: ev,
                                        snapshot: false,
                                    }
                                };
                                let fwd_msg = Msg::StylePaletteOp {
                                    site: conn_site,
                                    sheet,
                                    ts,
                                    palette,
                                    items,
                                };
                                queue_room_change(&cmd, &roster, exclude, RoomChange::Message(fwd_msg));
                                emit_room_watermark(&cmd, &roster, seq, struct_rev);
                                let _ = evt_tx.send(net_ev);
                            }
                            Msg::StyleOp { site, sheet, ts, items } => {
                                let Some(conn_site) = hello_site else { break };
                                if site != conn_site {
                                    continue;
                                }
                                // 调色板哈希与去重移出全局 room_order 锁，避免大批量样式重编码阻塞房间仲裁
                                let pre_encoded_palette = (items.len() > 1)
                                    .then(|| sheetcore::sync::encode_style_palette(&items));
                                let _order = room_order.lock().unwrap_or_else(|e| e.into_inner());
                                expire_and_broadcast();
                                let conflict = {
                                    let now = now_ms();
                                    let lt = locks.lock().unwrap_or_else(|e| e.into_inner());
                                    if lt.is_empty()
                                        || (items.len() > lt.len().saturating_mul(4)
                                            && !lt.iter().any(|((sh, _, _), h)| {
                                                sh == sheet
                                                    && h.site != conn_site
                                                    && now.saturating_sub(h.at_ms) < lt.ttl_ms
                                            }))
                                    {
                                        None
                                    } else {
                                        items.iter().find_map(|(r, c, _)| {
                                            lt.holder_other(sheet, *r, *c, conn_site, now)
                                                .map(|h| (h.site, h.name.clone(), *r, *c))
                                        })
                                    }
                                };
                                let conflict = conflict.or_else(|| shift_host.needs_ack(conn_site, hello_conn_id).then(|| {
                                    let (row, col) = items.first().map(|&(r, c, _)| (r, c)).unwrap_or_default();
                                    (0, "工作表位置已变更".into(), row, col)
                                }));
                                if let Some((holder, holder_name, row, col)) = conflict {
                                    let axis_snap = host_watermark.lock().unwrap_or_else(|e| e.into_inner()).axis_styles_snapshot();
                                    let revert_styles: Vec<_> = items
                                        .iter()
                                        .map(|(r, c, _)| {
                                            (
                                                *r,
                                                *c,
                                                latest_cell_style(
                                                    Some(&host_baseline), Some(&axis_snap),
                                                    &styles, Some(&delta_styles), sheet, *r, *c,
                                                ),
                                            )
                                        })
                                        .collect();
                                    // A conflict can also return large existing styles. The host
                                    // has rejected the entire request before sending any rollback.
                                    let deny = Msg::WriteDeny {
                                        holder, holder_name, sheet, row, col,
                                        revert_ops: Vec::new(), revert_styles, revert_axis_styles: None, revert_merge: None,
                                    };
                                    let _ = host_dispatch.push_priority(Cmd::Deliver(vec![tx.clone()], RoomChange::Message(deny)));
                                    continue;
                                }
                                update_host_styles(&styles, &delta_styles, sheet, &items);
                                let seq = host_watermark.lock().unwrap_or_else(|e| e.into_inner()).record_styles(sheet, &items);
                                let struct_rev = structs.lock().unwrap_or_else(|e| e.into_inner()).len();
                                let exclude = (!can_sort.load(Ordering::Acquire)).then_some(conn_site);
                                let fwd_msg = if let Some((palette, encoded)) = pre_encoded_palette {
                                    Msg::StylePaletteOp {
                                        site: conn_site,
                                        sheet,
                                        ts,
                                        palette,
                                        items: encoded,
                                    }
                                } else {
                                    Msg::StyleOp {
                                        site: conn_site,
                                        sheet,
                                        ts,
                                        items: items.clone(),
                                    }
                                };
                                queue_room_change(&cmd, &roster, exclude, RoomChange::Message(fwd_msg));
                                emit_room_watermark(&cmd, &roster, seq, struct_rev);
                                let ev: Vec<(usize, u32, u32, sheetcore::style::CellStyle)> =
                                    items.into_iter().map(|(r, c, s)| (sheet, r, c, s)).collect();
                                let _ = evt_tx.send(NetEvent::Styles {
                                    site: conn_site,
                                    items: ev,
                                    snapshot: false,
                                });
                            }
                            Msg::AxisStyleOp { site, sheet, ts, patch } => {
                                let Some(conn_site) = hello_site else { break };
                                if site != conn_site || patch.is_empty() {
                                    continue;
                                }
                                let _order = room_order.lock().unwrap_or_else(|e| e.into_inner());
                                expire_and_broadcast();
                                let conflict = {
                                    let now = now_ms();
                                    let lt = locks.lock().unwrap_or_else(|e| e.into_inner());
                                    lt.iter().find_map(|((sh, r, c), h)| {
                                        if sh != sheet
                                            || h.site == conn_site
                                            || now.saturating_sub(h.at_ms) >= lt.ttl_ms
                                        {
                                            return None;
                                        }
                                        let hit_row = patch.rows.iter().any(|(pr, _)| *pr == r);
                                        let hit_col = patch.cols.iter().any(|(pc, _)| *pc == c);
                                        (hit_row || hit_col).then(|| (h.site, h.name.clone(), r, c))
                                    })
                                };
                                let conflict = conflict.or_else(|| shift_host.needs_ack(conn_site, hello_conn_id).then(|| {
                                    let (row, col) = patch.rows.first().map(|(r, _)| (*r, 0)).or_else(|| patch.cols.first().map(|(c, _)| (0, *c))).unwrap_or_default();
                                    (0, "工作表位置已变更".into(), row, col)
                                }));
                                if let Some((holder, holder_name, row, col)) = conflict {
                                    let revert_axis_styles = Some(
                                        host_watermark
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner())
                                            .authoritative_axis_revert(sheet, &patch),
                                    );
                                    let _ = host_dispatch.push_priority(Cmd::Deliver(
                                        vec![tx.clone()],
                                        RoomChange::Message(Msg::WriteDeny {
                                            holder,
                                            holder_name,
                                            sheet,
                                            row,
                                            col,
                                            revert_ops: Vec::new(),
                                            revert_styles: Vec::new(),
                                            revert_axis_styles,
                                            revert_merge: None,
                                        }),
                                    ));
                                    continue;
                                }
                                let seq = host_watermark.lock().unwrap_or_else(|e| e.into_inner()).record_axis(sheet, &patch);
                                let struct_rev = structs.lock().unwrap_or_else(|e| e.into_inner()).len();
                                let exclude = (!can_sort.load(Ordering::Acquire)).then_some(conn_site);
                                queue_room_change(
                                    &cmd,
                                    &roster,
                                    exclude,
                                    RoomChange::Message(Msg::AxisStyleOp {
                                        site: conn_site,
                                        sheet,
                                        ts,
                                        patch: patch.clone(),
                                    }),
                                );
                                emit_room_watermark(&cmd, &roster, seq, struct_rev);
                                let _ = evt_tx.send(NetEvent::AxisStyles {
                                    site: conn_site,
                                    sheet,
                                    patch,
                                    snapshot: false,
                                });
                            }
                            Msg::MergeOp { site, sheet, ts, r1, c1, r2, c2, on } => {
                                let Some(conn_site) = hello_site else { break };
                                if site != conn_site {
                                    continue;
                                }
                                let _order = room_order.lock().unwrap_or_else(|e| e.into_inner());
                                expire_and_broadcast();
                                let conflict = locks
                                    .lock()
                                    .unwrap()
                                    .conflicts_rect(sheet, r1, c1, r2, c2, conn_site, now_ms())
                                    .map(|((r, c), h)| (h.site, h.name.clone(), r, c));
                                // Toggling this rectangle cannot undo an optimistic change after its
                                // original merge moved. Restore the guest from the current room state.
                                if shift_host.needs_ack(conn_site, hello_conn_id) {
                                    let _ = host_dispatch.push_priority(Cmd::Deliver(vec![tx.clone()], RoomChange::Message(Msg::CellShiftResync)));
                                    continue;
                                }
                                if let Some((holder, holder_name, row, col)) = conflict {
                                    let _ = host_dispatch.push_priority(Cmd::Deliver(
                                        vec![tx.clone()],
                                        RoomChange::Message(Msg::WriteDeny {
                                            holder,
                                            holder_name,
                                            sheet,
                                            row,
                                            col,
                                            revert_ops: Vec::new(),
                                            revert_styles: Vec::new(),
                                            revert_axis_styles: None,
                                            revert_merge: Some((r1, c1, r2, c2, !on)),
                                        }),
                                    ));
                                    continue;
                                }
                                if push_bounded_delta_merge(
                                    &mut delta_merges.lock().unwrap_or_else(|e| e.into_inner()),
                                    (sheet, r1, c1, r2, c2, on),
                                ) {
                                    host_base_hash.lock().unwrap_or_else(|e| e.into_inner()).clear();
                                }
                                let seq = host_watermark
                                    .lock()
                                    .unwrap()
                                    .record_merge(sheet, (r1, c1, r2, c2), on);
                                let struct_rev = structs.lock().unwrap_or_else(|e| e.into_inner()).len();
                                queue_room_change(&cmd, &roster, Some(conn_site), RoomChange::Message(Msg::MergeOp {
                                    site: conn_site,
                                    sheet,
                                    ts,
                                    r1,
                                    c1,
                                    r2,
                                    c2,
                                    on,
                                }));
                                emit_room_watermark(&cmd, &roster, seq, struct_rev);
                                let _ = evt_tx.send(NetEvent::Merge {
                                    site: conn_site,
                                    sheet,
                                    rect: (r1, c1, r2, c2),
                                    on,
                                });
                            }
                            Msg::SheetMetaOp { site, sheet, ts, kind } => {
                                let Some(conn_site) = hello_site else { break };
                                if site != conn_site || !kind.valid(sheet) {
                                    continue;
                                }
                                let _order = room_order.lock().unwrap_or_else(|e| e.into_inner());
                                if shift_host.needs_ack(conn_site, hello_conn_id) {
                                    let _ = host_dispatch.push_priority(Cmd::Deliver(vec![tx.clone()], RoomChange::Message(Msg::CellShiftResync)));
                                    continue;
                                }
                                if kind.is_host_arbitrated_filter() {
                                    let allowed = match &kind {
                                        sheetcore::sync::SheetMetaKind::TableFilter { .. } => {
                                            lock_unpoison(&roster).peer_has_cap(conn_site, hello_conn_id, |c| c.supports_table_filter_bundle())
                                        }
                                        sheetcore::sync::SheetMetaKind::SheetFilter { .. } => {
                                            lock_unpoison(&roster).peer_has_cap(conn_site, hello_conn_id, |c| c.supports_sheet_filter_sync())
                                        }
                                        _ => false,
                                    };
                                    if !allowed {
                                        continue;
                                    }
                                    let revision = lock_unpoison(&structs).len();
                                    let (done, wait) = channel();
                                    if evt_tx.send(NetEvent::TableFilterRequest {
                                        site: conn_site, conn: hello_conn_id, revision, sheet, kind, done,
                                    }).is_err() {
                                        break;
                                    }
                                    drop(_order);
                                    // A subsequent delegated save from this sender must see
                                    // the decision, but the host UI needs room_order to publish it.
                                    if wait.recv_timeout(Duration::from_secs(12)).is_err() {
                                        break;
                                    }
                                    continue;
                                }
                                if kind.is_host_arbitrated_meta() {
                                    let allowed = lock_unpoison(&roster)
                                        .peer_has_cap(conn_site, hello_conn_id, |c| c.supports_peer_eq_meta());
                                    if !allowed {
                                        continue;
                                    }
                                    let revision = lock_unpoison(&structs).len();
                                    let (done, wait) = channel();
                                    if evt_tx.send(NetEvent::PeerEqMetaRequest {
                                        site: conn_site,
                                        conn: hello_conn_id,
                                        revision,
                                        sheet,
                                        kind,
                                        done,
                                    }).is_err() {
                                        break;
                                    }
                                    drop(_order);
                                    if wait.recv_timeout(Duration::from_secs(12)).is_err() {
                                        break;
                                    }
                                    continue;
                                }
                                let (kind, include_sender) =
                                    match apply_host_thread_meta(&host_threads, sheet, kind, true) {
                                        Ok(pair) => pair,
                                        Err(auth_kind) => {
                                            for kind in comment_frames(auth_kind) {
                                                let msg = Msg::SheetMetaOp { site: 0, sheet, ts: 0, kind };
                                                let _ = cmd.send(Cmd::Deliver(vec![tx.clone()], RoomChange::Message(msg)));
                                            }
                                            continue;
                                        }
                                    };
                                let struct_rev = structs.lock().unwrap_or_else(|e| e.into_inner()).len();
                                let mut seq = None;
                                for kind in comment_frames(kind) {
                                    {
                                        let mut g = meta_log.lock().unwrap_or_else(|e| e.into_inner());
                                        push_bounded_meta_log(&mut g, sheet, kind.clone());
                                    }
                                    seq = Some(host_watermark.lock().unwrap().record_sheet_meta(sheet, kind.clone()));
                                    let exclude = (!include_sender).then_some(conn_site);
                                    let msg = Msg::SheetMetaOp { site: conn_site, sheet, ts, kind: kind.clone() };
                                    queue_room_change(&cmd, &roster, exclude, RoomChange::Message(msg));
                                    let _ = evt_tx.send(NetEvent::SheetMeta { site: conn_site, sheet, kind, snapshot: false });
                                }
                                if let Some(seq) = seq { emit_room_watermark(&cmd, &roster, seq, struct_rev); }
                            }
                            Msg::LockReq { site, name: _, sheet, row, col } => {
                                let Some(conn_site) = hello_site else { break };
                                if site != conn_site {
                                    continue;
                                }
                                let _order = room_order.lock().unwrap_or_else(|e| e.into_inner());
                                expire_and_broadcast();
                                if shift_host.needs_ack(conn_site, hello_conn_id) {
                                    let denial = Msg::LockDeny { site:conn_site, sheet,row,col,holder:0,holder_name:"工作表位置已变更".into() };
                                    let _ = host_dispatch.push_priority(Cmd::Deliver(vec![tx.clone()], RoomChange::Message(denial)));
                                    continue;
                                }
                                let auth_name = roster.lock().unwrap_or_else(|e| e.into_inner()).name_of(conn_site);
                                let (outcome, evicted) = {
                                    let mut lt = locks.lock().unwrap_or_else(|e| e.into_inner());
                                    let outcome = lt.request(
                                        sheet,
                                        row,
                                        col,
                                        conn_site,
                                        &auth_name,
                                        now_ms(),
                                    );
                                    let evicted = match outcome {
                                        sheetcore::sync::LockOutcome::Denied { .. } => Vec::new(),
                                        _ => lt.release_all_except(conn_site, (sheet, row, col)),
                                    };
                                    (outcome, evicted)
                                };
                                if !evicted.is_empty() {
                                    let all = lock_unpoison(&roster).all_senders();
                                    for (psh, pr, pc) in evicted {
                                        if !all.is_empty() {
                                            let _ = host_dispatch.push_priority(Cmd::Deliver(
                                                all.clone(),
                                                RoomChange::Message(Msg::LockRelease {
                                                    site: conn_site,
                                                    sheet: psh,
                                                    row: pr,
                                                    col: pc,
                                                }),
                                            ));
                                        }
                                        let _ = evt_tx.send(NetEvent::LockRelease {
                                            site: conn_site,
                                            sheet: psh,
                                            row: pr,
                                            col: pc,
                                        });
                                    }
                                }
                                match outcome {
                                    sheetcore::sync::LockOutcome::Denied { holder, name: hn } => {
                                        let _ = host_dispatch.push_priority(Cmd::Deliver(
                                            vec![tx.clone()],
                                            RoomChange::Message(Msg::LockDeny {
                                                site: conn_site,
                                                sheet,
                                                row,
                                                col,
                                                holder,
                                                holder_name: hn,
                                            }),
                                        ));
                                    }
                                    _ => {
                                        let mut targets =
                                            lock_unpoison(&roster).other_senders(Some(conn_site));
                                        targets.push(tx.clone());
                                        let _ = host_dispatch.push_priority(Cmd::Deliver(
                                            targets,
                                            RoomChange::Message(Msg::LockOk {
                                                site: conn_site,
                                                name: auth_name.clone(),
                                                sheet,
                                                row,
                                                col,
                                            }),
                                        ));
                                        let _ = evt_tx.send(NetEvent::LockOk {
                                            site: conn_site,
                                            name: auth_name,
                                            sheet,
                                            row,
                                            col,
                                        });
                                    }
                                }
                            }
                            Msg::LockRelease { site, sheet, row, col } => {
                                let Some(conn_site) = hello_site else { break };
                                // 只允许释放自己持有的租约，杜绝跨站点恶意解锁
                                if site != conn_site {
                                    continue;
                                }
                                let _order = lock_unpoison(&room_order);
                                let ok = lock_unpoison(&locks).release(sheet, row, col, conn_site);
                                if ok {
                                    let others = lock_unpoison(&roster).other_senders(Some(conn_site));
                                    if !others.is_empty() {
                                        let _ = host_dispatch.push_priority(Cmd::Deliver(
                                            others,
                                            RoomChange::Message(Msg::LockRelease {
                                                site: conn_site,
                                                sheet,
                                                row,
                                                col,
                                            }),
                                        ));
                                    }
                                    let _ = evt_tx.send(NetEvent::LockRelease {
                                        site: conn_site,
                                        sheet,
                                        row,
                                        col,
                                    });
                                }
                            }
                            Msg::SaveReq { site } => {
                                let Some(conn_site) = hello_site else { break };
                                if site != conn_site {
                                    continue;
                                }
                                let who = roster.lock().unwrap_or_else(|e| e.into_inner()).name_of(conn_site);
                                let _ = evt_tx.send(NetEvent::SaveRequested {
                                    site: conn_site,
                                    name: who,
                                });
                            }
                            Msg::UpdateAnnounce {
                                site: ann_site,
                                version,
                                size,
                                sha256,
                                sig,
                                notes,
                            } => {
                                let Some(conn_site) = hello_site else { break };
                                if ann_site != conn_site {
                                    continue;
                                }
                                let manifest = crate::update::SignedManifest {
                                    version: version.clone(),
                                    exe: "CELLAN.exe".into(),
                                    size,
                                    sha256: sha256.clone(),
                                    sig: sig.clone(),
                                    notes: notes.clone(),
                                };
                                // 宿主先做官方公钥验签：伪造签名直接丢弃，既不提示自己也不转发给其他成员
                                if !crate::update::verify_manifest_sig(&manifest) {
                                    continue;
                                }
                                let (who, others) = {
                                    let r = roster.lock().unwrap_or_else(|e| e.into_inner());
                                    (r.name_of(conn_site), r.other_senders(Some(conn_site)))
                                };
                                let fwd = serde_json::to_string(&Msg::UpdateAnnounce {
                                    site: conn_site,
                                    version,
                                    size,
                                    sha256,
                                    sig,
                                    notes,
                                })
                                .unwrap();
                                for ptx in others {
                                    let _ = ptx.send(fwd.clone());
                                }
                                if crate::update::is_newer(&manifest.version, crate::update::VERSION)
                                {
                                    let _ = evt_tx.send(NetEvent::PeerUpdateOffer {
                                        peer_site: conn_site,
                                        peer_name: who,
                                        manifest,
                                    });
                                }
                            }
                            Msg::UpdatePull {
                                from_site,
                                to_site,
                                version,
                            } => {
                                let Some(conn_site) = hello_site else { break };
                                if from_site != conn_site || to_site == conn_site {
                                    continue;
                                }
                                if to_site == host_site_id {
                                    let peer_tx = tx.clone();
                                    let use_compact_bin = peer_tx.compact_v3.clone();
                                    seeder_queue.enqueue(UpdateSeedJob {
                                        my_site: host_site_id,
                                        to_site: conn_site,
                                        req_version: version,
                                        seed_override: seed_override.clone(),
                                        alive: alive_conn.clone(),
                                        use_compact_bin,
                                        send_slice: Box::new(move |payload, timeout| {
                                            peer_tx.send_update_slice_timeout(payload, timeout)
                                        }),
                                    });
                                } else if let Some(target_tx) =
                                    roster.lock().unwrap_or_else(|e| e.into_inner()).sender_of(to_site)
                                {
                                    if let Ok(fwd) = serde_json::to_string(&Msg::UpdatePull {
                                        from_site: conn_site,
                                        to_site,
                                        version,
                                    }) {
                                        let _ = target_tx.send(fwd);
                                    }
                                }
                            }
                            Msg::UpdateSlice {
                                from_site,
                                to_site,
                                version,
                                offset,
                                total,
                                data_b64,
                                raw_data,
                                done,
                            } => {
                                let Some(conn_site) = hello_site else { break };
                                if from_site != conn_site || to_site == conn_site {
                                    continue;
                                }
                                if to_site == host_site_id {
                                    accept_incoming_update_slice(
                                        &update_dl,
                                        &evt_tx,
                                        conn_site,
                                        &version,
                                        offset,
                                        total,
                                        &data_b64,
                                        &raw_data,
                                        done,
                                    );
                                } else if let Some(target_tx) =
                                    roster.lock().unwrap_or_else(|e| e.into_inner()).sender_of(to_site)
                                {
                                    let target_compact = target_tx.is_compact_v3();
                                    let payload_opt = if !target_compact
                                        && raw_data.is_empty()
                                        && let Some(ref raw_line) = raw_json_line
                                    {
                                        // 旧版 JSON 客户端到旧版 JSON 客户端：原样透传免重编码
                                        Some(sheetcore::wire::prepare_payload(raw_line, false))
                                    } else {
                                        let decoded_tmp;
                                        let slice_bytes: &[u8] = if !raw_data.is_empty()
                                            || data_b64.is_empty()
                                        {
                                            &raw_data
                                        } else if let Some(b) = sheetcore::wire::b64_decode(&data_b64) {
                                            decoded_tmp = b;
                                            &decoded_tmp
                                        } else {
                                            continue;
                                        };
                                        Some(make_update_slice_payload(
                                            conn_site,
                                            to_site,
                                            &version,
                                            offset,
                                            total,
                                            slice_bytes,
                                            done,
                                            target_compact,
                                        ))
                                    };
                                    if let Some(payload) = payload_opt {
                                        let relay_target = target_tx.clone();
                                        let _ = relay_queue.try_relay_with(
                                            to_site,
                                            payload,
                                            |p| target_tx.try_send_update_slice(p),
                                            move || {
                                                Arc::new(move |p, timeout| {
                                                    relay_target
                                                        .send_update_slice_timeout(p, timeout)
                                                })
                                            },
                                        );
                                    }
                                }
                            }
                            Msg::AuditIdentity {
                                site: id_site,
                                name,
                                os_user,
                                machine,
                                pubkey_hex,
                                sig_hex,
                            } => {
                                let Some(conn_site) = hello_site else { break };
                                if id_site != conn_site {
                                    continue;
                                }
                                // 宿主严格校验该成员对本连接随机 nonce 的 ECDSA P-256 签名，杜绝伪造公钥身份
                                if !crate::audit_store::verify_collab_hello(
                                    nonce,
                                    conn_site,
                                    &pubkey_hex,
                                    &name,
                                    &sig_hex,
                                ) {
                                    continue;
                                }
                                let canonical = roster.lock().unwrap_or_else(|e| e.into_inner()).name_of(conn_site);
                                let author = sheetcore::audit::AuditAuthor {
                                    display_name: if canonical.is_empty() { name.clone() } else { canonical },
                                    os_user: os_user.clone(),
                                    machine: machine.clone(),
                                    pubkey_hex: pubkey_hex.clone(),
                                };
                                audit_ids.lock().unwrap_or_else(|e| e.into_inner()).insert(conn_site, author.clone());
                                let _ = evt_tx.send(NetEvent::PeerAuditIdentity {
                                    site: conn_site,
                                    author: author.clone(),
                                });
                                let fwd = serde_json::to_string(&Msg::AuditIdentity {
                                    site: conn_site,
                                    name: author.display_name,
                                    os_user,
                                    machine,
                                    pubkey_hex,
                                    sig_hex,
                                })
                                .unwrap();
                                let others = roster.lock().unwrap_or_else(|e| e.into_inner()).other_senders(Some(conn_site));
                                fanout_line_to(&others, fwd);
                            }
                            Msg::AuditAttest {
                                site: att_site,
                                doc_id,
                                base_seq,
                                changes_digest,
                                pubkey_hex,
                                sig_hex,
                            } => {
                                let Some(conn_site) = hello_site else { break };
                                if att_site != conn_site {
                                    continue;
                                }
                                // 若已知该站点认证公钥，必须一致；且 ECDSA 签名必须针对 changes_digest 验证通过
                                let key_ok = audit_ids
                                    .lock()
                                    .unwrap()
                                    .get(&conn_site)
                                    .is_none_or(|a| a.pubkey_hex.eq_ignore_ascii_case(&pubkey_hex));
                                let digest_ok = hex::decode(&changes_digest)
                                    .ok()
                                    .and_then(|b| <[u8; 32]>::try_from(b).ok())
                                    .is_some_and(|d| {
                                        sheetcore::audit::verify_digest_hex(&pubkey_hex, &d, &sig_hex)
                                    });
                                if key_ok && digest_ok {
                                    let _ = evt_tx.send(NetEvent::PeerAuditAttest {
                                        site: conn_site,
                                        doc_id,
                                        base_seq,
                                        changes_digest,
                                        pubkey_hex,
                                        sig_hex,
                                    });
                                }
                            }
                            Msg::AuditModeReq { site: req_site, strict } => {
                                let Some(conn_site) = hello_site else { break };
                                if req_site != conn_site {
                                    continue;
                                }
                                let (allowed, who) = {
                                    let r = lock_unpoison(&roster);
                                    (
                                        r.peer_has_cap(conn_site, hello_conn_id, |c| c.supports_peer_eq_meta()),
                                        r.name_of(conn_site),
                                    )
                                };
                                if allowed {
                                    let _ = evt_tx.send(NetEvent::AuditModeRequested {
                                        site: conn_site,
                                        name: who,
                                        strict,
                                    });
                                }
                            }
                            Msg::RangeUnlockReq {
                                site: req_site,
                                sheet,
                                title,
                                password,
                            } => {
                                let Some(conn_site) = hello_site else { break };
                                if req_site != conn_site {
                                    continue;
                                }
                                let allowed = lock_unpoison(&roster).peer_has_cap(
                                    conn_site,
                                    hello_conn_id,
                                    |c| c.supports_peer_eq_meta(),
                                );
                                if allowed {
                                    let _ = evt_tx.send(NetEvent::RangeUnlockRequested {
                                        site: conn_site,
                                        sheet,
                                        title,
                                        password,
                                    });
                                }
                            }
                            Msg::Bye { site } => {
                                let Some(conn_site) = hello_site else { break };
                                if site == conn_site {
                                    saw_bye = true;
                                    break;
                                }
                            }
                            _ => {}
                        }
                    }
                    drop(ack_tx); // Wake this socket's writer even if its sort never got a reply.
                    if let Some(site) = hello_site {
                        let _order = lock_unpoison(&room_order);
                        let (remaining_opt, still_mixed) = {
                            let mut r = lock_unpoison(&roster);
                            let rem = r.remove_member(site, hello_conn_id);
                            (rem, r.has_mixed_protocol_peer())
                        };
                        if !still_mixed {
                            *lock_unpoison(&host_protocol_upgrade_notice) = None;
                        }
                        if let Some(remaining) = remaining_opt {
                            relay_queue.clear_target(site);
                            shift_host.on_peer_left(site, hello_conn_id, saw_bye);
                            lock_unpoison(&cursors).remove(&site);
                            lock_unpoison(&audit_ids).remove(&site);
                            // 人走了，锁必须放掉并通知宿主与其他全部客户端，绝不残留幽灵锁或幽灵光标
                            let mine: Vec<(usize, u32, u32)> = lock_unpoison(&locks)
                                .iter()
                                .filter(|(_, h)| h.site == site)
                                .map(|(k, _)| k)
                                .collect();
                            for (sheet, row, col) in mine {
                                lock_unpoison(&locks).release(sheet, row, col, site);
                                if !remaining.is_empty() {
                                    let _ = host_dispatch.push_priority(Cmd::Deliver(
                                        remaining.clone(),
                                        RoomChange::Message(Msg::LockRelease {
                                            site,
                                            sheet,
                                            row,
                                            col,
                                        }),
                                    ));
                                }
                                let _ = evt_tx.send(NetEvent::LockRelease {
                                    site,
                                    sheet,
                                    row,
                                    col,
                                });
                            }
                            let _ = cmd.send(Cmd::Deliver(
                                remaining,
                                RoomChange::Message(Msg::Bye { site }),
                            ));
                            let _ = evt_tx.send(NetEvent::PeerLeft(site));
                        }
                    }
                });
            }
        });
    }

    let net = Net {
        site,
        cmd: cmd_tx,
        host_dispatch: Some(host_dispatch_for_self),
        events: evt_rx,
        frame_tail: Default::default(),
        takeover: Default::default(),
        hosting: true,
        port,
        addr: format!("0.0.0.0:{port}"),
        session_id,
        started_ms,
        lock_secret: String::new(),
        alive,
        connected,
        stop_signal,
        listener_closed: Some(listener_closed),
        wake_ctx,
        sockets,
        host_baseline: Some(host_baseline_for_self),
        formula_keys: Some(formula_keys_for_self),
        host_watermark: Some(host_watermark_for_self),
        host_snapshot_cache: Some(host_snapshot_cache_for_self),
        host_relay_queue: Some(host_relay_queue_for_self),
        host_max_clock: Some(host_max_clock_for_self),
        host_wake_addr: Some(host_wake_addr),
        state: Some(state),
        delta_ops: Some(delta_ops_for_self),
        host_base_hash: Some(host_base_hash_for_self),
        host_roster: Some(roster_for_self),
        room_order: Some(room_order),
        #[cfg(test)]
        after_snapshot,

        #[cfg(test)]
        before_sort_reply,
        #[cfg(test)]
        before_sort_commit,
        #[cfg(test)]
        host_sort_reply_timeout_ms: host_sort_reply_timeout_for_self,
        #[cfg(test)]
        host_lease_sweep_ms: host_lease_sweep_ms_for_self,
        #[cfg(test)]
        host_lease_sweep_epoch: host_lease_sweep_epoch_for_self,
        host_locks: Some(locks_for_self),
        host_cursors: Some(cursors_for_self),
        host_styles: Some(styles_for_self),
        delta_styles: Some(delta_styles_for_self),
        delta_merges: Some(delta_merges_for_self),
        host_meta_log: Some(meta_log_for_self),
        host_threads: Some(host_threads_for_self),
        host_acked_ts: Some(host_acked_ts_for_self),
        pending_structure: Default::default(),
        #[cfg(test)]
        unconfirmed_styles: Default::default(),
        last_watermark_seq: Default::default(),
        min_saved_watermark: Default::default(),
        acked_op_ts: Default::default(),
        connected_room_id: Default::default(),
        connected_doc_title: Default::default(),
        share_secret: String::new(),
        structural_ack: Default::default(),
        palette_styles_cap: Arc::new(AtomicBool::new(true)),
        thread_changes_cap: Arc::new(AtomicBool::new(true)),
        cell_shift_cap: Arc::new(AtomicBool::new(true)),
        room_tx_cap: Arc::new(AtomicBool::new(true)),
        full_tx_overlay_cap: Arc::new(AtomicBool::new(true)),
        conditional_paste_cap: Arc::new(AtomicBool::new(true)),
        table_image_sync_cap: Arc::new(AtomicBool::new(true)),
        pivot_sync_cap: Arc::new(AtomicBool::new(true)),
        validation_sync_cap: Arc::new(AtomicBool::new(true)),
        table_filter_cap: Arc::new(AtomicBool::new(true)),
        protocol_negotiation: host_protocol_negotiation_for_self,
        protocol_upgrade_notice: host_protocol_upgrade_notice_for_self,
        shift_host: Some(shift_host_for_self), shift_pending: Default::default(), room_tx_pending: Default::default(), force_full: Default::default(),
        connection_generation: Default::default(),
        handle_id: NEXT_NET_HANDLE_ID.fetch_add(1, Ordering::Relaxed),
        write_deny_count,
        #[cfg(test)]
        block_exit_flush_for_test,
        sheet_names,
        structure_seen: Default::default(),
        shift_seq: AtomicU64::new(0),
        pending_sorts: Default::default(),
        local_sort_ranges: Default::default(),
        host_structs: Some(structs_for_self),
        host_file_path: Some(host_file_path),
        conn_nonce: Arc::new(AtomicU64::new(0)),
        host_audit_identities: Some(host_audit_identities_for_self),
        host_audit_sync: Some(host_audit_sync_for_self),
        audit_sync_sender: AuditSyncSender::default(),
        staged_save_cursor: Mutex::new(None),
        peer_update_dl: host_update_dl_for_self,
        update_seed_override: host_seed_override_for_self,
        seeder_queue: host_seeder_for_self,
        cursor_throttle: CursorSendThrottle::default(),
        fast_snapshot_handoff: Arc::new(AtomicBool::new(false)),
        seed_styles: Arc::new(Mutex::new(None)),
        evt_tx: evt_tx_self,
        t0,
    };
    initialize(&net);
    let _ = ready.send(());
    Ok(net)
}

/// 加入宿主：断开后自动重连（指数退避，最长 10 秒）
pub fn join(
    site: u32,
    name: String,
    doc: String,
    addr: &str,
    password: String,
) -> std::io::Result<Net> {
    join_session(site, name, doc, addr, password, false, String::new(), None, None)
}

pub fn join_with_base(
    site: u32,
    name: String,
    doc: String,
    addr: &str,
    password: String,
    base_hash: String,
) -> std::io::Result<Net> {
    join_session(site, name, doc, addr, password, false, base_hash, None, None)
}

/// Discovery cards can outlive their room, and the port may have been reused.
pub fn join_discovered(
    site: u32,
    name: String,
    doc: String,
    addr: &str,
    password: String,
) -> std::io::Result<Net> {
    join_session(site, name, doc, addr, password, true, String::new(), None, None)
}

pub fn join_discovered_with_base(
    site: u32,
    name: String,
    doc: String,
    addr: &str,
    password: String,
    base_hash: String,
) -> std::io::Result<Net> {
    join_session(site, name, doc, addr, password, true, base_hash, None, None)
}

/// 校验文档名与宿主会话号（首次握手及断线重连）：
/// 防止旧占用卡或断线重连时端口被另一份文档复用而覆盖当前工作簿；
/// 正常房主接任时可通过同一共享文件旁的新鲜占用卡确认新宿主会话号。
pub fn join_discovered_with_session(
    site: u32,
    name: String,
    doc: String,
    addr: &str,
    password: String,
    base_hash: String,
    expected_session: Option<String>,
    lock_path: Option<std::path::PathBuf>,
) -> std::io::Result<Net> {
    join_session(
        site,
        name,
        doc,
        addr,
        password,
        true,
        base_hash,
        expected_session,
        lock_path,
    )
}

fn parse_join_targets(raw: &str) -> std::io::Result<(String, u16, Vec<String>)> {
    let mut targets = Vec::new();
    let mut first_port = DEFAULT_PORT;
    for part in raw.split(',').map(|s| s.trim()).filter(|s| !s.is_empty()) {
        let normalized = if let Ok(sa) = part.parse::<std::net::SocketAddr>() {
            if targets.is_empty() {
                first_port = sa.port();
            }
            sa.to_string()
        } else if let Some((host, p)) = part.rsplit_once(':') {
            let host = host.trim();
            let port: u16 = p.trim().parse().map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("地址端口格式不对：{part}"),
                )
            })?;
            if host.is_empty() || port == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("地址格式不对：{part}"),
                ));
            }
            if targets.is_empty() {
                first_port = port;
            }
            format!("{host}:{port}")
        } else {
            // 用户只输入了 IP 或机器名而未带端口时，自动补上默认协作端口 7878
            if targets.is_empty() {
                first_port = DEFAULT_PORT;
            }
            format!("{part}:{DEFAULT_PORT}")
        };
        if !targets.contains(&normalized) {
            targets.push(normalized);
        }
    }
    if targets.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "请填写协作地址",
        ));
    }
    let display_addr = targets[0].clone();
    Ok((display_addr, first_port, targets))
}

fn connect_any_target(targets: &[String], timeout: Duration) -> std::io::Result<TcpStream> {
    use std::net::ToSocketAddrs;
    let mut addrs: Vec<std::net::SocketAddr> = Vec::new();
    let mut last_err: Option<std::io::Error> = None;
    for t in targets {
        if let Ok(sa) = t.parse::<std::net::SocketAddr>() {
            if !addrs.contains(&sa) {
                addrs.push(sa);
            }
        } else {
            match t.to_socket_addrs() {
                Ok(iter) => {
                    for sa in iter {
                        if !addrs.contains(&sa) {
                            addrs.push(sa);
                        }
                    }
                }
                Err(e) => last_err = Some(e),
            }
        }
    }
    if addrs.is_empty() {
        return Err(last_err.unwrap_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::AddrNotAvailable, "无法解析宿主地址")
        }));
    }
    if addrs.len() == 1 {
        let s = TcpStream::connect_timeout(&addrs[0], timeout)?;
        let _ = s.set_nodelay(true);
        return Ok(s);
    }
    // 多网卡候选地址并行竞速：哪张网卡先连通就立刻用哪张，彻底解决虚拟网卡选错与串行超时卡顿
    let (tx, rx) = channel::<Result<TcpStream, std::io::Error>>();
    let total = addrs.len();
    for sa in addrs {
        let tx = tx.clone();
        spawn_collecting_thread(move || {
            let _ = tx.send(TcpStream::connect_timeout(&sa, timeout));
        });
    }
    drop(tx);
    let mut err_out = None;
    for _ in 0..total {
        match rx.recv_timeout(timeout + Duration::from_millis(150)) {
            Ok(Ok(stream)) => {
                let _ = stream.set_nodelay(true);
                return Ok(stream);
            }
            Ok(Err(e)) => err_out = Some(e),
            Err(_) => break,
        }
    }
    Err(err_out.unwrap_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::TimedOut, "连接宿主超时")
    }))
}

const SNAPSHOT_EVENT_COALESCE: usize = 32_768;

/// One per connection and snapshot. The network reader never waits for the
/// UI to capture a base. If it is busy, the sorted winners still avoid a second
/// tree build and a per-key lookup on the foreground thread.
struct DeltaCollector {
    peer: sheetcore::sync::Peer,
    base: Option<Receiver<sheetcore::sync::DeltaBase>>,
}

impl DeltaCollector {
    fn new(site: u32) -> Self {
        Self { peer: sheetcore::sync::Peer::new(site), base: None }
    }

    fn push(&mut self, events: &EvtTx, ops: Vec<Op>) {
        if self.base.is_none() && self.peer.cells.len() + ops.len() >= 4096 {
            let (tx, rx) = channel();
            let _ = events.send(NetEvent::CaptureDeltaBase(tx));
            self.base = Some(rx);
        }
        self.peer.apply_batch(ops);
    }

    fn finish(self) -> NetEvent {
        if self.peer.cells.is_empty() {
            return NetEvent::SnapshotDone;
        }
        let base = self
            .base
            .and_then(|rx| {
                rx.try_recv()
                    .ok()
                    .or_else(|| rx.recv_timeout(Duration::from_millis(30)).ok())
            })
            .unwrap_or_default();
        NetEvent::DeltaSnapshotDone(Box::new(sheetcore::sync::PreparedDelta::build(self.peer, base)))
    }
}

struct PreparedGuestSnapshotBuilder {
    sheets: Vec<sheetcore::Sheet>,
    styles: sheetcore::style::StyleTable,
    has_seed_styles: bool,
    merge_ops: Vec<(usize, u32, u32, u32, u32, bool)>,
    overlay_ops: Vec<Op>,
    overlay_sheet_names: Vec<String>,
    overlay_biff8: bool,
    pal_ids: Vec<u16>,
    snapshot_pal_ids: Vec<u16>,
    max_ts: u64,
    host_site: u32,
}

impl PreparedGuestSnapshotBuilder {
    fn new(seed_styles: Option<sheetcore::style::StyleTable>) -> Self {
        let has_seed_styles = seed_styles.is_some();
        Self {
            sheets: Vec::new(),
            styles: seed_styles.unwrap_or_else(sheetcore::style::StyleTable::new),
            has_seed_styles,
            merge_ops: Vec::new(),
            overlay_ops: Vec::new(),
            overlay_sheet_names: Vec::new(),
            overlay_biff8: false,
            pal_ids: Vec::new(),
            snapshot_pal_ids: Vec::new(),
            max_ts: 1,
            host_site: 1,
        }
    }

    fn set_overlay_hints(&mut self, sheet_names: Vec<String>, biff8: bool) {
        self.overlay_sheet_names = sheet_names;
        self.overlay_biff8 = biff8;
    }

    fn ensure_sheet(&mut self, si: usize) -> &mut sheetcore::Sheet {
        while self.sheets.len() <= si {
            let idx = self.sheets.len() + 1;
            let mut sh = sheetcore::Sheet::new(format!("Sheet{idx}"));
            sh.loading = true;
            self.sheets.push(sh);
        }
        &mut self.sheets[si]
    }

    fn apply_axis_snapshot(&mut self, sheet: usize, patch: AxisStylePatch) {
        let mut row_ids = Vec::with_capacity(patch.rows.len());
        for (r, st_opt) in patch.rows {
            let id = st_opt.map_or(0, |st| self.styles.intern(st));
            row_ids.push((r, id));
        }
        let mut col_ids = Vec::with_capacity(patch.cols.len());
        for (c, st_opt) in patch.cols {
            let id = st_opt.map_or(0, |st| self.styles.intern(st));
            col_ids.push((c, id));
        }
        let sh = self.ensure_sheet(sheet);
        for (r, id) in row_ids {
            sh.set_row_style_loaded(r, id);
        }
        for (c, id) in col_ids {
            sh.set_col_style_loaded(c, id);
        }
    }

    fn apply_style_palette_snapshot(
        &mut self,
        palette: &[sheetcore::style::CellStyle],
        items: &[(usize, u32, u32, u16)],
    ) {
        self.pal_ids.clear();
        self.pal_ids.reserve(palette.len());
        for st in palette {
            self.pal_ids.push(self.styles.intern(st.clone()));
        }
        if let Some(&max_si) = items.iter().map(|(si, ..)| si).max() {
            let _ = self.ensure_sheet(max_si);
        }
        for &(si, r, c, idx) in items {
            if let Some(&sid) = self.pal_ids.get(idx as usize) {
                self.sheets[si].set_style_loaded(r, c, sid);
            }
        }
    }

    fn apply_style_snapshot(
        &mut self,
        items: Vec<(usize, u32, u32, sheetcore::style::CellStyle)>,
    ) {
        if let Some(&max_si) = items.iter().map(|(si, ..)| si).max() {
            let _ = self.ensure_sheet(max_si);
        }
        for (si, r, c, st) in items {
            let sid = self.styles.intern(st);
            self.sheets[si].set_style_loaded(r, c, sid);
        }
    }

    fn apply_style_palette_def(&mut self, styles: Vec<sheetcore::style::CellStyle>) {
        self.snapshot_pal_ids.reserve(styles.len());
        for st in styles {
            self.snapshot_pal_ids.push(self.styles.intern(st));
        }
    }

    fn apply_style_palette_refs(&mut self, items: &[(usize, u32, u32, u16)]) {
        if let Some(&max_si) = items.iter().map(|(si, ..)| si).max() {
            let _ = self.ensure_sheet(max_si);
        }
        for &(si, r, c, idx) in items {
            if let Some(&sid) = self.snapshot_pal_ids.get(idx as usize) {
                self.sheets[si].set_style_loaded(r, c, sid);
            }
        }
    }

    fn apply_merge(&mut self, sheet: usize, r1: u32, c1: u32, r2: u32, c2: u32, on: bool) {
        self.merge_ops.push((sheet, r1, c1, r2, c2, on));
    }

    fn apply_merge_snapshot(&mut self, items: Vec<(usize, u32, u32, u32, u32, bool)>) {
        self.merge_ops.extend(items);
    }

    fn apply_ops(&mut self, ops: Vec<Op>) {
        if let Some(&max_si) = ops.iter().map(|o| &o.sheet).max() {
            let _ = self.ensure_sheet(max_si);
        }
        for op in ops {
            self.max_ts = self.max_ts.max(op.ts);
            if op.site != 0 {
                self.host_site = op.site;
            }
            let cell = sheetcore::model::Cell {
                value: sheetcore::model::Value::from(&op.value),
                formula: op.formula.clone(),
            };
            self.sheets[op.sheet].set(op.row, op.col, cell);
            if op.ts > 1 {
                self.overlay_ops.push(op);
            }
        }
    }

    fn finish(mut self) -> PreparedGuestSnapshot {
        if !self.overlay_sheet_names.is_empty() {
            let _ = self.ensure_sheet(self.overlay_sheet_names.len() - 1);
            for (sh, name) in self.sheets.iter_mut().zip(&self.overlay_sheet_names) {
                sh.name = name.clone();
            }
        }
        for sh in &mut self.sheets {
            sh.loading = false;
        }
        // 在读线程离线构造 `BaselineBook` 并按精确 LWW 语义重放全部 post-seed `overlay_ops`，
        // 使 UI 线程 `PreparedGuestSnapshot::install` 在元数据匹配时可 O(1) 移交 `Peer::cells`。
        let mut tmp_wb = sheetcore::Workbook::new_blank();
        tmp_wb.sheets = self
            .sheets
            .iter()
            .map(sheetcore::Sheet::search_snapshot)
            .collect();
        tmp_wb.styles = self.styles.clone();
        let mut base = BaselineBook::from_workbook(self.host_site.max(1), &tmp_wb);
        base.biff8 = self.overlay_biff8;
        tmp_wb.sheets.clear();
        let mut tmp_peer = sheetcore::sync::Peer::new(0);
        tmp_peer.clock = self.max_ts.max(1);
        tmp_peer.cells.set_baseline(base);
        let mut overlay_ops = std::mem::take(&mut self.overlay_ops);
        overlay_ops.retain(|op| op.is_valid());
        if !overlay_ops.is_empty() {
            // 按坐标升序、(ts, site) 降序、原始序号升序排序并按坐标去重，
            // 严格保持与 `for op in overlay_ops { p.apply(op); }` 一致的 LWW 胜出规则，
            // 同时命中 `apply_shared_batch` 的自底向上线性建树快路径。
            let mut indexed: Vec<(usize, Op)> = overlay_ops.into_iter().enumerate().collect();
            indexed.sort_unstable_by(|(ia, a), (ib, b)| {
                (a.sheet, a.row, a.col)
                    .cmp(&(b.sheet, b.row, b.col))
                    .then_with(|| (b.ts, b.site).cmp(&(a.ts, a.site)))
                    .then_with(|| ia.cmp(ib))
            });
            let mut deduped: Vec<Arc<Op>> = Vec::with_capacity(indexed.len());
            let mut last_key: Option<(usize, u32, u32)> = None;
            for (_, op) in indexed {
                let key = (op.sheet, op.row, op.col);
                if last_key != Some(key) {
                    last_key = Some(key);
                    deduped.push(Arc::new(op));
                }
            }
            tmp_peer.apply_shared_batch(deduped);
        }
        PreparedGuestSnapshot {
            sheets: self.sheets,
            styles: self.styles,
            has_seed_styles: self.has_seed_styles,
            merge_ops: self.merge_ops,
            overlay_ops: Vec::new(),
            prepared_cells: Some(tmp_peer.cells),
            max_ts: self.max_ts,
            host_site: self.host_site,
        }
    }
}

fn send_guest_shared_ops<W: Write>(gs: &mut GuestSend, w: &mut W, ops: &[Arc<Op>]) {
    if ops.is_empty() {
        return;
    }
    if gs.binary_v3 && gs.compact_v3 && gs.batch_ops {
        let codec = gs.wire_codec();
        let allow_utf16 = gs.use_compact_v8;
        let mut start = 0usize;
        let mut bytes = 0usize;
        for (idx, op) in ops.iter().enumerate() {
            let text_len = op.value.text_payload_len();
            let size = text_len + op.formula.as_deref().map_or(0, str::len) + 96;
            if idx > start
                && (idx - start >= sheetcore::sync::LIVE_OP_BATCH || bytes + size > 256 * 1024)
            {
                for raw in sheetcore::sync::encode_arc_ops_compact_frames(&ops[start..idx], allow_utf16) {
                    gs.sess
                        .seal_compact_binary_with_codec_into(&raw, codec, &mut gs.scratch);
                    let _ = write_binary_frame_opt(w, &gs.scratch, false);
                }
                start = idx;
                bytes = 0;
            }
            bytes += size;
        }
        if start < ops.len() {
            let frames = sheetcore::sync::encode_arc_ops_compact_frames(&ops[start..], allow_utf16);
            let last_idx = frames.len().saturating_sub(1);
            for (i, raw) in frames.into_iter().enumerate() {
                gs.sess
                    .seal_compact_binary_with_codec_into(&raw, codec, &mut gs.scratch);
                let _ = write_binary_frame_opt(w, &gs.scratch, i == last_idx);
            }
            if gs.scratch.capacity() > 512 * 1024 {
                gs.scratch = Vec::new();
            }
        } else {
            let _ = w.flush();
        }
    } else {
        let batch = gs.batch_ops;
        cell_frames_msg(ops.iter().map(|o| (**o).clone()), true, batch, |msg| {
            let _ = gs.write_msg_opt(w, &msg, false);
        });
        let _ = w.flush();
    }
}

type PendingGuestFlush = Mutex<Option<(u64, FlushGuard)>>;

fn finish_guest_flush(pending: &PendingGuestFlush, acked: &AtomicU64, styles: &AtomicU64) {
    let mut pending = lock_unpoison(pending);
    if pending.as_ref().is_some_and(|(ts, _)| acked.load(Ordering::Acquire) >= *ts)
        && styles.load(Ordering::Acquire) == 0
    {
        pending.take();
    }
}

fn confirm_guest_style(pending: &PendingGuestFlush, acked: &AtomicU64, styles: &AtomicU64) {
    let _ = styles.try_update(Ordering::AcqRel, Ordering::Acquire, |v| Some(v.saturating_sub(1)));
    finish_guest_flush(pending, acked, styles);
}

fn join_session(
    site: u32,
    name: String,
    doc: String,
    addr: &str,
    password: String,
    require_same_document: bool,
    initial_base_hash: String,
    expected_session: Option<String>,
    lock_path: Option<std::path::PathBuf>,
) -> std::io::Result<Net> {
    crate::recalc_sched::ensure_worker_heap_collect_hook();
    if site == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "客户端站点号不能为 0",
        ));
    }
    // 仅在调用线程做毫秒级纯文本语法归一化；真正 TCP 连接全部放入后台监督线程执行，绝不卡死 UI！
    let (display_addr, first_port, targets) = parse_join_targets(addr)?;
    let share_secret = password.clone();
    let _ = crate::update::try_cached_local_signed_bundle();
    let sockets = Arc::new(Mutex::new(Vec::new()));

    let (cmd_tx, cmd_rx) = channel::<Cmd>();
    let (evt_raw_tx, evt_rx) = channel::<NetEvent>();
    let (evt_tx, wake_ctx) = EvtTx::new(evt_raw_tx, false);
    let evt_tx_clone = evt_tx.clone();
    let alive = Arc::new(AtomicBool::new(true));
    let connected_flag = Arc::new(AtomicBool::new(false));
    let stop_signal = new_stop_signal();
    let connected_for_net = connected_flag.clone();
    let structural_ack = Arc::new(AtomicBool::new(false));
    let ack_for_reader = structural_ack.clone();
    let palette_styles_cap = Arc::new(AtomicBool::new(false));
    let palette_for_reader = palette_styles_cap.clone();
    let thread_changes_cap = Arc::new(AtomicBool::new(false));
    let thread_changes_for_reader = thread_changes_cap.clone();
    let cell_shift_cap = Arc::new(AtomicBool::new(false));
    let shift_cap_reader = cell_shift_cap.clone();
    let room_tx_cap = Arc::new(AtomicBool::new(false));
    let room_tx_cap_reader = room_tx_cap.clone();
    let full_tx_overlay_cap = Arc::new(AtomicBool::new(false));
    let conditional_paste_cap = Arc::new(AtomicBool::new(false));
    let table_image_sync_cap = Arc::new(AtomicBool::new(false));
    let full_tx_overlay_cap_reader = full_tx_overlay_cap.clone();
    let conditional_paste_cap_reader = conditional_paste_cap.clone();
    let table_image_sync_cap_reader = table_image_sync_cap.clone();
    let pivot_sync_cap = Arc::new(AtomicBool::new(false));
    let pivot_sync_cap_reader = pivot_sync_cap.clone();
    let validation_sync_cap = Arc::new(AtomicBool::new(false));
    let validation_sync_cap_reader = validation_sync_cap.clone();
    let table_filter_cap = Arc::new(AtomicBool::new(false));
    let table_filter_cap_reader = table_filter_cap.clone();
    let protocol_negotiation: Arc<Mutex<Option<sheetcore::sync::ProtocolNegotiation>>> =
        Arc::new(Mutex::new(None));
    let protocol_negotiation_for_reader = protocol_negotiation.clone();
    let protocol_upgrade_notice: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let protocol_upgrade_notice_for_reader = protocol_upgrade_notice.clone();
    let shift_pending: ShiftPending = Default::default();
    let shift_pending_reader = shift_pending.clone();
    let room_tx_pending: RoomTxPending = Default::default();
    let room_tx_pending_reader = room_tx_pending.clone();
    let force_full = Arc::new(AtomicBool::new(false));
    let full_reader = force_full.clone();
    let connection_generation = Arc::new(AtomicU64::new(0));
    let writer_generation = connection_generation.clone();
    let reader_generation = connection_generation.clone();
    let writer: Arc<Mutex<Option<BufWriter<TcpStream>>>> = Arc::new(Mutex::new(None));
    // 发送端加密会话单独归写线程持有，读线程使用栈上独立解密会话（彻底消灭大快照解密期间读写锁争用！）
    let send_sess: Arc<Mutex<Option<GuestSend>>> = Arc::new(Mutex::new(None));
    // 本客户端实例专属重连凭据：断线重连可继续沿用自身 site，其他客户端不能冒领该 site
    let client_auth = crate::session_lock::new_session_id();
    let client_update_dl: Arc<Mutex<Option<ActivePeerDownload>>> = Arc::new(Mutex::new(None));
    let client_update_dl_for_net = client_update_dl.clone();
    let client_seed_override: SharedUpdateSeed = Arc::new(Mutex::new(None));
    let client_seed_override_for_net = client_seed_override.clone();
    let client_seeder_queue = UpdateSeederQueue::default();
    let client_seeder_for_net = client_seeder_queue.clone();
    let host_compact_flag = Arc::new(AtomicBool::new(false));
    let guest_low_prio_update: LowPrioUpdateQueue = Arc::new((
        Mutex::new((
            std::collections::VecDeque::with_capacity(LOW_PRIO_UPDATE_CAP),
            false,
        )),
        std::sync::Condvar::new(),
    ));
    let guest_low_prio_for_writer = guest_low_prio_update.clone();
    let guest_low_prio_for_reader = guest_low_prio_update.clone();
    let fast_snapshot_handoff = Arc::new(AtomicBool::new(false));
    let fast_handoff_for_reader = fast_snapshot_handoff.clone();
    let seed_styles: Arc<Mutex<Option<sheetcore::style::StyleTable>>> = Arc::new(Mutex::new(None));
    let seed_styles_for_reader = seed_styles.clone();
    let cmd_tx_for_stream = cmd_tx.clone();

    let pending_sorts: Arc<Mutex<std::collections::BTreeMap<u64,Arc<SortBatch>>>> = Default::default();
    let pending_for_net = pending_sorts.clone();
    let pending_for_writer = pending_sorts.clone();
    let pending_structure = Arc::new(AtomicBool::new(false));
    let pending_structure_for_reader = pending_structure.clone();
    let unconfirmed_styles = Arc::new(AtomicU64::new(0));
    let unconfirmed_styles_for_writer = unconfirmed_styles.clone();
    let unconfirmed_styles_for_reader = unconfirmed_styles.clone();
    let last_watermark_seq = Arc::new(AtomicU64::new(0));
    let last_wm_for_reader = last_watermark_seq.clone();
    let min_saved_watermark = Arc::new(AtomicU64::new(0));
    let min_saved_wm_for_reader = min_saved_watermark.clone();
    let acked_op_ts = Arc::new(AtomicU64::new(0));
    let acked_op_ts_for_reader = acked_op_ts.clone();
    let acked_op_ts_for_writer = acked_op_ts.clone();
    let pending_exit: Arc<PendingGuestFlush> = Default::default();
    let pending_exit_for_writer = pending_exit.clone();
    let write_deny_count = Arc::new(AtomicU64::new(0));
    let write_deny_for_reader = write_deny_count.clone();
    #[cfg(test)]
    let block_exit_flush_for_test = Arc::new(AtomicBool::new(false));
    #[cfg(test)]
    let block_exit_flush_for_writer = block_exit_flush_for_test.clone();
    let connected_room_id = Arc::new(Mutex::new(String::new()));
    let connected_room_id_for_reader = connected_room_id.clone();
    let connected_doc_title = Arc::new(Mutex::new(String::new()));
    let connected_doc_title_for_reader = connected_doc_title.clone();
    // 写线程
    {
        let writer = writer.clone();
        let alive = alive.clone();
        let dispatch_events = evt_tx.clone();
        let send_sess = send_sess.clone();
        spawn_collecting_thread(move || {
            let mut next_cmd = cmd_rx.recv().ok();
            while let Some(first) = next_cmd.take() {
                if !alive.load(Ordering::SeqCst) {
                    break;
                }
                let mut cur = Some(first);
                let mut stop_now = false;
                while let Some(cmd) = cur.take() {
                    let peek = cmd_rx.try_recv().ok();
                    let flush_now = peek.is_none()
                        && guest_low_prio_for_writer.0.lock().unwrap_or_else(|e| e.into_inner()).0.is_empty();
                    match cmd {
                        Cmd::Cells(ops) => {
                            let mut session = send_sess.lock().unwrap_or_else(|e| e.into_inner());
                            if let (Some(gs), Some(w)) = (session.as_mut(), writer.lock().unwrap_or_else(|e| e.into_inner()).as_mut()) {
                                let batch = gs.batch_ops;
                                cell_frames_msg(ops, true, batch, |msg| {
                                    let _ = gs.write_msg_opt(w, &msg, false);
                                });
                                if flush_now {
                                    let _ = w.flush();
                                }
                            }
                        }
                        Cmd::SharedCells(ops) => {
                            let mut session = send_sess.lock().unwrap_or_else(|e| e.into_inner());
                            if let (Some(gs), Some(w)) = (session.as_mut(), writer.lock().unwrap_or_else(|e| e.into_inner()).as_mut()) {
                                gs.last_cell_ts = ops.iter().map(|op| op.ts).max().unwrap_or(gs.last_cell_ts);
                                send_guest_shared_ops(gs, w, &ops);
                            }
                        }
                        Cmd::BroadcastMsg(msg) => {
                            let mut session = send_sess.lock().unwrap_or_else(|e| e.into_inner());
                            if let (Some(gs), Some(w)) = (session.as_mut(), writer.lock().unwrap_or_else(|e| e.into_inner()).as_mut()) {
                                let _ = gs.write_msg_opt(w, &msg, flush_now);
                            }
                        }
                        Cmd::Style(msg) => {
                            let mut session = send_sess.lock().unwrap_or_else(|e| e.into_inner());
                            if let (Some(gs), Some(w)) = (session.as_mut(), writer.lock().unwrap_or_else(|e| e.into_inner()).as_mut()) {
                                let mut handled_compact = false;
                                if gs.binary_v3
                                    && gs.compact_v3
                                    && matches!(
                                        &msg,
                                        Msg::StylePaletteOp { items, .. }
                                            if items.len() <= sheetcore::sync::MAX_BATCH_ITEMS
                                    )
                                {
                                    let raw = sheetcore::sync::encode_msg_compact(&msg);
                                    if raw.len() <= MAX_PLAIN_LINE {
                                        unconfirmed_styles_for_writer.fetch_add(1, Ordering::AcqRel);
                                        let codec = gs.wire_codec();
                                        gs.sess
                                            .seal_compact_binary_with_codec_into(&raw, codec, &mut gs.scratch);
                                        if write_binary_frame_opt(w, &gs.scratch, flush_now).is_err() {
                                            let _ = unconfirmed_styles_for_writer.try_update(
                                                Ordering::AcqRel,
                                                Ordering::Acquire,
                                                |v| Some(v.saturating_sub(1)),
                                            );
                                            let _ = dispatch_events.send(NetEvent::Error("协作格式未能完整发送".into()));
                                        }
                                        if gs.scratch.capacity() > 512 * 1024 {
                                            gs.scratch = Vec::new();
                                        }
                                        handled_compact = true;
                                    }
                                }
                                if !handled_compact {
                                    if !send_room_message(msg, MAX_PLAIN_LINE, |line| {
                                        unconfirmed_styles_for_writer.fetch_add(1, Ordering::AcqRel);
                                        if gs.write_plain_opt(w, &line, flush_now).is_ok() {
                                            true
                                        } else {
                                            let _ = unconfirmed_styles_for_writer.try_update(
                                                Ordering::AcqRel,
                                                Ordering::Acquire,
                                                |v| Some(v.saturating_sub(1)),
                                            );
                                            false
                                        }
                                    }, || {
                                        let _ = dispatch_events.send(NetEvent::Error("格式修改超过单条消息上限，宿主将分批检查编辑锁并应用".into()));
                                    }) {
                                        let _ = dispatch_events.send(NetEvent::Error("协作格式未能完整发送".into()));
                                    }
                                }
                            } else {
                                // Disconnected while sending optimistic styles -> require full snapshot on reconnect
                                unconfirmed_styles_for_writer.fetch_add(1, Ordering::AcqRel);
                            }
                        }
                        Cmd::Sort(generation,batch) => {
                            let current = send_sess.lock().unwrap_or_else(|e| e.into_inner()).as_ref()
                                .filter(|_| writer_generation.load(Ordering::Acquire) == generation)
                                .map(|gs| (gs.batch_ops, gs.sort_permutation, gs.acks.clone()));
                            if let Some((batched, capable, acks)) = current {
                                let ok = send_sort(&batch, capable, true, batched, &acks.lock().unwrap_or_else(|e| e.into_inner()), |line| {
                                    let mut session = send_sess.lock().unwrap_or_else(|e| e.into_inner());
                                    let mut writer = writer.lock().unwrap_or_else(|e| e.into_inner());
                                    let (Some(gs), Some(w)) = (session.as_mut(), writer.as_mut()) else { return false };
                                    Arc::ptr_eq(&gs.acks, &acks) && gs.write_plain(w, &line).is_ok()
                                });
                                if ok && !capable { pending_for_writer.lock().unwrap_or_else(|e| e.into_inner()).remove(&batch.plan.first_ts); }
                                if !ok && send_sess.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|gs| Arc::ptr_eq(&gs.acks, &acks))
                                    && let Some(w) = writer.lock().unwrap_or_else(|e| e.into_inner()).as_ref() { let _ = w.get_ref().shutdown(std::net::Shutdown::Both); }
                            }
                        }
                        Cmd::GuestStructure(generation,msg) => {
                            let mut session = send_sess.lock().unwrap_or_else(|e| e.into_inner());
                            let mut writer = writer.lock().unwrap_or_else(|e| e.into_inner());
                            if writer_generation.load(Ordering::Acquire) == generation
                                && let (Some(gs), Some(w)) = (session.as_mut(), writer.as_mut()) {
                                let result = gs.write_plain(w, &serde_json::to_string(&msg).unwrap());
                                if result.is_err() { let _ = w.get_ref().shutdown(std::net::Shutdown::Both); }
                            }
                        }
                        Cmd::GuestStructureLine(generation, line) => {
                            let mut session = send_sess.lock().unwrap_or_else(|e| e.into_inner());
                            let mut writer = writer.lock().unwrap_or_else(|e| e.into_inner());
                            if writer_generation.load(Ordering::Acquire) == generation
                                && let (Some(gs), Some(w)) = (session.as_mut(), writer.as_mut())
                            {
                                let result = gs.write_plain(w, &line);
                                if result.is_err() {
                                    let _ = w.get_ref().shutdown(std::net::Shutdown::Both);
                                }
                            }
                        }
                        Cmd::Deliver(_, _) => unreachable!("room dispatch is host-only"),
                        Cmd::Broadcast(s) | Cmd::SendTo(_, s) => {
                            let mut session = send_sess.lock().unwrap_or_else(|e| e.into_inner());
                            if let (Some(gs), Some(w)) = (session.as_mut(), writer.lock().unwrap_or_else(|e| e.into_inner()).as_mut()) {
                                let _ = gs.write_plain_opt(w, &s, flush_now);
                            }
                        }
                        Cmd::SendPrepared(_, prepared) => {
                            let mut session = send_sess.lock().unwrap_or_else(|e| e.into_inner());
                            if let (Some(gs), Some(w)) = (session.as_mut(), writer.lock().unwrap_or_else(|e| e.into_inner()).as_mut()) {
                                let _ = gs.write_prepared_opt(w, &prepared, flush_now);
                            }
                        }
                        Cmd::Flush(guard) => {
                            #[cfg(test)]
                            if block_exit_flush_for_writer.load(Ordering::Acquire) {
                                let alive_wait = alive.clone();
                                std::thread::spawn(move || {
                                    while alive_wait.load(Ordering::Acquire) {
                                        std::thread::sleep(Duration::from_millis(5));
                                    }
                                    drop(guard);
                                });
                                continue;
                            }
                            // A local flush alone can lose the final TCP frames when
                            // closing with unread replies. Keep the same bounded guard
                            // until the host acknowledges the last batch. Register and
                            // check under one lock so a racing watermark cannot be lost.
                            let session = lock_unpoison(&send_sess);
                            if let (Some(gs), Some(w)) = (session.as_ref(), lock_unpoison(&writer).as_mut()) {
                                if w.flush().is_ok() {
                                    let mut pending = lock_unpoison(&pending_exit_for_writer);
                                    if gs.last_cell_ts > acked_op_ts_for_writer.load(Ordering::Acquire)
                                        || unconfirmed_styles_for_writer.load(Ordering::Acquire) != 0
                                    {
                                        *pending = Some((gs.last_cell_ts, guard));
                                    }
                                } else {
                                    guard.mark_disconnected();
                                }
                            } else {
                                guard.mark_disconnected();
                            }
                        }
                        Cmd::PumpUpdate => {}
                        Cmd::Stop => {
                            stop_now = true;
                            break;
                        }
                    }
                    cur = peek;
                }
                if stop_now {
                    break;
                }
                // 排空高优命令后穿插发送低优 P2P 更新分片，每发 1 片立即检查是否有新实时协作命令到达
                loop {
                    if let Ok(hp) = cmd_rx.try_recv() {
                        next_cmd = Some(hp);
                        break;
                    }
                    let popped = {
                        let (lock, cvar) = &*guest_low_prio_for_writer;
                        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
                        let item = g.0.pop_front();
                        let empty = g.0.is_empty();
                        if item.is_some() {
                            cvar.notify_one();
                        }
                        (item, empty)
                    };
                    let (Some(slice), queue_empty) = popped else {
                        if let Some(w) = writer.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                            let _ = w.flush();
                        }
                        break;
                    };
                    {
                        let mut session = send_sess.lock().unwrap_or_else(|e| e.into_inner());
                        if let (Some(gs), Some(w)) = (session.as_mut(), writer.lock().unwrap_or_else(|e| e.into_inner()).as_mut()) {
                            let _ = gs.write_prepared_opt(w, &slice, queue_empty);
                        } else {
                            let (lock, cvar) = &*guest_low_prio_for_writer;
                            let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
                            g.0.clear();
                            cvar.notify_all();
                            break;
                        }
                    }
                    if queue_empty {
                        break;
                    }
                }
                if next_cmd.is_none() {
                    next_cmd = cmd_rx.recv().ok();
                }
            }
            let (lock, cvar) = &*guest_low_prio_for_writer;
            let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
            g.0.clear();
            g.1 = true;
            cvar.notify_all();
        });
    }

    // 监督线程：后台并行连接 → 握手 → 读循环 → 断开 → 退避重连
    let guest_conn_nonce = Arc::new(AtomicU64::new(0));
    let guest_conn_nonce_for_net = guest_conn_nonce.clone();
    {
        let sockets = sockets.clone();
        let targets = targets.clone();
        let name = name.clone();
        let doc = doc.clone();
        let password = password.clone();
        let evt_tx = evt_tx.clone();
        let writer = writer.clone();
        let alive = alive.clone();
        let stop_signal = stop_signal.clone();
        let client_auth = client_auth.clone();
        let guest_conn_nonce = guest_conn_nonce.clone();
        spawn_collecting_thread(move || {
            let mut backoff = 1u64;
            let mut synced_once = false;
            // 单调房间水位线（初始快照完成后生效）：闪断重连时仅拉取断线窗口增量而非百万格全量快照
            let mut resume_state: Option<(String, u64, usize)> = None;
            // 重连到同一房间（同一房间 salt）时复用已拉伸的房间密钥，不必再跑一遍 PBKDF2
            let mut room_cache: Option<(String, sheetcore::wire::RoomKey)> = None;
            while alive.load(Ordering::SeqCst) {
                let connected = match connect_any_target(&targets, Duration::from_millis(2500)) {
                    Ok(s) => s,
                    Err(e) => {
                        let _ = evt_tx.send(NetEvent::Disconnected(format!("连接失败: {e}")));
                        if wait_or_stopped(&stop_signal, &alive, Duration::from_secs(backoff)) {
                            break;
                        }
                        backoff = (backoff * 2).min(10);
                        continue;
                    }
                };
                backoff = 1;
                let Some(connected) = track_socket(connected, &sockets, &alive) else { break };
                let write_raw = match connected.try_clone() {
                    Ok(s) => s,
                    Err(_) => break,
                };
                let _ = write_raw.set_write_timeout(Some(Duration::from_secs(10)));
                let mut write_half = BufWriter::with_capacity(64 * 1024, write_raw);
                let reader = BufReader::with_capacity(128 * 1024, &*connected);
                let mut denied = false;
                let mut host_closing: Option<(u32, String)> = None;
                let mut got_welcome = false;
                let mut in_initial_snapshot = false;
                // 同一笔操作可能拆成多帧。收到实际水位时再按序号差值保护本机待确认的操作。
                let mut unrelated_change = false;
                let advance_watermark = |seq: u64, unrelated: bool, committed: bool| -> bool {
                    let _room = lock_unpoison(&connected_room_id_for_reader);
                    let last = last_wm_for_reader.load(Ordering::Acquire);
                    let mut min = min_saved_wm_for_reader.load(Ordering::Acquire);
                    let was_unconfirmed = min > last;
                    if unrelated && min > last {
                        min = min.saturating_add(seq.saturating_sub(last));
                    }
                    if committed {
                        min = min.max(seq);
                    }
                    let next_last = last.max(seq);
                    min_saved_wm_for_reader.store(min, Ordering::Release);
                    last_wm_for_reader.store(next_last, Ordering::Release);
                    was_unconfirmed && min <= next_last
                };
                let mut shift_overlay = Vec::new();
                let mut shift_parts = 0;
                let mut shift_seq = 0;
                let mut room_tx_seq = 0;
                let mut dynamic_array_tx = false;
                let mut shift_receipt = false;
                let mut overlay_complete = false;
                let mut pending_snap_ops: Vec<Op> = Vec::new();
                let mut snapshot_pal_styles: Vec<sheetcore::style::CellStyle> = Vec::new();
                let mut snap_builder: Option<PreparedGuestSnapshotBuilder> = None;
                let mut delta_builder: Option<DeltaCollector> = None;
                let mut conn_room_id = String::new();
                let mut conn_welcome_wm = 0u64;
                let mut conn_welcome_srev = 0usize;
                let mut recv_sess: Option<sheetcore::wire::Session> = None;
                let mut pending_sender: Option<sheetcore::wire::Session> = None;

                let (sort_ack, sort_replies) = channel();
                let sort_replies = Arc::new(Mutex::new(sort_replies));
                let connection = Arc::new(());
                let mut active_vote: Weak<Mutex<Option<Sender<bool>>>> = Weak::new();
                let mut reader = reader;
                loop {
                    let allow_binary = got_welcome && recv_sess.is_some();
                    let Ok(Some(frame)) = read_wire_frame(&mut reader, MAX_LINE, allow_binary) else { break };
                    let mut plaintext_denied = false;
                    let msg: Option<Msg> = match frame {
                        WireFrame::Binary(body) => {
                            let Some(se) = recv_sess.as_mut() else { break };
                            match se.open_binary_frame_owned(body) {
                                Some(sheetcore::wire::DecodedWireFrame::Text(plain)) => {
                                    serde_json::from_str::<Msg>(&plain).ok()
                                }
                                Some(sheetcore::wire::DecodedWireFrame::Compact(bytes)) => {
                                    sheetcore::sync::decode_msg_compact(&bytes)
                                }
                                None => break,
                            }
                        }
                        WireFrame::Text(line) => {
                            if let Some(se) = recv_sess.as_mut() {
                                match se.open(&line) {
                                    Some(plain) => serde_json::from_str::<Msg>(&plain).ok(),
                                    None => match serde_json::from_str::<Msg>(&line) {
                                        Ok(msg @ Msg::Denied { .. }) if !got_welcome => {
                                            plaintext_denied = true;
                                            Some(msg)
                                        }
                                        _ => break,
                                    },
                                }
                            } else {
                                match serde_json::from_str::<Msg>(&line) {
                                    Ok(msg @ (Msg::ChallengeSalt { .. } | Msg::Challenge { .. })) => Some(msg),
                                    _ => break,
                                }
                            }
                        }
                    };
                    let mut msg = match msg {
                        Some(m) => m,
                        // 入房后认不出的报文（例如更新版本宿主的新消息类型）跳过即可，
                        // 断开只会换来无限重连；握手阶段认不出才断开
                        None if got_welcome => continue,
                        None => break,
                    };
                    // 初始快照分片按条过滤越界坐标，避免单条越界记录吞掉 SnapshotChunk{last:true}/Snapshot 导致永远不触发 SnapshotDone
                    match &mut msg {
                        Msg::SnapshotChunk { ops, .. } | Msg::Snapshot { ops } => {
                            ops.retain(|o| {
                                o.row < sheetcore::sync::MAX_ROWS
                                    && o.col < sheetcore::sync::MAX_COLS
                            });
                        }
                        _ => {}
                    }
                    if !msg.is_within_limits() {
                        continue;
                    }
                    if !got_welcome && !matches!(msg, Msg::ChallengeSalt { .. } | Msg::Challenge { .. }
                        | Msg::Welcome { .. } | Msg::Denied { .. }) {
                        break;
                    }
                    match msg {
                        Msg::ChallengeSalt {
                            nonce,
                            salt,
                            room_salt,
                            protocol_gen,
                            min_protocol_gen,
                        } if recv_sess.is_none() => {
                            guest_conn_nonce.store(nonce, Ordering::Release);
                            let Some(raw) = sheetcore::wire::b64_decode(&salt).filter(|s| s.len() == 16) else { break };
                            let Some(room_raw) = sheetcore::wire::b64_decode(&room_salt).filter(|s| s.len() == 16) else {
                                let neg = sheetcore::sync::negotiate_with_current(
                                    sheetcore::sync::PROTOCOL_GEN_LEGACY_UNENCRYPTED,
                                    sheetcore::sync::PROTOCOL_GEN_LEGACY_UNENCRYPTED,
                                );
                                *lock_unpoison(&protocol_negotiation_for_reader) = Some(neg);
                                *lock_unpoison(&protocol_upgrade_notice_for_reader) = None;
                                let _ = evt_tx.send(NetEvent::Denied(
                                    neg.denial_message(sheetcore::sync::ProtocolRole::Guest)
                                        .unwrap_or_else(|| "对方的 CELLAN 版本过旧，协作协议不兼容；请双方升级到同一版本".into()),
                                ));
                                denied = true;
                                break;
                            };
                            if protocol_gen > 0 {
                                let eff_min = if min_protocol_gen > 0 {
                                    min_protocol_gen
                                } else {
                                    protocol_gen.min(1)
                                };
                                let pre_neg =
                                    sheetcore::sync::negotiate_with_current(protocol_gen, eff_min);
                                if let Some(reason) =
                                    pre_neg.denial_message(sheetcore::sync::ProtocolRole::Guest)
                                {
                                    *lock_unpoison(&protocol_negotiation_for_reader) = Some(pre_neg);
                                    *lock_unpoison(&protocol_upgrade_notice_for_reader) = None;
                                    let _ = evt_tx.send(NetEvent::Denied(reason));
                                    denied = true;
                                    break;
                                }
                            }
                            let room_key = match &room_cache {
                                Some((cached_salt, key)) if *cached_salt == room_salt => *key,
                                _ => {
                                    let key = sheetcore::wire::RoomKey::derive(&password, &room_raw);
                                    room_cache = Some((room_salt.clone(), key));
                                    key
                                }
                            };
                            let client_sess = sheetcore::wire::Session::client_side(&room_key, &raw);
                            let mut sender_sess = client_sess.fork_sender();
                            recv_sess = Some(client_sess);
                            if !pending_sorts.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
                                || pending_structure_for_reader.load(Ordering::Acquire)
                                || unconfirmed_styles_for_reader.swap(0, Ordering::AcqRel) > 0
                            {
                                resume_state = None;
                            }
                            let force_snapshot = full_reader.swap(false,Ordering::AcqRel);
                            if force_snapshot { resume_state = None; }
                            let (resume_room, resume_watermark, resume_struct_rev) =
                                resume_state.clone().unwrap_or_default();
                            let hello = Msg::Hello {
                                site,
                                name: name.clone(),
                                doc: doc.clone(),
                                proof: room_key.proof(nonce),
                                auth: client_auth.clone(),
                                protocol_gen: sheetcore::sync::PROTOCOL_GEN_CURRENT,
                                min_protocol_gen: sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
                                cell_shifts: true,
                                room_tx: true,
                                full_tx_overlay: true,
                                conditional_paste: true,
                                reorder_tx: true,
                                table_image_sync: true,
                                sort_permutation: true,
                                palette_styles: true,
                                resume_room,
                                resume_watermark,
                                resume_struct_rev,
                                binary_v3: true,
                                compact_v3: true,
                                overlay_unicode_labels: true,
                                pivot_sync: true,
                                validation_sync: true,
                                table_filter_sync: true,
                                base_hash: if synced_once || force_snapshot {
                                    String::new()
                                } else {
                                    initial_base_hash.clone()
                                },
                            };
                            let frame = sender_sess.seal(&serde_json::to_string(&hello).unwrap());
                            if write_line(&mut write_half, &frame).is_err() {
                                break;
                            }
                            pending_sender = Some(sender_sess);
                        }
                        Msg::Challenge { .. } | Msg::ChallengeSalt { .. } => {
                            let neg = sheetcore::sync::negotiate_with_current(
                                sheetcore::sync::PROTOCOL_GEN_LEGACY_UNENCRYPTED,
                                sheetcore::sync::PROTOCOL_GEN_LEGACY_UNENCRYPTED,
                            );
                            *lock_unpoison(&protocol_negotiation_for_reader) = Some(neg);
                            *lock_unpoison(&protocol_upgrade_notice_for_reader) = None;
                            let _ = evt_tx.send(NetEvent::Denied(
                                neg.denial_message(sheetcore::sync::ProtocolRole::Guest)
                                    .unwrap_or_else(|| "宿主未提供兼容的加密握手，请升级宿主后重新共享".into()),
                            ));
                            denied = true;
                            break;
                        }
                        Msg::Welcome {
                            peers,
                            doc: remote_doc,
                            protocol_gen,
                            min_protocol_gen,
                            delta_sync,
                            clock,
                            batch_ops,
                            cell_shifts,
                            room_tx,
                            full_tx_overlay,
                            conditional_paste,
                            reorder_tx,
                            table_image_sync,
                            pivot_sync,
                            validation_sync,
                            table_filter_sync,
                            sort_permutation,
                            structural_ack,
                            thread_changes,
                            palette_styles,
                            room_id,
                            watermark,
                            structure_revision,
                            binary_v3,
                            compact_v3,
                            acked_op_ts,
                            ..
                        } if !got_welcome => {
                            let eff_gen = sheetcore::sync::infer_legacy_protocol_gen(
                                protocol_gen,
                                reorder_tx,
                            );
                            let eff_min = if min_protocol_gen > 0 {
                                min_protocol_gen
                            } else {
                                eff_gen.min(1)
                            };
                            let negotiation =
                                sheetcore::sync::negotiate_with_current(eff_gen, eff_min);
                            if let Some(reason) =
                                negotiation.denial_message(sheetcore::sync::ProtocolRole::Guest)
                            {
                                *lock_unpoison(&protocol_negotiation_for_reader) =
                                    Some(negotiation);
                                *lock_unpoison(&protocol_upgrade_notice_for_reader) = None;
                                let _ = evt_tx.send(NetEvent::Denied(reason));
                                denied = true;
                                break;
                            }
                            let caps = sheetcore::sync::ProtocolCapabilities::from_welcome_fields(
                                protocol_gen,
                                reorder_tx,
                                cell_shifts,
                                sort_permutation,
                                palette_styles,
                                room_tx,
                                full_tx_overlay,
                                conditional_paste,
                                table_image_sync,
                                pivot_sync,
                                validation_sync,
                                table_filter_sync,
                                batch_ops,
                                structural_ack,
                                thread_changes,
                                binary_v3,
                                compact_v3,
                            );
                            let same_document_title = {
                                #[cfg(windows)]
                                {
                                    remote_doc == doc
                                        || remote_doc.to_lowercase() == doc.to_lowercase()
                                }
                                #[cfg(not(windows))]
                                {
                                    remote_doc == doc
                                }
                            };
                            if require_same_document && !same_document_title {
                                let _ = evt_tx.send(NetEvent::Denied("共享地址已属于另一工作簿，请刷新协作会话".into()));
                                denied = true;
                                break;
                            }
                            let prev_room_id = connected_room_id_for_reader
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .clone();
                            if room_id.is_empty() && (lock_path.is_some() || synced_once || !prev_room_id.is_empty()) {
                                let _ = evt_tx.send(NetEvent::Denied(
                                    "宿主未提供会话标识，无法确认原工作簿。请在新标签页使用邀请加入".into(),
                                ));
                                denied = true;
                                break;
                            }
                            if prev_room_id.is_empty()
                                && let Some(ref want_session) = expected_session
                                && !want_session.is_empty()
                                && room_id != *want_session
                            {
                                let _ = evt_tx.send(NetEvent::Denied(
                                    "共享地址上的协作会话已变更，为保护当前工作簿未直接覆盖，请在新标签页重新加入".into(),
                                ));
                                denied = true;
                                break;
                            }
                            // 断线自动重连时同样核实会话身份：
                            // 同会话直接放行；若会话号已变，仅当共享原文件旁占用卡确认了新宿主（合法房主接任）时才允许覆盖。
                            // 注意：此处已完成加密握手拿到已认证 Welcome，不再受跨机本地时钟偏差的 `is_fresh` 限制。
                            if (synced_once || !prev_room_id.is_empty())
                                && room_id != prev_room_id
                            {
                                let verified_failover = lock_path.as_deref().is_some_and(|p| {
                                    crate::session_lock::read(p).is_some_and(|info| {
                                        !info.session.is_empty() && info.session == room_id
                                    })
                                });
                                if !verified_failover {
                                    let _ = evt_tx.send(NetEvent::Denied(
                                        "原共享会话已结束且该地址已被新房间占用，已停止自动重连以保护当前工作簿".into(),
                                    ));
                                    denied = true;
                                    break;
                                }
                            }
                            {
                                let mut current = lock_unpoison(&connected_room_id_for_reader);
                                let same_room = !current.is_empty() && *current == room_id;
                                if same_room {
                                    acked_op_ts_for_reader.fetch_max(acked_op_ts, Ordering::AcqRel);
                                    last_wm_for_reader.fetch_max(watermark, Ordering::AcqRel);
                                } else {
                                    // 已同步但未写盘的修改随新快照进入新的序号空间。旧房间尚未确认的
                                    // 格式和工作表设置没有可跨房间重放的坐标，不能让新快照覆盖原稿。
                                    let min = min_saved_wm_for_reader.load(Ordering::Acquire);
                                    if !current.is_empty() && min != 0 {
                                        if min > last_wm_for_reader.load(Ordering::Acquire) {
                                            let _ = evt_tx.send(NetEvent::Denied(UNCONFIRMED_TAKEOVER.into()));
                                            denied = true;
                                            break;
                                        }
                                        min_saved_wm_for_reader.store(watermark, Ordering::Release);
                                    }
                                    acked_op_ts_for_reader.store(acked_op_ts, Ordering::Release);
                                    last_wm_for_reader.store(watermark, Ordering::Release);
                                    *current = room_id.clone();
                                }
                            }
                            if !remote_doc.trim().is_empty() {
                                *connected_doc_title_for_reader
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner()) = remote_doc.clone();
                            }
                            let use_compact = caps.uses_compact_v3();
                            host_compact_flag.store(use_compact, Ordering::Release);
                            reader_generation.fetch_add(1,Ordering::AcqRel);
                            ack_for_reader.store(caps.structural_ack,Ordering::Release);
                            shift_cap_reader.store(caps.cell_shifts, Ordering::Release);
                            room_tx_cap_reader.store(caps.room_tx, Ordering::Release);
                            full_tx_overlay_cap_reader.store(caps.full_tx_overlay, Ordering::Release);
                            conditional_paste_cap_reader.store(caps.conditional_paste, Ordering::Release);
                            table_image_sync_cap_reader.store(caps.table_image_sync, Ordering::Release);
                            pivot_sync_cap_reader.store(caps.pivot_sync, Ordering::Release);
                            validation_sync_cap_reader.store(caps.validation_sync, Ordering::Release);
                            table_filter_cap_reader.store(caps.supports_table_filter_bundle(), Ordering::Release);
                            thread_changes_for_reader.store(caps.thread_changes, Ordering::Release);
                            palette_for_reader.store(caps.palette_styles, Ordering::Release);
                            let upgrade_notice = negotiation
                                .upgrade_notice(sheetcore::sync::ProtocolRole::Guest, None);
                            dynamic_array_tx = caps.supports_dynamic_array_tx();
                            *lock_unpoison(&protocol_negotiation_for_reader) = Some(negotiation);
                            *lock_unpoison(&protocol_upgrade_notice_for_reader) =
                                upgrade_notice.clone();
                            got_welcome = true;
                            in_initial_snapshot = true;
                            pending_snap_ops.clear();
                            snapshot_pal_styles.clear();
                            snap_builder = (!delta_sync
                                && fast_handoff_for_reader.load(Ordering::Acquire))
                            .then(|| {
                                PreparedGuestSnapshotBuilder::new(
                                    seed_styles_for_reader.lock().unwrap_or_else(|e| e.into_inner()).clone(),
                                )
                            });
                            delta_builder = (delta_sync && fast_handoff_for_reader.load(Ordering::Acquire))
                                .then(|| DeltaCollector::new(site));
                            conn_room_id = room_id;
                            conn_welcome_wm = watermark;
                            conn_welcome_srev = structure_revision;
                            if !delta_sync {
                                resume_state = None;
                            }
                            if let Some(se) = pending_sender.take() {
                                *send_sess.lock().unwrap_or_else(|e| e.into_inner()) = Some(GuestSend {
                                    last_cell_ts: 0,
                                    sess: se,
                                    batch_ops: caps.batch_ops,
                                    sort_permutation: caps.sort_permutation,
                                    binary_v3: caps.binary_v3,
                                    compact_v3: use_compact,
                                    use_lz4: caps.supports_lz4_v3(),
                                    use_compact_v8: caps.supports_compact_perf_v8(),
                                    scratch: Vec::new(),
                                    acks: sort_replies.clone(),
                                });
                            }
                            if let Ok(clone) = connected.try_clone() {
                                let _ = clone.set_write_timeout(Some(Duration::from_secs(10)));
                                *writer.lock().unwrap_or_else(|e| e.into_inner()) = Some(BufWriter::with_capacity(128 * 1024, clone));
                            }
                            connected_flag.store(true, Ordering::SeqCst);
                            let _ = evt_tx.send(NetEvent::Connected);
                            let _ = evt_tx.send(NetEvent::Welcome {
                                room_id: conn_room_id.clone(), peers, delta_sync, clock,
                            });
                            if let Some(message) = upgrade_notice {
                                let _ = evt_tx.send(NetEvent::ProtocolUpgradeNotice {
                                    negotiation,
                                    message,
                                });
                            }
                        }
                        Msg::Denied { reason } => {
                            if plaintext_denied && synced_once {
                                // 已认证会话断线重连期间收到未认证明文 Denied（可能是中间人伪造）：按断线退避重试，不永久终止重连
                                break;
                            }
                            write_deny_for_reader.fetch_add(1, Ordering::AcqRel);
                            if let Some((_, guard)) = lock_unpoison(&pending_exit).take() {
                                guard.mark_rejected();
                            }
                            let _ = evt_tx.send(NetEvent::Denied(reason));
                            denied = true;
                            break;
                        }
                        Msg::SortReply { first_ts, outcome } => { let _ = sort_ack.send((first_ts,outcome)); }
                        Msg::SortRepairDone { first_ts } => { let _ = evt_tx.send(NetEvent::SortRepairDone(first_ts)); }
                        Msg::SortCommitted { first_ts } => {
                            if let Some(batch) = pending_sorts.lock().unwrap_or_else(|e| e.into_inner()).remove(&first_ts) {
                                if !batch.styles.is_empty() { let _ = evt_tx.send(NetEvent::CommittedSortStyles(batch)); }
                            }
                        }
                        Msg::SortRepairs { sheet, first_ts, items } => {
                            let _ = evt_tx.send(NetEvent::SortRepairs { sheet,first_ts,items });
                        }
                        Msg::SortPermutation(plan) => {
                            unrelated_change |= !in_initial_snapshot;
                            if active_vote.upgrade().is_some_and(|v| v.lock().unwrap_or_else(|e| e.into_inner()).is_some()) { break; }
                            let first_ts = plan.first_ts;
                            let (tx,rx) = channel();
                            let vote = SortVote { sender: Arc::new(Mutex::new(Some(tx))), connection: Arc::downgrade(&connection) };
                            active_vote = Arc::downgrade(&vote.sender);
                            let deadline_vote = active_vote.clone();
                            let connected_to_offer = vote.connection.clone();
                            if evt_tx.send(NetEvent::Sort(plan, vote)).is_err() { break; }
                            let current_replies = sort_replies.clone();
                            let session = send_sess.clone();
                            let Ok(response_raw) = connected.try_clone() else { break };
                            let _ = response_raw.set_write_timeout(Some(Duration::from_secs(10)));
                            let mut response = BufWriter::new(response_raw);
                            spawn_collecting_thread(move || {
                                // A busy UI may take longer than a previous-version peer's
                                // deadline. Request its ordinary cells before that deadline.
                                // The one-shot vote prevents late work from applying twice.
                                let accepted = SortVote::wait(rx,deadline_vote,Duration::from_secs(15));
                                if connected_to_offer.upgrade().is_none() { return; }
                                let mut session = session.lock().unwrap_or_else(|e| e.into_inner());
                                let Some(gs) = session.as_mut() else { return };
                                if !gs.sort_permutation || !Arc::ptr_eq(&gs.acks, &current_replies) { return; }
                                let outcome = if accepted { SortResponse::Accepted } else { SortResponse::NeedCells };
                                let line = serde_json::to_string(&Msg::SortReply { first_ts, outcome }).unwrap();
                                if gs.write_plain(&mut response, &line).is_err() {
                                    let _ = response.get_ref().shutdown(std::net::Shutdown::Both);
                                }
                            });
                        }
                        Msg::SnapshotChunk { ops, last: false } => {
                            if in_initial_snapshot {
                                if let Some(b) = snap_builder.as_mut() {
                                    if !ops.is_empty() {
                                        b.apply_ops(ops);
                                    }
                                } else if let Some(d) = delta_builder.as_mut() {
                                    d.push(&evt_tx, ops);
                                } else if !ops.is_empty() {
                                    pending_snap_ops.extend(ops);
                                    if pending_snap_ops.len() >= SNAPSHOT_EVENT_COALESCE {
                                        let _ = evt_tx.send_snapshot_batch(NetEvent::Ops(
                                            std::mem::take(&mut pending_snap_ops),
                                        ));
                                    }
                                }
                            } else if !ops.is_empty() {
                                // Live cell batches also use nonterminal SnapshotChunk frames.
                                let _ = evt_tx.send(NetEvent::Ops(ops));
                            }
                        }
                        Msg::SnapshotChunk { ops, last: true } | Msg::Snapshot { ops } => {
                            if shift_parts != 0 && !overlay_complete { break; }
                            in_initial_snapshot = false;
                            let done = if let Some(mut b) = snap_builder.take() {
                                if !ops.is_empty() {
                                    b.apply_ops(ops);
                                }
                                NetEvent::PreparedSnapshotDone(Box::new(b.finish()))
                            } else if let Some(mut d) = delta_builder.take() {
                                d.push(&evt_tx, ops);
                                d.finish()
                            } else {
                                pending_snap_ops.extend(ops);
                                if !pending_snap_ops.is_empty() {
                                    let _ = evt_tx.send(NetEvent::Ops(std::mem::take(
                                        &mut pending_snap_ops,
                                    )));
                                }
                                NetEvent::SnapshotDone
                            };
                            synced_once = true;
                            if !conn_room_id.is_empty() && conn_welcome_wm >= 1 {
                                resume_state = Some((
                                    conn_room_id.clone(),
                                    conn_welcome_wm,
                                    conn_welcome_srev,
                                ));
                            }
                            finish_shift_snapshot(&evt_tx, &shift_pending_reader, &room_tx_pending_reader, shift_receipt, done);
                            if pending_snap_ops.capacity() > 0 {
                                pending_snap_ops = Vec::new();
                            }
                            if snapshot_pal_styles.capacity() > 0 {
                                snapshot_pal_styles = Vec::new();
                            }
                            if shift_overlay.capacity() > 0 {
                                shift_overlay = Vec::new();
                            }
                            crate::recalc_sched::collect_current_thread_heap();
                        }
                        Msg::Watermark { seq, structure_revision, ack_site, ack_ts } => {
                            if ack_site == site && ack_ts > 0 {
                                acked_op_ts_for_reader.fetch_max(ack_ts, Ordering::AcqRel);
                                finish_guest_flush(&pending_exit, &acked_op_ts_for_reader, &unconfirmed_styles_for_reader);
                            }
                            if advance_watermark(seq, std::mem::take(&mut unrelated_change) || ack_ts > 0, false) {
                                evt_tx.notify_wake();
                            }
                            if synced_once && !conn_room_id.is_empty() {
                                resume_state =
                                    Some((conn_room_id.clone(), seq, structure_revision));
                            } else {
                                conn_welcome_wm = conn_welcome_wm.max(seq);
                                conn_welcome_srev = structure_revision;
                            }
                        }
                        Msg::Op(op) => {
                            unrelated_change |= !in_initial_snapshot;
                            if let Some(d) = delta_builder.as_mut() {
                                d.push(&evt_tx, vec![op]);
                            } else {
                                let _ = evt_tx.send(NetEvent::Ops(vec![op]));
                            }
                        }
                        Msg::Ops { ops } => {
                            unrelated_change |= !in_initial_snapshot;
                            if let Some(d) = delta_builder.as_mut() {
                                d.push(&evt_tx, ops);
                            } else {
                                let _ = evt_tx.send(NetEvent::Ops(ops));
                            }
                        }
                        Msg::CellShiftRejected {id,phase,reason} if shift_cap_reader.load(Ordering::Acquire) => {
                            reject_pending_shift(&evt_tx, &shift_pending_reader, id, phase, reason);
                        }
                        Msg::CellShiftResync if shift_cap_reader.load(Ordering::Acquire) => {
                            full_reader.store(true, Ordering::Release);
                            let _ = evt_tx.send(NetEvent::Error("工作表位置已变更，此次更改未执行，正在同步最新工作表".into()));
                            break;
                        }
                        Msg::CellShiftCommitted { site, id, phase, first_ts, seq, patch } => {
                            if in_initial_snapshot || !shift_cap_reader.load(Ordering::Acquire) { break; }
                            if seq > shift_seq {
                                shift_seq = seq;
                                advance_watermark(seq, true, true);
                                let _ = evt_tx.send(NetEvent::CellShiftCommitted {site,id,phase,first_ts,seq,patch,snapshot:false});
                            }
                        }
                        Msg::CellShiftOverlayPart { seq, index, last, data, raw_data } => {
                            if !shift_cap_reader.load(Ordering::Acquire) || !in_initial_snapshot || overlay_complete || index != shift_parts || index>0 && seq!=shift_seq { break; }
                            if !raw_data.is_empty() {
                                shift_overlay.extend_from_slice(&raw_data);
                            } else {
                                let Ok(bytes) = hex::decode(data) else { break };
                                shift_overlay.extend(bytes);
                            }
                            shift_parts += 1;
                            shift_seq = seq;
                            if last {
                                let Ok(overlay)=serde_json::from_slice::<CellShiftOverlay>(&shift_overlay) else {break};
                                if overlay.format_version() > sheetcore::cell_shift_patch::CURRENT_OVERLAY_FORMAT_VERSION {
                                    let _ = evt_tx.send(NetEvent::Denied(format!(
                                        "宿主快照元数据版本（v{}）高于当前客户端支持版本（v{}），请升级客户端后加入",
                                        overlay.format_version(),
                                        sheetcore::cell_shift_patch::CURRENT_OVERLAY_FORMAT_VERSION,
                                    )));
                                    denied = true;
                                    break;
                                }
                                if seq > 0
                                    && !overlay.is_full_state()
                                    && room_tx_cap_reader.load(Ordering::Acquire)
                                    && !full_tx_overlay_cap_reader.load(Ordering::Acquire)
                                {
                                    let _ = evt_tx.send(NetEvent::Denied(
                                        "协作宿主版本较旧，已执行坐标变换且缺少完整元数据快照，请宿主升级后再加入".into(),
                                    ));
                                    denied = true;
                                    break;
                                }
                                if !overlay.wire_valid() {
                                    eprintln!("[net] rejected invalid CellShiftOverlay from host (seq={seq})");
                                    break;
                                }
                                shift_overlay=Vec::new();
                                overlay_complete = true;
                                if let Some(b) = snap_builder.as_mut() {
                                    b.set_overlay_hints(
                                        overlay.sheet_names().into_iter().map(str::to_owned).collect(),
                                        overlay.biff8_source().is_some(),
                                    );
                                }
                                let _ = evt_tx.send(NetEvent::CellShiftOverlay {overlay:Arc::new(overlay),seq});
                            }
                        }
                        Msg::CellShiftReceipt {site:author,id,phase,first_ts,seq,patch} => {
                            if !in_initial_snapshot || author!=site {break;}
                            let pending=lock_unpoison(&shift_pending_reader);
                            if pending.as_ref().is_some_and(|(tid,p,_)|*tid==id && *p==phase) {
                                shift_receipt=true;
                                let _=evt_tx.send(NetEvent::CellShiftCommitted {site,id,phase,first_ts,seq,patch,snapshot:true});
                            }
                        }
                        Msg::RoomTxRejected { id, phase, reason } if room_tx_cap_reader.load(Ordering::Acquire) => {
                            reject_pending_room_tx(&evt_tx, &room_tx_pending_reader, id, phase, reason);
                        }
                        Msg::RoomTxCommitted { site, id, phase, first_ts, seq, patch } => {
                            if patch.needs_dynamic_array_sync() && !dynamic_array_tx { break; }
                            if in_initial_snapshot || !room_tx_cap_reader.load(Ordering::Acquire) || (patch.needs_table_image_sync() && !table_image_sync_cap_reader.load(Ordering::Acquire)) || (patch.needs_validation_sync() && !validation_sync_cap_reader.load(Ordering::Acquire)) || (matches!(*patch,RoomTxPatch::ConditionalPaste(_)) && !conditional_paste_cap_reader.load(Ordering::Acquire)) { break; }
                            if seq > room_tx_seq {
                                room_tx_seq = seq;
                                advance_watermark(seq, true, true);
                                if matches!(
                                    *patch,
                                    RoomTxPatch::AxisPermute(_)
                                        | RoomTxPatch::CellShift(_)
                                        | RoomTxPatch::DeleteRowIntervals(_)
                                        | RoomTxPatch::AxisStructural(_)
                                        | RoomTxPatch::Subtotal(_)
                                ) || matches!(&*patch, RoomTxPatch::SheetTab(st) if st.changes_sheet_topology())
                                {
                                    shift_seq = shift_seq.max(seq);
                                }
                                let _ = evt_tx.send(NetEvent::RoomTxCommitted { site, id, phase, seq, first_ts, patch, snapshot: false });
                            }
                        }
                        Msg::RoomTxReceipt { site: author, id, phase, first_ts, seq, patch } => {
                            if patch.needs_dynamic_array_sync() && !dynamic_array_tx { break; }
                            if !in_initial_snapshot || author != site { break; }
                            let pending = lock_unpoison(&room_tx_pending_reader);
                            if pending.as_ref().is_some_and(|(tid, p, _)| *tid == id && *p == phase) {
                                shift_receipt = true;
                                let _ = evt_tx.send(NetEvent::RoomTxCommitted { site, id, phase, seq, first_ts, patch, snapshot: true });
                            }
                        }
                        Msg::PivotSyncRejected { id, reason } if pivot_sync_cap_reader.load(Ordering::Acquire) => {
                            let _ = evt_tx.send(NetEvent::PivotSyncRejected { id, reason });
                        }
                        Msg::PivotSyncCommitted { site, id, first_ts, seq, patch } => {
                            if in_initial_snapshot || !pivot_sync_cap_reader.load(Ordering::Acquire) { break; }
                            if seq > room_tx_seq {
                                room_tx_seq = seq;
                                advance_watermark(seq, true, true);
                                if patch.changes_sheets() {
                                    shift_seq = shift_seq.max(seq);
                                }
                                let _ = evt_tx.send(NetEvent::PivotSyncCommitted { site, id, first_ts, seq, patch });
                            }
                        }
                        Msg::StructureRevision { revision } => {
                            let _ = evt_tx.send(NetEvent::StructureRevision(revision));
                        }
                        Msg::StructuralRejected { reason } => {
                            let _ = evt_tx.send(NetEvent::StructuralRejected(reason));
                        }
                        Msg::StructuralLog { items } => {
                            let _ = evt_tx.send(NetEvent::StructuralHistory(items));
                        }
                        Msg::Structural { site, sheet, op } => {
                            unrelated_change |= !in_initial_snapshot;
                            if let Some((_, _, srev)) = resume_state.as_mut() {
                                *srev = srev.saturating_add(1);
                            }
                            let _ = evt_tx.send(NetEvent::Structural { site, sheet, op });
                        }
                        Msg::StyleOp { site: author, sheet, items, .. } => {
                            unrelated_change |= !in_initial_snapshot && author != site;
                            if author == site {
                                confirm_guest_style(&pending_exit, &acked_op_ts_for_reader, &unconfirmed_styles_for_reader);
                            }
                            let items = items.into_iter().map(|(r,c,s)| (sheet,r,c,s)).collect();
                            let event = if author == site { NetEvent::ConfirmedStyles(items) } else {
                                NetEvent::Styles { site: author, items, snapshot: false }
                            };
                            let _ = evt_tx.send(event);
                        }
                        Msg::StylePaletteOp { site: author, sheet, palette, items, .. } => {
                            unrelated_change |= !in_initial_snapshot && author != site;
                            if author == site {
                                confirm_guest_style(&pending_exit, &acked_op_ts_for_reader, &unconfirmed_styles_for_reader);
                            }
                            if author != site && items.len() > STYLE_PALETTE_EVENT_THRESHOLD {
                                if items.iter().all(|&(_, _, idx)| (idx as usize) < palette.len()) {
                                    let _ = evt_tx.send(NetEvent::StylePalette {
                                        site: author,
                                        sheet,
                                        palette,
                                        items,
                                        snapshot: false,
                                    });
                                }
                            } else if let Some(decoded) = sheetcore::sync::decode_style_palette(&palette, &items) {
                                let items = decoded.into_iter().map(|(r, c, s)| (sheet, r, c, s)).collect();
                                let event = if author == site {
                                    NetEvent::ConfirmedStyles(items)
                                } else {
                                    NetEvent::Styles { site: author, items, snapshot: false }
                                };
                                let _ = evt_tx.send(event);
                            }
                        }
                        Msg::StyleSnapshot { items } => {
                            if let Some(b) = snap_builder.as_mut() {
                                b.apply_style_snapshot(items);
                            } else {
                                let _ = evt_tx.send_snapshot_batch(NetEvent::Styles {
                                    site: 0,
                                    items,
                                    snapshot: true,
                                });
                            }
                        }
                        Msg::StylePaletteSnapshot { palette, items } => {
                            if let Some(b) = snap_builder.as_mut() {
                                b.apply_style_palette_snapshot(&palette, &items);
                            } else if let Some(decoded) =
                                sheetcore::sync::decode_style_snapshot_palette(&palette, &items)
                            {
                                let _ = evt_tx.send_snapshot_batch(NetEvent::Styles {
                                    site: 0,
                                    items: decoded,
                                    snapshot: true,
                                });
                            }
                        }
                        Msg::StylePaletteDef { styles } => {
                            if in_initial_snapshot {
                                if let Some(b) = snap_builder.as_mut() {
                                    b.apply_style_palette_def(styles);
                                } else {
                                    snapshot_pal_styles.extend(styles);
                                }
                            }
                        }
                        Msg::StylePaletteRefs { items } => {
                            if in_initial_snapshot {
                                if let Some(b) = snap_builder.as_mut() {
                                    b.apply_style_palette_refs(&items);
                                } else if !items.is_empty() {
                                    let decoded: Vec<(usize, u32, u32, sheetcore::style::CellStyle)> = items
                                        .into_iter()
                                        .filter_map(|(si, r, c, idx)| {
                                            snapshot_pal_styles
                                                .get(idx as usize)
                                                .map(|st| (si, r, c, st.clone()))
                                        })
                                        .collect();
                                    if !decoded.is_empty() {
                                        let _ = evt_tx.send_snapshot_batch(NetEvent::Styles {
                                            site: 0,
                                            items: decoded,
                                            snapshot: true,
                                        });
                                    }
                                }
                            }
                        }
                        Msg::AxisStyleOp { site: author, sheet, patch, .. } => {
                            unrelated_change |= !in_initial_snapshot && author != site;
                            if author == site {
                                confirm_guest_style(&pending_exit, &acked_op_ts_for_reader, &unconfirmed_styles_for_reader);
                            } else {
                                let _ = evt_tx.send(NetEvent::AxisStyles {
                                    site: author,
                                    sheet,
                                    patch,
                                    snapshot: false,
                                });
                            }
                        }
                        Msg::AxisStyleSnapshot { sheet, patch } => {
                            if let Some(b) = snap_builder.as_mut() {
                                b.apply_axis_snapshot(sheet, patch);
                            } else {
                                let _ = evt_tx.send_snapshot_batch(NetEvent::AxisStyles {
                                    site: 0,
                                    sheet,
                                    patch,
                                    snapshot: true,
                                });
                            }
                        }
                        Msg::MergeOp { site: msite, sheet, ts: _, r1, c1, r2, c2, on } => {
                            unrelated_change |= !in_initial_snapshot && msite != site;
                            if in_initial_snapshot
                                && let Some(b) = snap_builder.as_mut()
                            {
                                b.apply_merge(sheet, r1, c1, r2, c2, on);
                            } else {
                                let _ = evt_tx.send(NetEvent::Merge {
                                    site: msite,
                                    sheet,
                                    rect: (r1, c1, r2, c2),
                                    on,
                                });
                            }
                        }
                        Msg::MergeSnapshot { items } => {
                            if in_initial_snapshot
                                && let Some(b) = snap_builder.as_mut()
                            {
                                b.apply_merge_snapshot(items);
                            } else {
                                for (sheet, r1, c1, r2, c2, on) in items {
                                    let _ = evt_tx.send(NetEvent::Merge {
                                        site: 0,
                                        sheet,
                                        rect: (r1, c1, r2, c2),
                                        on,
                                    });
                                }
                            }
                        }
                        Msg::SheetMetaOp { site: msite, sheet, ts: _, kind } => {
                            let correction = msite == 0
                                && (kind.is_host_arbitrated_filter() || kind.is_host_arbitrated_meta());
                            unrelated_change |= !in_initial_snapshot && !correction && msite != site;
                            let _ = evt_tx.send(NetEvent::SheetMeta {
                                site: msite,
                                sheet,
                                kind,
                                snapshot: false,
                            });
                        }
                        Msg::SheetMetaSnapshot { items } => {
                            for (sheet, kind) in items {
                                let _ = evt_tx.send(NetEvent::SheetMeta {
                                    site: 0,
                                    sheet,
                                    kind,
                                    snapshot: true,
                                });
                            }
                        }
                        Msg::LockOk { site, name, sheet, row, col } => {
                            let _ = evt_tx.send(NetEvent::LockOk { site, name, sheet, row, col });
                        }
                        Msg::LockDeny { holder, holder_name, sheet, row, col, .. } => {
                            let _ = evt_tx.send(NetEvent::LockDeny {
                                holder,
                                holder_name,
                                sheet,
                                row,
                                col,
                            });
                        }
                        Msg::WriteDeny {
                            holder,
                            holder_name,
                            sheet,
                            row,
                            col,
                            revert_ops,
                            revert_styles,
                            revert_axis_styles,
                            revert_merge,
                        } => {
                            write_deny_for_reader.fetch_add(1, Ordering::AcqRel);
                            // A rejection may concern the first of many queued batches.
                            // Keep waiting for the final batch, including style echoes.
                            if !revert_styles.is_empty() || revert_axis_styles.is_some() {
                                confirm_guest_style(&pending_exit, &acked_op_ts_for_reader, &unconfirmed_styles_for_reader);
                            }
                            let _ = evt_tx.send(NetEvent::WriteRejected {
                                holder,
                                holder_name,
                                sheet,
                                row,
                                col,
                                revert_ops,
                                revert_styles,
                                revert_axis_styles,
                                revert_merge,
                            });
                        }
                        Msg::LockRelease { site, sheet, row, col } => {
                            let _ = evt_tx.send(NetEvent::LockRelease { site, sheet, row, col });
                        }
                        Msg::Saved { clock, watermark_seq, biff8, ooxml_charts, ooxml_revision, .. } => {
                            let _ = evt_tx.send(NetEvent::Saved {
                                acked_op_ts: acked_op_ts_for_reader.load(Ordering::Acquire),
                                room_id: conn_room_id.clone(), clock, watermark_seq, biff8, ooxml_charts, ooxml_revision,
                            });
                        }
                        Msg::SaveRejected { reason } => {
                            let _ = evt_tx.send(NetEvent::SaveRejected { reason });
                        }
                        Msg::AuditModeRejected { reason } => {
                            let _ = evt_tx.send(NetEvent::AuditModeRejected { reason });
                        }
                        Msg::RangeUnlockResult {
                            sheet,
                            title,
                            granted,
                            reason,
                        } => {
                            let _ = evt_tx.send(NetEvent::RangeUnlockResult {
                                sheet,
                                title,
                                granted,
                                reason,
                            });
                        }
                        Msg::CursorMsg(c) => {
                            let _ = evt_tx.send_cursor(NetEvent::Cursor(c));
                        }
                        Msg::Hello { site: s, name: n, .. } => {
                            let _ = evt_tx.send(NetEvent::PeerJoined(s, n, (s % 7) as u8));
                        }
                        Msg::Rename { site: s, name: n } => {
                            let _ = evt_tx.send(NetEvent::PeerRenamed(s, n));
                        }
                        Msg::UpdateAnnounce {
                            site: peer_site,
                            version,
                            size,
                            sha256,
                            sig,
                            notes,
                        } => {
                            if peer_site != site {
                                let manifest = crate::update::SignedManifest {
                                    version,
                                    exe: "CELLAN.exe".into(),
                                    size,
                                    sha256,
                                    sig,
                                    notes,
                                };
                                if crate::update::verify_manifest_sig(&manifest)
                                    && crate::update::is_newer(
                                        &manifest.version,
                                        crate::update::VERSION,
                                    )
                                {
                                    let _ = evt_tx.send(NetEvent::PeerUpdateOffer {
                                        peer_site,
                                        peer_name: String::new(),
                                        manifest,
                                    });
                                }
                            }
                        }
                        Msg::UpdatePull {
                            from_site,
                            to_site,
                            version,
                        } => {
                            if to_site == site && from_site != site {
                                let out_tx = cmd_tx_for_stream.clone();
                                let low_q = guest_low_prio_for_reader.clone();
                                let use_compact_bin = host_compact_flag.clone();
                                client_seeder_queue.enqueue(UpdateSeedJob {
                                    my_site: site,
                                    to_site: from_site,
                                    req_version: version,
                                    seed_override: client_seed_override.clone(),
                                    alive: alive.clone(),
                                    use_compact_bin,
                                    send_slice: Box::new(move |payload, timeout| {
                                        let (lock, cvar) = &*low_q;
                                        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
                                        if g.1 {
                                            return SendSliceOutcome::Closed;
                                        }
                                        if g.0.len() >= LOW_PRIO_UPDATE_CAP {
                                            if timeout.is_zero() {
                                                return SendSliceOutcome::Stalled;
                                            }
                                            let deadline = std::time::Instant::now() + timeout;
                                            while g.0.len() >= LOW_PRIO_UPDATE_CAP && !g.1 {
                                                let Some(rem) = deadline.checked_duration_since(
                                                    std::time::Instant::now(),
                                                ) else {
                                                    return SendSliceOutcome::Stalled;
                                                };
                                                if rem.is_zero() {
                                                    return SendSliceOutcome::Stalled;
                                                }
                                                let (g2, wait_res) = cvar
                                                    .wait_timeout(g, rem)
                                                    .unwrap_or_else(|e| e.into_inner());
                                                g = g2;
                                                if wait_res.timed_out()
                                                    && g.0.len() >= LOW_PRIO_UPDATE_CAP
                                                    && !g.1
                                                {
                                                    return SendSliceOutcome::Stalled;
                                                }
                                            }
                                            if g.1 {
                                                return SendSliceOutcome::Closed;
                                            }
                                        }
                                        g.0.push_back(payload);
                                        drop(g);
                                        if out_tx.send(Cmd::PumpUpdate).is_ok() {
                                            SendSliceOutcome::Sent
                                        } else {
                                            SendSliceOutcome::Closed
                                        }
                                    }),
                                });
                            }
                        }
                        Msg::UpdateSlice {
                            from_site,
                            to_site,
                            version,
                            offset,
                            total,
                            data_b64,
                            raw_data,
                            done,
                        } => {
                            if to_site == site && from_site != site {
                                accept_incoming_update_slice(
                                    &client_update_dl,
                                    &evt_tx,
                                    from_site,
                                    &version,
                                    offset,
                                    total,
                                    &data_b64,
                                    &raw_data,
                                    done,
                                );
                            }
                        }
                        Msg::AuditIdentity {
                            site: id_site,
                            name,
                            os_user,
                            machine,
                            pubkey_hex,
                            ..
                        } => {
                            let _ = evt_tx.send(NetEvent::PeerAuditIdentity {
                                site: id_site,
                                author: sheetcore::audit::AuditAuthor {
                                    display_name: name,
                                    os_user,
                                    machine,
                                    pubkey_hex,
                                },
                            });
                        }
                        Msg::AuditSync {
                            doc_id,
                            head_seq,
                            payload_b64,
                        } => {
                            let _ = evt_tx.send(NetEvent::AuditSync {
                                doc_id,
                                head_seq,
                                payload_b64,
                            });
                        }
                        Msg::Bye { site: s } => {
                            let _ = evt_tx.send(NetEvent::PeerLeft(s));
                        }
                        Msg::HostClosing { site: host_site, session } => {
                            let closing_session = if !session.is_empty() {
                                session
                            } else {
                                conn_room_id.clone()
                            };
                            host_closing = Some((host_site, closing_session));
                            break;
                        }
                        _ => {}
                    }
                }
                drop(connection);
                if let Some(vote) = active_vote.upgrade() {
                    vote.lock().unwrap_or_else(|e| e.into_inner()).take();
                }
                drop(sort_ack);
                if !pending_sorts.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
                    || pending_structure_for_reader.load(Ordering::Acquire)
                    || unconfirmed_styles_for_reader.swap(0, Ordering::AcqRel) > 0
                {
                    resume_state = None;
                }
                connected_flag.store(false, Ordering::SeqCst);
                *writer.lock().unwrap_or_else(|e| e.into_inner()) = None;
                *send_sess.lock().unwrap_or_else(|e| e.into_inner()) = None;
                if let Some((_, guard)) = lock_unpoison(&pending_exit).take() {
                    if denied {
                        guard.mark_rejected();
                    } else {
                        guard.mark_disconnected();
                    }
                }
                {
                    let (lock, cvar) = &*guest_low_prio_for_reader;
                    let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
                    g.0.clear();
                    cvar.notify_all();
                }
                drop(reader);
                drop(write_half);
                drop(snap_builder);
                drop(delta_builder);
                drop(pending_snap_ops);
                drop(snapshot_pal_styles);
                drop(shift_overlay);
                crate::recalc_sched::collect_current_thread_heap();
                if denied {
                    break;
                }
                if let Some((host_site, closing_session)) = host_closing {
                    let _ = evt_tx.send(NetEvent::HostClosing {
                        site: host_site,
                        session: closing_session,
                    });
                    break;
                }
                let hint = if password.is_empty() || got_welcome {
                    "连接中断".to_string()
                } else {
                    "连接中断（当前协作会话设有口令，请确认口令是否正确）".to_string()
                };
                let _ = evt_tx.send(NetEvent::Disconnected(hint));
                if wait_or_stopped(&stop_signal, &alive, Duration::from_secs(backoff)) {
                    break;
                }
                backoff = (backoff * 2).min(10);
            }
        });
    }

    Ok(Net {
        site,
        cmd: cmd_tx,
        host_dispatch: None,
        events: evt_rx,
        frame_tail: Default::default(),
        takeover: Default::default(),
        hosting: false,
        sockets,
        port: first_port,
        addr: display_addr,
        session_id: String::new(),
        started_ms: 0,
        lock_secret: String::new(),
        alive,
        connected: connected_for_net,
        stop_signal,
        listener_closed: None,
        wake_ctx,
        host_baseline: None,
        formula_keys: None,
        host_watermark: None,
        host_snapshot_cache: None,
        host_relay_queue: None,
        host_max_clock: None,
        host_wake_addr: None,
        state: None,
        delta_ops: None,
        host_base_hash: None,
        host_roster: None,
        room_order: None,
        #[cfg(test)]
        after_snapshot: Default::default(),
        #[cfg(test)]
        before_sort_reply: Default::default(),
        #[cfg(test)]
        before_sort_commit: Default::default(),
        #[cfg(test)]
        host_sort_reply_timeout_ms: Arc::new(AtomicU64::new(
            HOST_SORT_REPLY_TIMEOUT.as_millis() as u64,
        )),
        #[cfg(test)]
        host_lease_sweep_ms: Arc::new(AtomicU64::new(5_000)),
        #[cfg(test)]
        host_lease_sweep_epoch: Arc::new(AtomicU64::new(0)),
        host_locks: None,
        host_cursors: None,
        host_styles: None,
        delta_styles: None,
        delta_merges: None,
        host_meta_log: None,
        host_threads: None,
        host_acked_ts: None,
        sheet_names: Default::default(),
        structure_seen: Default::default(),
        shift_seq: AtomicU64::new(0),
        pending_structure,
        #[cfg(test)]
        unconfirmed_styles,
        last_watermark_seq,
        min_saved_watermark,
        acked_op_ts,
        connected_room_id,
        connected_doc_title,
        share_secret,
        structural_ack,
        palette_styles_cap,
        thread_changes_cap,
        cell_shift_cap, room_tx_cap, full_tx_overlay_cap, conditional_paste_cap, table_image_sync_cap, pivot_sync_cap, validation_sync_cap, table_filter_cap, protocol_negotiation, protocol_upgrade_notice, shift_host: None, shift_pending, room_tx_pending, force_full,
        connection_generation,
        handle_id: NEXT_NET_HANDLE_ID.fetch_add(1, Ordering::Relaxed),
        write_deny_count,
        #[cfg(test)]
        block_exit_flush_for_test,
        pending_sorts: pending_for_net,
        local_sort_ranges: Default::default(),
        host_structs: None,
        host_file_path: None,
        conn_nonce: guest_conn_nonce_for_net,
        host_audit_identities: None,
        host_audit_sync: None,
        audit_sync_sender: AuditSyncSender::default(),
        staged_save_cursor: Mutex::new(None),
        peer_update_dl: client_update_dl_for_net,
        update_seed_override: client_seed_override_for_net,
        seeder_queue: client_seeder_for_net,
        cursor_throttle: CursorSendThrottle::default(),
        fast_snapshot_handoff,
        seed_styles,
        evt_tx: evt_tx_clone,
        t0: std::time::Instant::now(),
    })
}

#[cfg(test)]
pub(crate) use tests::{host_for_test, host_with_legacy_peer_for_test};

#[cfg(test)]
mod tests {
    #[test]
    fn preauth_deadline_covers_every_fragment_of_hello() {
        let _env = crate::test_env::TestEnv::new("slow-hello");
        let (mut reader, deadline, writer) = crate::read_deadline::slow_line();
        let mut timed = crate::read_deadline::DeadlineReader::new(&mut reader, deadline);
        let result = super::read_wire_frame(&mut timed, super::MAX_PREAUTH_LINE, false);
        writer.join().unwrap();
        assert!(matches!(result, Err(e) if matches!(e.kind(),
            std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock)));
    }

    use super::*;
    use sheetcore::sync::ValueWire;

    #[test]
    fn plain_palette_corrections_obey_the_encoded_frame_limit() {
        let mut style = sheetcore::style::CellStyle::default();
        style.format = "\"\n".repeat(100);
        let palette = vec![style];
        let items: Vec<_> = (0..12).map(|row| (row, 2, 0)).collect();
        let mut rows = Vec::new();
        let mut frames = 0;
        assert!(send_plain_palette_styles(1, 0, 5, &palette, &items, 2400, |line| {
            assert!(line.len() <= 2400);
            let Msg::StyleOp { site: 1, sheet: 0, ts: 5, items } = serde_json::from_str(&line).unwrap() else {
                panic!("legacy peer must receive ordinary styles");
            };
            for (row, col, style) in items {
                assert_eq!(col, 2);
                assert_eq!(style, palette[0]);
                rows.push(row);
            }
            frames += 1;
            true
        }));
        assert!(frames > 1);
        assert_eq!(rows, (0..12).collect::<Vec<_>>());
    }

    pub(super) fn op(row: u32, n: f64, ts: u64, site: u32) -> Op {
        Op { sheet: 0, row, col: 0, value: ValueWire::Number(n), formula: None, ts, site }
    }

    /// 让系统分配一个空闲端口（本机回环），不再写死 17881/7987 这类固定端口：
    /// 端口被占时旧写法会把「起不来」当「跳过」而记成通过。
    /// 起宿主：测试自己绑 `127.0.0.1:0`（只回环，不对外开端口），端口由系统分配，
    /// 再把已绑定的 listener 交给 host_on——既没有「探测端口→放开→再绑」的 TOCTOU，
    /// 也不会在跑测试的机器上暴露一个对外监听。生产 `host()` 仍绑 `0.0.0.0`。
    pub(crate) fn host_for_test(site: u32, name: &str, doc: &str, password: &str) -> (Net, u16) {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("绑 127.0.0.1:0");
        let port = listener.local_addr().expect("取本地端口").port();
        let net = super::host_on(listener, site, name.into(), doc.into(), password.into())
            .expect("在已绑定 listener 上起宿主");
        (net, port)
    }

    /// 保持旧版成员在线，使主持人按实际协商结果使用兼容的结构操作。
    pub(crate) struct LegacyPeerGuard {
        _peer: thread_compat_tests::LegacyPeer,
    }

    pub(crate) fn host_with_legacy_peer_for_test() -> (Net, LegacyPeerGuard) {
        let (host, port) = host_for_test(1, "Host", "doc", "test-pw");
        let (peer, welcome) = thread_compat_tests::LegacyPeer::handshake(port, 2, "", 0);
        assert_eq!(welcome["t"], "Welcome", "{welcome}");
        assert!(wait_for(&host, 5, |ev| matches!(ev, NetEvent::PeerJoined(2, ..))));
        assert!(!host.supports_peer_eq_meta());
        (host, LegacyPeerGuard { _peer: peer })
    }

    #[test]
    fn live_style_requests_only_split_when_the_wire_limit_requires_it() {
        let style = sheetcore::style::CellStyle::default();
        let items: Vec<_> = (0..700).map(|row| (row, 1, style.clone())).collect();
        let msg = Msg::StyleOp { site: 3, sheet: 0, ts: 0, items };
        let exact = serde_json::to_string(&msg).unwrap().len();
        for (limit, should_split) in [(exact, false), (exact / 3, true)] {
            let mut split = false;
            let mut rows = Vec::new();
            let mut frames = 0;
            assert!(send_room_message(msg.clone(), limit, |line| {
                assert!(line.len() <= limit);
                let Msg::StyleOp { items, .. } = serde_json::from_str(&line).unwrap() else { panic!() };
                rows.extend(items.into_iter().map(|(row, _, _)| row));
                frames += 1;
                true
            }, || split = true));
            assert_eq!((split, frames > 1), (should_split, should_split));
            assert_eq!(rows, (0..700).collect::<Vec<_>>());
        }
    }

    #[test]
    fn peers_receive_large_live_style_edits_in_both_directions() {
        let _env = crate::test_env::TestEnv::new("live-style-room");
        let (host, port) = host_for_test(1, "Owner", "Doc", "pw");
        let guest = join(2, "Peer".into(), "Doc".into(), &format!("127.0.0.1:{port}"), "pw".into()).unwrap();
        assert!(wait_for(&guest, 5, |event| matches!(event, NetEvent::SnapshotDone)));
        let style = sheetcore::style::CellStyle { italic: true, ..Default::default() };
        for (sender, receiver) in [(&host, &guest), (&guest, &host)] {
            let items = (0..700).map(|row| (row, 2, style.clone())).collect();
            sender.broadcast_style(0, items);
            let mut next = 0;
            let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while next < 700 {
                let ev = receiver.events.recv_timeout(end.saturating_duration_since(std::time::Instant::now())).unwrap();
                if let NetEvent::Styles { site, items, snapshot: false } = ev {
                    assert_eq!(site, sender.site);
                    assert_eq!(items.len(), 700, "a normal edit creates one history entry at the receiver");
                    for (sheet, row, col, cell_style) in items {
                        assert_eq!((sheet, row, col, cell_style.italic), (0, next, 2, true));
                        next += 1;
                    }
                }
            }
        }
    }

    #[test]
    fn biff8_room_baseline_and_pending_formulas_pin_the_source_grid() {
        use crate::collab_outbox::{CollabOutbox, OutboxPayload};
        use sheetcore::structural::{Structural, apply_structural_wb};
        use sheetcore::sync::Peer;
        let _env = crate::test_env::TestEnv::new("biff8-room-pinned-formulas");
        let (host, _) = host_for_test(1, "Owner", "Doc", "");
        let mut wb = sheetcore::Workbook::new_blank();
        wb.biff8_source = Some([7; 32]);
        wb.sheets[0].name = "Data".into();
        wb.sheets.push(sheetcore::Sheet::new("Report"));
        let cell = |text: &str| sheetcore::Cell {
            formula: Some(text.into()),
            value: sheetcore::Value::Number(0.0),
        };
        wb.sheets[1].set(0, 0, cell("=ROWS(Data!A1:A65536)"));
        let mut peer = Peer::new(1);
        peer.seed_workbook(&wb);
        let pending = cell("=ROWS(Data!A2:A65536)");
        wb.sheets[1].set(1, 0, pending.clone());
        let mut outbox = CollabOutbox::new();
        outbox.enqueue_cells(3, "room", vec![peer.local_set_shared(1, 1, 0, &pending)]);
        host.seed_snapshot(&peer, &wb, Cursor {
            site: 1, name: "Owner".into(), color: 1, sheet: 0, row: 0, col: 0,
            end_row: None, end_col: None,
        });
        let names = ["Data".to_owned(), "Report".to_owned()];
        let insert = Structural::InsertRows { at: 0, n: 1 };
        host.broadcast_structural(0, &insert).unwrap();
        apply_structural_wb(&mut wb, 0, &insert);
        peer.shift_structural_with_formulas(&names, 0, &insert);
        outbox.shift_structural(3, "room", &names, 0, &insert, true);
        for (r, text) in [(0, "=ROWS(Data!A1:A65536)"), (1, "=ROWS(Data!A3:A65536)")] {
            let snap = latest_cell_op(host.host_baseline.as_ref(), host.state.as_ref().unwrap(), 1, r, 0).unwrap();
            assert_eq!(snap.formula.as_deref(), Some(text));
            assert_eq!(peer.cells.get(&(1, r, 0)).unwrap().formula.as_deref(), Some(text));
            assert_eq!(wb.sheet(1).get(r, 0).unwrap().formula.as_deref(), Some(text));
        }
        let report = outbox.drain_matching(3, "room", None, |payload| {
            let OutboxPayload::Cells(ops) = payload else { panic!("expected cells") };
            assert_eq!(ops[0].formula.as_deref(), Some("=ROWS(Data!A3:A65536)"));
            Ok(())
        });
        assert_eq!(report.dispatched_ops, 1);
    }

    #[test]
    fn rejected_structural_broadcast_preserves_host_coordinates() {
        let _env = crate::test_env::TestEnv::new("structural-broadcast-refused");
        let (host, _) = host_for_test(1, "Owner", "Doc", "");
        let now = host.host_now_ms();
        host.host_locks.as_ref().unwrap().lock().unwrap().request(0, 7, 2, 2, "Peer", now);
        let insert = sheetcore::structural::Structural::InsertRows { at: 4, n: 1 };
        assert!(host.broadcast_structural(0, &insert).unwrap_err().contains("Peer"));
        assert!(host.host_structs.as_ref().unwrap().lock().unwrap().is_empty());
        assert!(host.host_lock_conflict_structural(0, &insert).is_some());
    }

    pub(super) fn wait_for<F: Fn(&NetEvent) -> bool>(net: &Net, secs: u64, f: F) -> bool {
        let deadline = std::time::Instant::now() + Duration::from_secs(secs);
        while std::time::Instant::now() < deadline {
            if let Ok(ev) = net.events.recv_timeout(Duration::from_millis(200)) {
                if f(&ev) {
                    return true;
                }
            }
        }
        false
    }

    #[test]
    fn initialization_precedes_accept_and_live_edits_follow_the_captured_snapshot() {
        let _env = crate::test_env::TestEnv::new("join-during-edits");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let (starting_tx, starting_rx) = channel();
        let (seed_tx, seed_rx) = channel();
        let host_task = std::thread::spawn(move || {
            host_initialized(listener, 1, "Host".into(), "Doc".into(), "pw".into(),
                "session".into(), 1, |host| {
                    starting_tx.send(()).unwrap();
                    seed_rx.recv_timeout(Duration::from_secs(10)).unwrap();
                    host.broadcast_op(op(0, 11.0, 1, 1));
                }).unwrap()
        });
        let timeout = Duration::from_secs(10);
        starting_rx.recv_timeout(timeout).unwrap();
        // The listener is already bound. A TCP client must receive no greeting
        // until the host's initial workbook has been installed.
        let probe = TcpStream::connect(&addr).unwrap();
        probe.set_read_timeout(Some(Duration::from_millis(125))).unwrap();
        assert!(matches!(probe.peek(&mut [0; 1]).unwrap_err().kind(),
            std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock));
        drop(probe);
        let editor = join(2, "Editor".into(), "Doc".into(), &addr, "pw".into()).unwrap();
        seed_tx.send(()).unwrap();
        let host = host_task.join().unwrap();
        assert!(wait_for(&editor, 5, |e| matches!(e, NetEvent::Ops(ops) if ops.iter().any(|o| o.value == ValueWire::Number(11.0)))));
        let (captured_tx, captured_rx) = channel();
        let (release_tx, release_rx) = channel();
        *host.after_snapshot.lock().unwrap() = Some(Box::new(move || {
            captured_tx.send(()).unwrap();
            release_rx.recv_timeout(timeout).unwrap();
        }));
        let viewer = join(3, "Viewer".into(), "Doc".into(), &addr, "pw".into()).unwrap();
        captured_rx.recv_timeout(timeout).unwrap();
        host.broadcast_structural(0, &sheetcore::structural::Structural::InsertRows { at: 0, n: 1 }).unwrap();
        editor.broadcast_op(op(0, 22.0, 4, 2));
        assert!(wait_for(&host, 5, |e| matches!(e, NetEvent::Ops(ops) if ops.iter().any(|o| o.value == ValueWire::Number(22.0)))));
        host.broadcast_op(op(1, 33.0, 6, 1));
        release_tx.send(()).unwrap();
        let mut sequence = Vec::new();
        let until = std::time::Instant::now() + timeout;
        while !sequence.contains(&33) {
            match viewer.events.recv_timeout(until.saturating_duration_since(std::time::Instant::now())).unwrap() {
                NetEvent::Ops(ops) => {
                    for op in ops {
                        if let ValueWire::Number(n) = op.value { sequence.push(n as u32); }
                    }
                }
                NetEvent::SnapshotDone => sequence.push(1),
                NetEvent::Structural { .. } => sequence.push(2),
                _ => {}
            }
        }
        assert_eq!(sequence, [11, 1, 2, 22, 33]);
    }

    #[test]
    fn joining_receives_every_baseline_style_in_multiple_frames() {
        let _env = crate::test_env::TestEnv::new("join-styled-sheet");
        let (host, port) = host_for_test(1, "Host", "Styles", "style-room");
        let mut wb = sheetcore::Workbook::new_blank();
        let style = sheetcore::style::CellStyle { bold: true, ..Default::default() };
        let id = wb.styles.intern(style.clone());
        for row in 0..2501 { wb.sheet_mut(0).set_style(row, 0, id); }
        host.seed_snapshot(&sheetcore::sync::Peer::new(1), &wb, Cursor {
            sheet: 0, row: 0, col: 0, site: 1, name: "Host".into(), color: 1, end_row: None, end_col: None,
        });
        let client = join(2, "Guest".into(), "Styles".into(), &format!("127.0.0.1:{port}"),
                          "style-room".into()).unwrap();
        let mut rows = std::collections::HashSet::new();
        let mut batches = 0;
        let until = std::time::Instant::now() + Duration::from_secs(15);
        loop {
            let ev = client.events.recv_timeout(until.saturating_duration_since(std::time::Instant::now())).unwrap();
            match ev {
                NetEvent::Styles { snapshot: true, items, .. } => {
                    batches += 1;
                    for (sheet, row, col, received) in items {
                        assert_eq!((sheet, col, &received), (0, 0, &style));
                        assert!(row < 2501 && rows.insert(row));
                    }
                }
                NetEvent::SnapshotDone => break,
                _ => {}
            }
        }
        assert!(batches > 1);
        assert_eq!(rows.len(), 2501);
    }

    #[test]
    fn host_and_client_exchange_ops() {
        let (host_net, port) = host_for_test(1, "A", "doc", "test-room");
        host_net.broadcast_op(op(0, 1.0, 1, 1));

        let client = join(
            2,
            "B".into(),
            "doc".into(),
            &format!("127.0.0.1:{port}"),
            "test-room".into(),
        )
        .expect("join");
        assert!(
            wait_for(&client, 3, |e| matches!(e, NetEvent::Ops(v) if v.iter().any(|o| o.value == ValueWire::Number(1.0)))),
            "客户端没收到快照"
        );
        client.broadcast_op(op(1, 42.0, 2, 2));
        assert!(
            wait_for(&host_net, 3, |e| matches!(e, NetEvent::Ops(v) if v.iter().any(|o| o.value == ValueWire::Number(42.0)))),
            "宿主没收到操作"
        );
    }

    #[test]
    fn rename_is_relayed_to_host_and_other_clients() {
        let (host_net, port) = host_for_test(1, "A", "doc", "test-room");
        let addr = format!("127.0.0.1:{port}");
        let c1 = join(2, "B".into(), "doc".into(), &addr, "test-room".into()).expect("join c1");
        assert!(wait_for(&c1, 3, |e| matches!(e, NetEvent::Welcome { .. })));
        let c2 = join(3, "C".into(), "doc".into(), &addr, "test-room".into()).expect("join c2");
        assert!(wait_for(&c2, 3, |e| matches!(e, NetEvent::Welcome { .. })));
        // 等宿主处理完 c2 的 Hello，避免它在收到 Rename 前还没登记 3。
        std::thread::sleep(Duration::from_millis(150));
        c1.rename("B-改名");
        assert!(
            wait_for(&host_net, 3, |e| matches!(
                e,
                NetEvent::PeerRenamed(2, n) if n == "B-改名"
            )),
            "宿主没收到改名"
        );
        assert!(
            wait_for(&c2, 3, |e| matches!(
                e,
                NetEvent::PeerRenamed(2, n) if n == "B-改名"
            )),
            "其他客户端没收到转发"
        );
    }

    #[test]
    fn wrong_password_is_denied() {
        let (_host, port) = host_for_test(1, "A", "doc", "secret");
        let client = join(
            2,
            "B".into(),
            "doc".into(),
            &format!("127.0.0.1:{port}"),
            "wrong".into(),
        )
        .expect("join");
        assert!(
            wait_for(&client, 3, |e| matches!(e, NetEvent::Denied(_))),
            "错误口令应被拒绝"
        );
    }

    #[test]
    fn right_password_connects() {
        let (_host, port) = host_for_test(1, "A", "doc", "secret");
        let client = join(
            2,
            "B".into(),
            "doc".into(),
            &format!("127.0.0.1:{port}"),
            "secret".into(),
        )
        .expect("join");
        assert!(
            wait_for(&client, 3, |e| matches!(e, NetEvent::Connected)),
            "正确口令应连上"
        );
    }

    #[test]
    fn discovery_requires_the_same_workbook_and_zero_password_auto_mode_connects() {
        let (_auto_host, auto_port) = host_for_test(1, "A", "book", "");
        let auto_client = join_discovered(
            2,
            "B".into(),
            "book".into(),
            &format!("127.0.0.1:{auto_port}"),
            "".into(),
        )
        .unwrap();
        assert!(wait_for(&auto_client, 3, |e| matches!(e, NetEvent::Connected)));

        let (_host, port) = host_for_test(1, "A", "current", "");
        let client = join_discovered(
            2,
            "B".into(),
            "previous".into(),
            &format!("127.0.0.1:{port}"),
            "".into(),
        )
        .unwrap();
        assert!(wait_for(&client, 3, |e| matches!(e, NetEvent::Denied(_))));
    }

    #[test]
    fn protecting_a_shared_workbook_closes_authenticated_connections() {
        let _env = crate::test_env::TestEnv::new("protect-open-room");
        let mut app = crate::SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        let (host, port) = host_for_test(1, "A", "book", "test-room");
        let client = join(2, "B".into(), "book".into(), &format!("127.0.0.1:{port}"),
            "test-room".into()).unwrap();
        assert!(wait_for(&client, 3, |e| matches!(e, NetEvent::Connected)));
        app.net = Some(host);
        app.doc.collab.auto_share = true;
        app.set_workbook_open_password("book-password".into());
        assert!(app.net.is_none() && !app.doc.collab.auto_share && app.protected_workbook());
        assert!(wait_for(&client, 3, |e| matches!(e, NetEvent::HostClosing { .. } | NetEvent::Disconnected(_))));
    }
}

#[cfg(test)]
mod presence_tests {
    use super::*;
    use super::tests::host_for_test;

    /// 新加入的人必须能在 Welcome 里看到宿主（以前宿主不登记自己，
    /// 刚加入的人只看到自己一个人 = 用户说的「显示不出另一台在线」）。
    #[test]
    fn welcome_lists_the_host_as_a_peer() {
        let (host_net, port) = host_for_test(11, "宿主", "doc", "test-room");
        std::thread::sleep(Duration::from_millis(300));
        let client = join(
            22,
            "同事".into(),
            "doc".into(),
            &format!("127.0.0.1:{port}"),
            "test-room".into(),
        )
        .expect("应能连上宿主");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut got: Option<Vec<(u32, String, u8)>> = None;
        while std::time::Instant::now() < deadline {
            match client.events.recv_timeout(Duration::from_millis(200)) {
                Ok(NetEvent::Welcome { peers, .. }) => {
                    got = Some(peers);
                    break;
                }
                Ok(_) => {}
                Err(_) => {}
            }
        }
        let peers = got.expect("5 秒内应收到 Welcome");
        assert!(
            peers.iter().any(|(s, _, _)| *s == 11),
            "Welcome 里必须包含宿主站点 11，实际 {peers:?}"
        );
        drop(client);
        drop(host_net);
    }

    #[test]
    fn late_joiner_immediately_receives_active_locks_and_cursors() {
        let (host_net, port) = host_for_test(11, "王芳@财务部", "budget.xlsx", "test-room");
        host_net.broadcast_cursor(Cursor {
            site: 11,
            name: "王芳@财务部".into(),
            sheet: 0,
            row: 6,
            col: 3,
            color: 4,
            end_row: None,
            end_col: None,
        });
        host_net.request_lock(0, 6, 3, "王芳@财务部");
        std::thread::sleep(Duration::from_millis(120));

        let client = join(
            22,
            "张明@审计组".into(),
            "budget.xlsx".into(),
            &format!("127.0.0.1:{port}"),
            "test-room".into(),
        )
        .expect("后加入成员应能连上宿主");

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut got_lock = false;
        let mut got_cursor = false;
        while std::time::Instant::now() < deadline && (!got_lock || !got_cursor) {
            if let Ok(ev) = client.events.recv_timeout(Duration::from_millis(200)) {
                match ev {
                    NetEvent::LockOk {
                        site: 11,
                        name,
                        sheet: 0,
                        row: 6,
                        col: 3,
                    } if name == "王芳@财务部" => {
                        got_lock = true;
                    }
                    NetEvent::Cursor(c)
                        if c.site == 11
                            && c.name == "王芳@财务部"
                            && c.sheet == 0
                            && c.row == 6
                            && c.col == 3 =>
                    {
                        got_cursor = true;
                    }
                    _ => {}
                }
            }
        }
        assert!(got_lock, "后加入成员必须立即收到既有单元格锁 LockOk");
        assert!(got_cursor, "后加入成员必须立即收到既有同事光标 Cursor");
        drop(client);
        drop(host_net);
    }
}

#[cfg(test)]
mod integrity_tests {
    use super::*;
    use super::tests::host_for_test;
    use sheetcore::structural::Structural;
    use sheetcore::style::CellStyle;
    use sheetcore::sync::ValueWire;

    fn wait_event<F: Fn(&NetEvent) -> bool>(net: &Net, ms: u64, pred: F) -> Option<NetEvent> {
        let deadline = std::time::Instant::now() + Duration::from_millis(ms);
        while std::time::Instant::now() < deadline {
            if let Ok(ev) = net.events.recv_timeout(Duration::from_millis(50)) {
                if pred(&ev) {
                    return Some(ev);
                }
            }
        }
        None
    }

    /// 打开一条已认证的原始加密客户端连接，用来在协议层直接注入伪造 site/name 的报文。
    fn raw_authenticated_client(
        port: u16,
        site: u32,
        name: &str,
        password: &str,
        auth: &str,
    ) -> (TcpStream, BufReader<TcpStream>, sheetcore::wire::Session) {
        let stream = TcpStream::connect(("127.0.0.1", port)).expect("connect raw client");
        stream
            .set_read_timeout(Some(Duration::from_millis(800)))
            .unwrap();
        let write_half = stream.try_clone().unwrap();
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let Msg::ChallengeSalt { nonce, salt, room_salt, .. } = serde_json::from_str::<Msg>(line.trim()).unwrap()
        else {
            panic!("expected ChallengeSalt, got {line}");
        };
        let raw_salt = sheetcore::wire::b64_decode(&salt).unwrap();
        let room_raw = sheetcore::wire::b64_decode(&room_salt).unwrap();
        let room = sheetcore::wire::RoomKey::derive(password, &room_raw);
        let mut sess = sheetcore::wire::Session::client_side(&room, &raw_salt);
        let hello = Msg::Hello {
            site,
            name: name.into(),
            doc: "doc".into(),
            proof: room.proof(nonce),
            auth: auth.into(),
            protocol_gen: sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
            min_protocol_gen: sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
            base_hash: String::new(),
            cell_shifts: true,
            room_tx: false,
            full_tx_overlay: false,
            conditional_paste: false,
            reorder_tx: true,
            table_image_sync: false,
            sort_permutation: false,
            palette_styles: false,
            resume_room: String::new(),
            resume_watermark: 0,
            resume_struct_rev: 0,
            binary_v3: false,
            compact_v3: false,
            overlay_unicode_labels: false,
            pivot_sync: false,
            validation_sync: false,
            table_filter_sync: false,
        };
        let mut w = write_half;
        let frame = sess.seal(&serde_json::to_string(&hello).unwrap());
        write_line(&mut w, &frame).unwrap();
        (w, reader, sess)
    }

    #[test]
    fn duplicate_or_impersonated_site_is_denied_and_duplicate_names_are_disambiguated() {
        let (host, port) = host_for_test(11, "王芳", "doc", "room-pw");
        let addr = format!("127.0.0.1:{port}");

        // 1. 冒用宿主站点号 11 入房必须被拒绝
        let spoof_host = join(11, "李四".into(), "doc".into(), &addr, "room-pw".into()).unwrap();
        assert!(
            wait_event(&spoof_host, 3000, |e| matches!(e, NetEvent::Denied(_))).is_some(),
            "冒用宿主 site=11 必须被拒绝"
        );

        // 2. 合法成员 site=22 使用与宿主相同的显示名「王芳」入房：允许加入但自动消歧为「王芳#22」
        let c1 = join(22, "王芳".into(), "doc".into(), &addr, "room-pw".into()).unwrap();
        assert!(
            wait_event(&host, 3000, |e| matches!(e, NetEvent::PeerJoined(22, n, _) if n == "王芳#22")).is_some(),
            "同名入房成员必须被宿主消歧为 王芳#22"
        );
        assert!(
            wait_event(&c1, 3000, |e| matches!(e, NetEvent::PeerRenamed(22, n) if n == "王芳#22")).is_some(),
            "同名客户端自身也必须收到消歧后的正式名称"
        );

        // 3. 在线期间第三人冒用已在线的 site=22 入房：必须被拒绝且不得踢掉真 site=22
        let spoof_active = join(22, "赵六".into(), "doc".into(), &addr, "room-pw".into()).unwrap();
        assert!(
            wait_event(&spoof_active, 3000, |e| matches!(e, NetEvent::Denied(_))).is_some(),
            "撞用在线成员 site=22 必须被拒绝"
        );

        // 4. c1 试图通过 Rename 改名为「王芳」冒充宿主：仍会被宿主强制消歧为「王芳#22」
        c1.rename("王芳");
        assert!(
            wait_event(&host, 3000, |e| matches!(e, NetEvent::PeerRenamed(22, n) if n == "王芳#22")).is_some(),
            "Rename 撞名宿主也必须被消歧"
        );

        // 5. c1 退出后，另一个新客户端试图复用历史 site=22（不同 auth 令牌）必须被拒绝
        drop(c1);
        let _ = wait_event(&host, 3000, |e| matches!(e, NetEvent::PeerLeft(22)));
        let reuse_historical =
            join(22, "后来者".into(), "doc".into(), &addr, "room-pw".into()).unwrap();
        assert!(
            wait_event(&reuse_historical, 3000, |e| matches!(e, NetEvent::Denied(_))).is_some(),
            "不同客户端实例复用历史成员 site=22 必须被拒绝"
        );
    }

    #[test]
    fn admitted_member_cannot_spoof_other_site_or_release_others_locks_and_writes_keep_sender_site() {
        let (host, port) = host_for_test(1, "宿主", "doc", "room-pw");
        let addr = format!("127.0.0.1:{port}");

        let victim = join(2, "甲".into(), "doc".into(), &addr, "room-pw".into()).unwrap();
        assert!(wait_event(&victim, 3000, |e| matches!(e, NetEvent::Welcome { .. })).is_some());
        victim.request_lock(0, 3, 2, "甲");
        assert!(
            wait_event(&host, 3000, |e| matches!(e, NetEvent::LockOk { site: 2, row: 3, col: 2, .. })).is_some()
        );

        // 已获准入房成员 site=3 通过原始加密通道发送伪造 site=2 / site=1 的各类控制与写入消息
        let (mut w, mut reader, mut sess) =
            raw_authenticated_client(port, 3, "乙", "room-pw", "raw-auth-3");
        for _ in 0..3 {
            let mut buf = String::new();
            let _ = reader.read_line(&mut buf);
        }
        assert!(wait_event(&host, 3000, |e| matches!(e, NetEvent::PeerJoined(3, _, _))).is_some());

        let forged_frames = [
            Msg::LockRelease { site: 2, sheet: 0, row: 3, col: 2 },
            Msg::Op(Op {
                sheet: 0,
                row: 0,
                col: 0,
                value: ValueWire::Number(999.0),
                formula: None,
                ts: 50,
                site: 1,
            }),
            Msg::Rename { site: 2, name: "被篡改".into() },
            Msg::StyleOp { site: 2, sheet: 0, ts: 1, items: vec![(0, 0, CellStyle::default())] },
            Msg::MergeOp { site: 2, sheet: 0, ts: 1, r1: 0, c1: 0, r2: 1, c2: 1, on: true },
            Msg::Structural { site: 2, sheet: 0, op: Structural::InsertRows { at: 10, n: 1 } },
            Msg::Bye { site: 2 },
        ];
        for msg in forged_frames {
            let sealed = sess.seal(&serde_json::to_string(&msg).unwrap());
            write_line(&mut w, &sealed).unwrap();
        }

        // 再发一条真实署名为 site=3 的合并与结构改动（at=10 不触碰甲在 row=3 的锁），验证署名完整保留为 3
        let valid_merge = Msg::MergeOp {
            site: 3,
            sheet: 0,
            ts: 2,
            r1: 8,
            c1: 0,
            r2: 8,
            c2: 1,
            on: true,
        };
        write_line(&mut w, &sess.seal(&serde_json::to_string(&valid_merge).unwrap())).unwrap();
        let valid_struct = Msg::Structural {
            site: 3,
            sheet: 0,
            op: Structural::InsertRows { at: 10, n: 1 },
        };
        write_line(&mut w, &sess.seal(&serde_json::to_string(&valid_struct).unwrap())).unwrap();

        let mut saw_merge_3 = false;
        let mut saw_struct_3 = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline && (!saw_merge_3 || !saw_struct_3) {
            if let Ok(ev) = host.events.recv_timeout(Duration::from_millis(100)) {
                match ev {
                    NetEvent::LockRelease { site: 2, row: 3, col: 2, .. } => {
                        panic!("伪造的跨站点 LockRelease 不得释放甲持有的锁");
                    }
                    NetEvent::Ops(ops) if ops.iter().any(|o| o.value == ValueWire::Number(999.0)) => {
                        panic!("伪造 site=1 的 Op 不得被宿主接受");
                    }
                    NetEvent::PeerRenamed(2, _) => {
                        panic!("伪造 site=2 的 Rename 不得生效");
                    }
                    NetEvent::Merge { site, rect: (8, 0, 8, 1), on: true, .. } => {
                        assert_eq!(site, 3, "Merge 事件必须保留真实发起者 site=3");
                        saw_merge_3 = true;
                    }
                    NetEvent::Structural { site, op: Structural::InsertRows { at: 10, n: 1 }, .. } => {
                        assert_eq!(site, 3, "Structural 事件必须保留真实发起者 site=3");
                        saw_struct_3 = true;
                    }
                    _ => {}
                }
            }
        }
        assert!(saw_merge_3 && saw_struct_3, "合法署名的 Merge/Structural 应正常送达");
    }

    #[test]
    fn unauthenticated_oversized_line_is_cut_off_without_buffering_it() {
        let (host, port) = host_for_test(1, "宿主", "doc", "room-pw");
        let mut s = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut reader = BufReader::new(s.try_clone().unwrap());
        let mut challenge = String::new();
        reader.read_line(&mut challenge).unwrap();
        assert!(challenge.contains("ChallengeSalt"));
        // 不带换行地灌入远超认证前上限的数据：宿主必须断开，而不是一直攒内存等换行
        let chunk = vec![b'A'; 16 * 1024];
        let mut cut_off = false;
        for _ in 0..64 {
            if s.write_all(&chunk).is_err() {
                cut_off = true;
                break;
            }
        }
        if !cut_off {
            // 对端关闭后读到 EOF 或连接被重置；若宿主还在傻等换行，这里会读超时
            let mut rest = Vec::new();
            cut_off = match std::io::Read::read_to_end(&mut reader, &mut rest) {
                Ok(_) => true,
                Err(e) => !matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut),
            };
        }
        assert!(cut_off, "超长的未认证报文必须让宿主断开连接");
        // 宿主本身仍然正常：合法成员照样能进
        let ok = join(2, "甲".into(), "doc".into(), &format!("127.0.0.1:{port}"), "room-pw".into()).unwrap();
        assert!(wait_event(&ok, 5000, |e| matches!(e, NetEvent::Welcome { .. })).is_some());
        drop(host);
    }

    #[test]
    fn authenticated_member_cannot_push_out_of_range_coordinates_or_clock() {
        let (host, port) = host_for_test(1, "宿主", "doc", "room-pw");
        let (mut w, mut reader, mut sess) =
            raw_authenticated_client(port, 3, "乙", "room-pw", "raw-auth-oob");
        for _ in 0..3 {
            let mut buf = String::new();
            let _ = reader.read_line(&mut buf);
        }
        assert!(wait_event(&host, 3000, |e| matches!(e, NetEvent::PeerJoined(3, _, _))).is_some());

        let op = |row: u32, col: u32, ts: u64, v: f64| {
            Msg::Op(Op { sheet: 0, row, col, value: ValueWire::Number(v), formula: None, ts, site: 3 })
        };
        let hostile = [
            op(0, 4_000_000_000, 5, 1.0),
            op(2_000_000, 0, 5, 2.0),
            op(0, 0, u64::MAX, 3.0),
            Msg::Structural { site: 3, sheet: 0, op: Structural::InsertRows { at: 5, n: u32::MAX } },
            Msg::MergeOp { site: 3, sheet: 0, ts: 1, r1: 0, c1: 0, r2: 0, c2: 99_999, on: true },
            Msg::StyleOp { site: 3, sheet: 0, ts: 1, items: vec![(0, 70_000, CellStyle::default())] },
        ];
        for msg in hostile {
            write_line(&mut w, &sess.seal(&serde_json::to_string(&msg).unwrap())).unwrap();
        }
        // 最后一条合法编辑：它能到达，说明前面越界的报文只是被丢弃，连接仍然有效
        write_line(&mut w, &sess.seal(&serde_json::to_string(&op(1, 1, 6, 42.0)).unwrap())).unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let mut saw_valid = false;
        while std::time::Instant::now() < deadline && !saw_valid {
            if let Ok(ev) = host.events.recv_timeout(Duration::from_millis(100)) {
                match ev {
                    NetEvent::Ops(ops) => {
                        for o in &ops {
                            assert!(o.is_valid(), "越界操作不得进入宿主：{o:?}");
                            if o.value == ValueWire::Number(42.0) {
                                saw_valid = true;
                            }
                        }
                    }
                    NetEvent::Structural { .. } => panic!("溢出的结构改动不得被接受"),
                    NetEvent::Merge { .. } => panic!("越界合并不得被接受"),
                    NetEvent::Styles { .. } | NetEvent::StylePalette { .. } => {
                        panic!("越界样式不得被接受")
                    }
                    _ => {}
                }
            }
        }
        assert!(saw_valid, "越界报文之后的合法编辑应正常送达");
    }

    #[test]
    fn hundred_thousand_numeric_edits_keep_order_across_frame_boundaries() {
        let count = 100_000;
        let ops: Vec<_> = (0..count).map(|row| Op {
            sheet: 0, row, col: 0, value: ValueWire::Number(row as f64),
            formula: None, ts: u64::from(row) + 1, site: 2,
        }).collect();
        let mut next = 0;
        let mut frames = 0;
        cell_frames(ops, true, true, |line| {
            let Msg::Ops { ops } = serde_json::from_str(&line).unwrap() else { panic!("expected batch") };
            assert!(ops.len() <= sheetcore::sync::LIVE_OP_BATCH);
            for op in ops {
                assert_eq!(op.row, next);
                next += 1;
            }
            frames += 1;
        });
        assert_eq!(next, count);
        assert_eq!(frames, (count as usize).div_ceil(sheetcore::sync::LIVE_OP_BATCH));
    }

    use super::tests::{op,wait_for};

    #[test]
    fn guest_sheet_tab_delete_is_denied_before_relay_or_metadata_mutation() {
        use sheetcore::sync::{SheetMetaKind, SheetTabSync};
        let _env = crate::test_env::TestEnv::new("guest_tab_guard");
        let (host, port) = host_for_test(1, "Host", "doc", "pw");
        let addr = format!("127.0.0.1:{port}");
        let guest = join(2, "Guest".into(), "doc".into(), &addr, "pw".into()).unwrap();
        let observer = join(3, "Observer".into(), "doc".into(), &addr, "pw".into()).unwrap();
        for client in [&guest, &observer] {
            assert!(wait_for(client, 5, |e| matches!(e, NetEvent::SnapshotDone)));
        }
        assert!(host.broadcast_sheet_meta(1, SheetMetaKind::Note {
            row: 2, col: 3, author: "Host".into(), text: Some("keep".into()),
        }));
        let before = host.current_watermark_cursor();
        let kind = SheetMetaKind::SheetTab(SheetTabSync::Delete { index: 0 });
        assert!(!guest.broadcast_sheet_meta(0, kind.clone()));
        // Bypass the sender's UI/API guard and exercise the authenticated receive path.
        guest.cmd.send(Cmd::BroadcastMsg(Msg::SheetMetaOp { site: 2, sheet: 0, ts: 0, kind })).unwrap();
        assert!(wait_for(&guest, 5, |e| matches!(e, NetEvent::Denied(reason) if reason.contains("工作表标签"))));
        assert_eq!(guest.write_deny_count(), 1);
        for client in [&host, &observer] {
            assert!(wait_for(client, 5, |e| {
                assert!(!matches!(e, NetEvent::SheetMeta { kind: SheetMetaKind::SheetTab(_), .. }));
                matches!(e, NetEvent::PeerLeft(2))
            }));
        }
        assert_eq!(host.current_watermark_cursor(), before);
        assert_eq!(lock_unpoison(host.host_meta_log.as_ref().unwrap()).len(), 1);
        assert!(lock_unpoison(host.host_threads.as_ref().unwrap()).contains_key(&(1, 2, 3)));
    }

    #[test]
    fn guest_clock_jump_is_denied_before_ack_commit_and_snapshot() {
        use sheetcore::sync::{MAX_LOGICAL_TS, SortPermutation};
        let _env = crate::test_env::TestEnv::new("guest_clock_guard");
        let (host, port) = host_for_test(1, "Host", "doc", "pw");
        let addr = format!("127.0.0.1:{port}");
        let before = host.current_watermark_cursor();
        for (site, msg) in [
            (2, Msg::Op(op(0, 1., MAX_LOGICAL_TS, 2))),
            (3, Msg::Ops { ops: vec![op(1, 2., 2, 3), op(2, 3., 1 << 40, 3)] }),
            (4, Msg::SortPermutation(SortPermutation {
                structural_revision: 0, sheet: 0, name: "Sheet1".into(), region: (0, 0, 1, 0),
                horizontal: false, order: vec![1, 0], first_ts: MAX_LOGICAL_TS - 1, site: 4, digest: [0; 32],
            })),
        ] {
            let guest = join(site, "Guest".into(), "doc".into(), &addr, "pw".into()).unwrap();
            assert!(wait_for(&guest, 5, |e| matches!(e, NetEvent::SnapshotDone)));
            guest.cmd.send(Cmd::BroadcastMsg(msg)).unwrap();
            assert!(wait_for(&guest, 5, |e| matches!(e, NetEvent::Denied(reason) if reason.contains("时间戳"))));
            assert_eq!(host.current_watermark_cursor(), before);
            assert_eq!(host.host_max_clock.as_ref().unwrap().load(Ordering::Acquire), 1);
            assert!(!lock_unpoison(host.host_acked_ts.as_ref().unwrap()).contains_key(&site));
            assert_eq!(lock_unpoison(host.state.as_ref().unwrap()).len(), 0);
        }
        let healthy = join(5, "Healthy".into(), "doc".into(), &addr, "pw".into()).unwrap();
        assert!(wait_for(&healthy, 5, |e| matches!(e, NetEvent::Welcome { clock: 1, .. })));
        assert!(wait_for(&healthy, 5, |e| matches!(e, NetEvent::SnapshotDone)));
        healthy.broadcast_op(op(3, 42., 2, 5));
        assert!(wait_for(&host, 5, |e| match e {
            NetEvent::Ops(ops) => { assert_eq!(ops.as_slice(), [op(3, 42., 2, 5)]); true }
            NetEvent::Sorted(_) => panic!("rejected sort entered host state"),
            _ => false,
        }));
    }

    #[test]
    fn guest_insert_seeds_late_join_with_local_and_cross_sheet_formula_references() {
        let _env = crate::test_env::TestEnv::new("structural_formula_snapshot");
        let (host,port) = host_for_test(1,"H","doc","pw");
        let mut book = sheetcore::Workbook::new_blank();
        book.sheets[0].name = "Sales".into();
        book.sheets.push(sheetcore::Sheet::new("Report"));
        let mut peer = sheetcore::sync::Peer::new(1);
        for (s,r,c,formula,value) in [(0,0,0,None,3.),(0,0,1,Some("=A1*2"),6.),
                                       (1,0,0,Some("=Sales!B1+A2"),6.)] {
            let cell = sheetcore::Cell { value:sheetcore::Value::Number(value),formula:formula.map(Into::into) };
            peer.seed_cell(s,r,c,&cell);
            book.sheets[s].set(r,c,cell);
        }
        host.seed_snapshot(&peer,&book,Cursor { site:1,name:"H".into(),color:1,sheet:0,row:0,col:0,end_row:None,end_col:None });
        let addr = format!("127.0.0.1:{port}");
        let guest = join(2,"G".into(),"doc".into(),&addr,"pw".into()).unwrap();
        assert!(wait_event(&guest,3000,|e| matches!(e,NetEvent::SnapshotDone)).is_some());
        guest.broadcast_structural(0,&Structural::InsertRows {at:0,n:1}).unwrap();
        assert!(wait_event(&guest,3000,|e| matches!(e,NetEvent::Structural {site:2,..})).is_some());
        let late = join(3,"L".into(),"doc".into(),&addr,"pw".into()).unwrap();
        let mut cells = HashMap::new();
        loop {
            match late.events.recv_timeout(Duration::from_secs(5)).unwrap() {
                NetEvent::Ops(ops) => for op in ops { cells.insert((op.sheet,op.row,op.col),op); },
                NetEvent::SnapshotDone => break,
                _ => {}
            }
        }
        assert_eq!(cells[&(0,1,1)].formula.as_deref(),Some("=A2*2"));
        assert_eq!(cells[&(1,0,0)].formula.as_deref(),Some("=Sales!B2+A2"));
        assert_eq!(cells[&(0,1,0)].value,ValueWire::Number(3.));
    }

    #[test]
    fn structural_broadcast_rejects_invalid_coordinates_before_setting_pending() {
        let _env = crate::test_env::TestEnv::new("bounded_structure_request");
        let (host,port) = host_for_test(1,"H","doc","pw");
        let guest = join(2,"G".into(),"doc".into(),&format!("127.0.0.1:{port}"),"pw".into()).unwrap();
        assert!(wait_event(&guest,3000,|e| matches!(e,NetEvent::SnapshotDone)).is_some());
        for peer in [&host,&guest] {
            for (sheet,op) in [(0, Structural::InsertCols { at:0,n:0 }),
                (0,Structural::DeleteRows { at:sheetcore::sync::MAX_ROWS,n:1 }),
                (sheetcore::sync::MAX_SHEET_INDEX,Structural::InsertRows { at:0,n:1 })] {
                assert!(peer.broadcast_structural(sheet,&op).is_err());
                assert!(!peer.pending_structure());
                assert_eq!(peer.structure_seen(),0);
            }
        }
        guest.broadcast_structural(0,&Structural::InsertRows { at:5,n:1 }).unwrap();
        assert!(wait_event(&host,3000,|e| matches!(e,NetEvent::Structural { .. })).is_some());
        // Network state is committed, but the host UI still has the previous coordinates.
        assert!(host.broadcast_structural(0,&Structural::DeleteRows { at:5,n:1 }).is_err());
        assert!(host.broadcast_structural(1,&Structural::InsertCols { at:0,n:1 }).is_ok());
        assert_eq!(host.structure_seen(),0);
        assert!(host.broadcast_structural(0,&Structural::DeleteRows { at:5,n:1 }).is_err());
        host.note_structure(1);
        assert_eq!(host.structure_seen(),2);
        assert!(host.broadcast_structural(0,&Structural::DeleteRows { at:5,n:1 }).is_ok());
    }

    #[test]
    fn a_cell_edit_can_commit_while_a_sort_is_being_prepared() {
        let _env = crate::test_env::TestEnv::new("sort_prepare_without_room_lock");
        let (host, port) = host_for_test(1,"H","doc","sort");
        let addr = format!("127.0.0.1:{port}");
        let writer = join(2,"W".into(),"doc".into(),&addr,"sort".into()).unwrap();
        let editor = join(3,"E".into(),"doc".into(),&addr,"sort".into()).unwrap();
        for peer in [&writer,&editor] {
            assert!(wait_event(peer,5000,|e| matches!(e,NetEvent::SnapshotDone)).is_some());
        }
        let make = |row,n,ts,site| Op { sheet:0,row,col:0,value:ValueWire::Number(n),formula:None,ts,site };
        host.broadcast_ops(vec![make(0,2.,1,1),make(1,1.,1,1)]);
        let (parked,entered) = channel();
        let (release,go) = channel();
        *host.before_sort_commit.lock().unwrap() = Some(Box::new(move || {
            parked.send(()).unwrap();
            go.recv_timeout(Duration::from_secs(6)).unwrap();
        }));
        let sort = sheetcore::sync::SortPermutation { structural_revision:0,sheet:0,name:"Sheet1".into(),
            region:(0,0,1,0),horizontal:false,order:vec![1,0],first_ts:2,site:2,digest:[0;32] };
        writer.broadcast_sort(SortBatch::new(sort,vec![Arc::new(make(0,1.,2,2)),Arc::new(make(1,2.,3,2))],vec![]));
        entered.recv_timeout(Duration::from_secs(5)).unwrap();
        editor.broadcast_op(make(0,88.,10,3));
        assert!(wait_event(&host,3000,|e| matches!(e,NetEvent::Ops(ops) if ops.iter().any(|o| o.ts==10))).is_some());
        release.send(()).unwrap();
        assert!(wait_event(&host,5000,|e| matches!(e,NetEvent::Sorted(_))).is_some());
        let state = host.state.as_ref().unwrap().lock().unwrap();
        assert_eq!(state.get(&(0,0,0)).unwrap().value,ValueWire::Number(88.));
        assert_eq!(state.get(&(0,1,0)).unwrap().value,ValueWire::Number(2.));
    }

    #[test]
    fn a_modal_ui_missing_its_vote_deadline_can_never_apply_the_fallback_twice() {
        let connection = Arc::new(());
        for answer_before_deadline in [true,false] {
            let (tx,rx) = channel();
            let vote = SortVote { sender:Arc::new(Mutex::new(Some(tx))),connection:Arc::downgrade(&connection) };
            if answer_before_deadline { vote.send(true).unwrap(); }
            assert_eq!(SortVote::wait(rx,Arc::downgrade(&vote.sender),Duration::ZERO),answer_before_deadline);
            assert!(vote.send(true).is_err());
        }
    }

    #[test]
    fn waiting_for_guest_ui_does_not_block_replies_to_its_own_sort() {
        let _env = crate::test_env::TestEnv::new("sort_bidirectional_progress");
        let (host,port) = host_for_test(1,"H","doc","sort");
        let guest = join(2,"G".into(),"doc".into(),&format!("127.0.0.1:{port}"),"sort".into()).unwrap();
        assert!(wait_event(&guest,5000,|e| matches!(e,NetEvent::SnapshotDone)).is_some());
        let make = |r,n,t,site| Op { sheet:0,row:r,col:0,value:ValueWire::Number(n),formula:None,ts:t,site };
        let batch = |row,ts,site| SortBatch::new(sheetcore::sync::SortPermutation {
            sheet:0,structural_revision:0,name:"Sheet1".into(),region:(row,0,row+1,0),
            horizontal:false,order:vec![row+1,row],first_ts:ts,site,digest:[0;32],
        },vec![Arc::new(make(row,1.,ts,site)),Arc::new(make(row+1,2.,ts+1,site))],vec![]);
        host.broadcast_ops(vec![make(0,2.,1,1),make(1,1.,1,1),make(4,2.,1,1),make(5,1.,1,1)]);
        host.broadcast_sort(batch(0,2,1));
        let Some(NetEvent::Sort(_,vote)) = wait_event(&guest,5000,|e| matches!(e,NetEvent::Sort(..))) else {
            panic!("missing host sort");
        };
        // Keep the GUI's vote pending while the guest negotiates the opposite direction.
        guest.broadcast_sort(batch(4,4,2));
        guest.broadcast_op(make(8,9.,9,2));
        assert!(wait_event(&host,3000,|e| matches!(e,NetEvent::Ops(v) if v.iter().any(|o| o.row==8))).is_some());
        vote.send(false).unwrap();
        assert!(wait_event(&guest,3000,|e| matches!(e,NetEvent::Ops(v) if v.iter().any(|o| o.ts==2))).is_some());
        assert!(guest.is_live());
        host.broadcast_sort(batch(0,12,1));
        let Some(NetEvent::Sort(_,late_vote)) = wait_event(&guest,3000,|e| matches!(e,NetEvent::Sort(..))) else {
            panic!("missing second offer");
        };
        guest.shutdown();
        assert!(wait_event(&host,3000,|e| matches!(e,NetEvent::PeerLeft(2))).is_some());
        assert!(wait_event(&guest,3000,|e| matches!(e,NetEvent::Disconnected(_))).is_some());
        assert!(late_vote.send(true).is_err());
    }

    #[test]
    fn negotiated_sort_preserves_order_recovers_a_divergent_replica_and_seeds_late_join() {
        let _env = crate::test_env::TestEnv::new("sort_wire_order");
        let (host, port) = host_for_test(1,"host","doc","sort");
        let addr = format!("127.0.0.1:{port}");
        for (r,n) in [(0,2.),(1,1.)] { host.broadcast_op(op(r,n,1,1)); }
        let writer = join(2,"writer".into(),"doc".into(),&addr,"sort".into()).unwrap();
        let reader = join(3,"reader".into(),"doc".into(),&addr,"sort".into()).unwrap();
        for p in [&writer,&reader] { assert!(wait_for(p,5,|e| matches!(e,NetEvent::SnapshotDone))); }
        let ops = vec![Arc::new(op(0,1.,2,2)), Arc::new(op(1,2.,3,2))];
        let plan = sheetcore::sync::SortPermutation { structural_revision: 0, sheet:0, name:"Sheet1".into(), region:(0,0,1,0),
            horizontal:false, order:vec![1,0], first_ts:2, site:2, digest:[0;32] };
        writer.broadcast_sort(SortBatch::new(plan,ops.clone(),vec![]));
        writer.broadcast_op(op(1,9.,4,2));
        assert!(wait_for(&host,5,|e| matches!(e,NetEvent::Sorted(batch) if batch.ops == ops)));
        let Some(NetEvent::Sort(offered,reply)) = wait_event(&reader,5000,|e| matches!(e,NetEvent::Sort(..))) else { panic!("expected negotiated permutation"); };
        assert_eq!(offered.order,[1,0]);
        // This recipient's source differs. Its exact fallback must precede the later edit.
        reply.send(false).unwrap();
        let Some(NetEvent::Ops(initial)) = wait_event(&reader,5000,|e| matches!(e,NetEvent::Ops(_))) else { panic!("no recovery"); };
        assert_eq!(initial,[(*ops[0]).clone(),(*ops[1]).clone()]);
        assert!(wait_for(&reader,5,|e| matches!(e,NetEvent::Ops(batch) if batch.as_slice()==[op(1,9.,4,2)])));
        let late = join(4,"late".into(),"doc".into(),&addr,"sort".into()).unwrap();
        let Some(NetEvent::Ops(snapshot)) = wait_event(&late,5000,|e| matches!(e,NetEvent::Ops(v) if !v.is_empty())) else { panic!("missing snapshot"); };
        assert_eq!(snapshot,[op(0,1.,2,2),op(1,9.,4,2)]);
    }

    #[test]
    fn successful_sort_sends_only_permutation_and_legacy_gets_exact_cells_and_formats() {
        let mut fmt = sheetcore::style::CellStyle::default();
        fmt.bold = true;
        let ops = vec![Arc::new(op(0,1.,2,2)), Arc::new(op(1,2.,3,2))];
        let plan = sheetcore::sync::SortPermutation { structural_revision: 0, sheet:0, name:"Sheet1".into(), region:(0,0,1,0),
            horizontal:false, order:vec![1,0], first_ts:2, site:2, digest:[0;32] };
        let batch = SortBatch::new(plan,ops,vec![(0,0,fmt.clone()),(1,0,Default::default())]);
        for supported in [false,true] {
            let (ack,rx) = channel();
            ack.send((1,SortResponse::NeedCells)).unwrap(); // already-finished offer
            ack.send((2,SortResponse::Accepted)).unwrap();
            let mut frames = Vec::new();
            assert!(send_sort(&batch,supported,false,true,&rx,|line| {
                frames.push(serde_json::from_str::<Msg>(&line).unwrap()); true
            }));
            if supported {
                assert!(matches!(frames.as_slice(),[Msg::SortPermutation(_)]));
                let replay = SortBatch::expand(&batch.offer(),|r,_| {
                    (ValueWire::Number(if r==0 {2.} else {1.}),None,Arc::new(if r==1 {fmt.clone()} else {Default::default()}))
                }).unwrap();
                assert_eq!(replay.ops,batch.ops);
                assert_eq!(replay.styles,batch.styles);
                assert!(SortBatch::expand(&batch.offer(),|_,_| (ValueWire::Empty,None,Arc::default())).is_none());
            } else {
                assert!(matches!(frames.as_slice(),[Msg::SnapshotChunk { ops,.. }, Msg::StyleOp { items,.. }] if ops.len()==2 && items.len()==2));
            }
        }
    }

    #[test]
    fn negotiated_batch_reaches_host_and_peer_in_order_and_preserves_locked_cell() {
        let (host, port) = host_for_test(1, "host", "doc", "room-pw");
        let addr = format!("127.0.0.1:{port}");
        let a = join(2, "writer".into(), "doc".into(), &addr, "room-pw".into()).unwrap();
        let b = join(3, "reader".into(), "doc".into(), &addr, "room-pw".into()).unwrap();
        for peer in [&a, &b] {
            assert!(wait_event(peer, 5000, |e| matches!(e, NetEvent::SnapshotDone)).is_some());
        }
        b.request_lock(0, 4, 0, "reader");
        assert!(wait_event(&host, 5000, |e| matches!(e, NetEvent::LockOk { site: 3, row: 4, .. })).is_some());
        let ops: Vec<_> = (0..10).map(|row| Op {
            sheet: 0, row, col: 0, value: ValueWire::Number(row as f64), formula: None,
            ts: u64::from(row) + 1, site: 2,
        }).collect();
        let mut legacy = Vec::new();
        cell_frames(ops.clone(), true, false, |line| legacy.push(serde_json::from_str::<Msg>(&line).unwrap()));
        assert!(legacy.len() == 10 && legacy.iter().all(|m| matches!(m, Msg::Op(_))));
        a.broadcast_ops(ops);
        for net in [&host, &b] {
            let Some(NetEvent::Ops(ops)) = wait_event(net, 5000, |e| matches!(e, NetEvent::Ops(_))) else { panic!("missing batch"); };
            assert_eq!(ops.iter().map(|op| op.row).collect::<Vec<_>>(), [0,1,2,3,5,6,7,8,9]);
            assert!(ops.iter().all(|op| op.site == 2));
        }
        assert!(wait_event(&a, 5000, |e| matches!(e, NetEvent::WriteRejected { row: 4, holder: 3, .. })).is_some());
    }

    #[test]
    fn host_enforces_edit_leases_against_conflicting_ops_styles_merges_and_structural_edits() {
        let (host, port) = host_for_test(1, "宿主", "doc", "room-pw");
        host.broadcast_op(Op {
            sheet: 0,
            row: 3,
            col: 2,
            value: ValueWire::Number(100.0),
            formula: None,
            ts: 1,
            site: 1,
        });
        let addr = format!("127.0.0.1:{port}");
        let holder = join(2, "持锁人".into(), "doc".into(), &addr, "room-pw".into()).unwrap();
        let intruder = join(3, "闯入者".into(), "doc".into(), &addr, "room-pw".into()).unwrap();
        assert!(wait_event(&holder, 3000, |e| matches!(e, NetEvent::SnapshotDone)).is_some());
        assert!(wait_event(&intruder, 3000, |e| matches!(e, NetEvent::SnapshotDone)).is_some());

        // 持锁人先锁 (0, 1, 1)，再锁 (0, 3, 2)，验证旧锁会自动释放（防单成员批量占锁）
        holder.request_lock(0, 1, 1, "持锁人");
        assert!(wait_event(&host, 3000, |e| matches!(e, NetEvent::LockOk { site: 2, row: 1, col: 1, .. })).is_some());
        holder.request_lock(0, 3, 2, "持锁人");
        assert!(wait_event(&host, 3000, |e| matches!(e, NetEvent::LockRelease { site: 2, row: 1, col: 1, .. })).is_some());
        assert!(wait_event(&host, 3000, |e| matches!(e, NetEvent::LockOk { site: 2, row: 3, col: 2, .. })).is_some());

        // 闯入者绕过前端直接向 (0, 3, 2) 发送 Op、StyleOp、覆盖该格的 MergeOp 及上方插行 Structural
        intruder.broadcast_op(Op {
            sheet: 0,
            row: 3,
            col: 2,
            value: ValueWire::Number(777.0),
            formula: None,
            ts: 99,
            site: 3,
        });
        assert!(
            wait_event(
                &intruder,
                3000,
                |e| matches!(e, NetEvent::WriteRejected { holder: 2, row: 3, col: 2, revert_ops, .. }
                    if revert_ops.first().and_then(|(_, _, o)| o.as_ref()).is_some_and(|o| o.value == ValueWire::Number(100.0)))
            )
            .is_some(),
            "闯入者写他人持锁格必须收到 WriteRejected 及权威旧值 100.0 回滚"
        );

        let mut bold = CellStyle::default();
        bold.bold = true;
        let mut requested: Vec<_> = (0..700).map(|row| (row, 4, bold.clone())).collect();
        requested[300] = (3, 2, bold);
        intruder.broadcast_style(0, requested);
        assert!(
            wait_event(&intruder, 3000, |e| matches!(e, NetEvent::WriteRejected { holder: 2, row: 3, col: 2, .. })).is_some(),
            "闯入者改他人持锁格样式必须被驳回"
        );

        assert!(host.host_styles.as_ref().unwrap().lock().unwrap().len()==0,
            "the held cell in the middle must reject all 700 styles");

        intruder.broadcast_merge(0, (2, 1, 4, 3), true);
        assert!(
            wait_event(&intruder, 3000, |e| matches!(e, NetEvent::WriteRejected { holder: 2, revert_merge: Some((2, 1, 4, 3, false)), .. })).is_some(),
            "闯入者合并覆盖他人持锁格必须被驳回并附带反向解合指令"
        );

        intruder.broadcast_structural(0, &Structural::InsertRows { at: 1, n: 1 }).unwrap();
        assert!(
            wait_event(&intruder, 3000, |e| matches!(e, NetEvent::StructuralRejected(reason) if reason.contains("持锁人"))).is_some(),
            "闯入者在持锁格上方插行必须被宿主拒绝"
        );

        // 宿主自身若直接向持锁格广播写入，也同样受权威租约表拦截
        host.broadcast_op(Op {
            sheet: 0,
            row: 3,
            col: 2,
            value: ValueWire::Number(888.0),
            formula: None,
            ts: 100,
            site: 1,
        });
        assert!(
            wait_event(&host, 2000, |e| matches!(e, NetEvent::WriteRejected { holder: 2, row: 3, col: 2, .. })).is_some(),
            "宿主自身也不能越过客户端持有的有效编辑租约"
        );

        // 持锁人正常写入 250.0 并释放锁后，宿主与其他客户端均应收到 250.0
        holder.broadcast_op(Op {
            sheet: 0,
            row: 3,
            col: 2,
            value: ValueWire::Number(250.0),
            formula: None,
            ts: 5,
            site: 2,
        });
        holder.release_lock(0, 3, 2);
        assert!(
            wait_event(&host, 3000, |e| matches!(e, NetEvent::Ops(v) if v.iter().any(|o| o.value == ValueWire::Number(250.0)))).is_some(),
            "持锁人自身写入必须成功生效"
        );
    }

    #[cfg(windows)]
    #[test]
    fn collab_peer_relay_transfers_signed_update_across_multiple_slices_and_blocks_forged_sig() {
        let env = crate::test_env::TestEnv::new("collab-peer-update");
        let official_kp = crate::update::cng::TestKeyPair::generate();
        let forged_kp = crate::update::cng::TestKeyPair::generate();
        env.sc("SC_UPDATE_PUBKEY", &official_kp.pubkey_hex);

        // 构造跨越多个 192KB 分片的测试安装包（~420 KB）验证流式重组与尾部完整性校验
        let raw_exe: Vec<u8> = (0..(420 * 1024)).map(|i| ((i * 31 + 7) & 0xFF) as u8).collect();
        let (manifest, full_exe) = crate::update::make_test_signed_release(
            &official_kp,
            "99.2",
            &raw_exe,
            "协作无感接力更新",
        );
        let seed_exe = env.path("seed-CELLAN.exe");
        std::fs::write(&seed_exe, &full_exe).unwrap();

        let (host, port) = host_for_test(1, "宿主旧版", "budget.xlsx", "pw");
        let client_new = join(
            2,
            "已升级成员".into(),
            "budget.xlsx".into(),
            &format!("127.0.0.1:{port}"),
            "pw".into(),
        )
        .unwrap();
        let client_old = join(
            3,
            "待升级成员".into(),
            "budget.xlsx".into(),
            &format!("127.0.0.1:{port}"),
            "pw".into(),
        )
        .unwrap();

        assert!(wait_event(&client_new, 5000, |e| matches!(e, NetEvent::SnapshotDone)).is_some());
        assert!(wait_event(&client_old, 5000, |e| matches!(e, NetEvent::SnapshotDone)).is_some());

        // 伪造签名的通告必须被宿主静默拦截，不会产生任何 PeerUpdateOffer
        let (evil_manifest, _) =
            crate::update::make_test_signed_release(&forged_kp, "99.9", b"fake", "evil");
        let forged_wire = serde_json::to_string(&Msg::UpdateAnnounce {
            site: 2,
            version: evil_manifest.version,
            size: evil_manifest.size,
            sha256: evil_manifest.sha256,
            sig: evil_manifest.sig,
            notes: evil_manifest.notes,
        })
        .unwrap();
        let _ = client_new.cmd.send(Cmd::Broadcast(forged_wire));

        // 合法签名的新版成员（site=2）宣告更新 → 宿主（site=1）与另一旧版客户端（site=3）均收到通告
        client_new.set_update_bundle_for_test(seed_exe.clone(), manifest.clone());
        client_new.announce_local_signed_update();

        let host_offer = wait_event(&host, 5000, |e| {
            matches!(e, NetEvent::PeerUpdateOffer { peer_site: 2, manifest: m, .. } if m.version == "99.2")
        });
        assert!(host_offer.is_some(), "宿主应收到合法签名的 99.2 更新通告");

        let peer_offer = wait_event(&client_old, 5000, |e| {
            matches!(e, NetEvent::PeerUpdateOffer { peer_site: 2, manifest: m, .. } if m.version == "99.2")
        });
        assert!(peer_offer.is_some(), "同房间的旧版客户端也应经宿主转发收到 99.2 更新通告");

        // 客户端 3 经宿主路由从客户端 2 拉取完整签名包并完成双重校验
        client_old.request_peer_update(2, &manifest).unwrap();
        let ready = wait_event(&client_old, 8000, |e| {
            matches!(e, NetEvent::PeerUpdateReady { .. } | NetEvent::PeerUpdateFailed(_))
        })
        .expect("应在时限内收到更新完成事件");
        match ready {
            NetEvent::PeerUpdateReady {
                version,
                verified_exe,
            } => {
                assert_eq!(version, "99.2");
                assert_eq!(std::fs::read(&verified_exe).unwrap(), full_exe);
                assert!(crate::update::inspect_signed_exe(&verified_exe).is_some());
            }
            other => panic!("预期 PeerUpdateReady，实际收到：{other:?}"),
        }
    }

    #[test]
    fn poll_net_coalesces_multi_chunk_ops_and_syncs_axis_and_palette_styles() {
        use std::time::Instant;
        let env = crate::test_env::TestEnv::new("net_coalesce_and_axis_styles");
        let ctx = eframe::egui::Context::default();
        let mut host = crate::SheetApp::new_with_context(&ctx, None);
        let mut guest = crate::SheetApp::new_with_context(&ctx, None);
        host.wb.path = Some(env.path("host_perf.xlsx"));
        guest.wb.path = Some(env.path("guest_perf.xlsx"));

        let (net_host, port) = host_for_test(1, "Host", "perf-doc", "pw");
        let mut peer_host = sheetcore::sync::Peer::new(1);
        peer_host.seed_workbook(&host.wb);
        net_host.seed_snapshot(
            &peer_host,
            &host.wb,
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
        host.doc.collab.peer = Some(peer_host);
        host.net = Some(net_host);
        host.undo.set_site(1);

        guest.net = Some(
            join(
                2,
                "Guest".into(),
                "perf-doc".into(),
                &format!("127.0.0.1:{port}"),
                "pw".into(),
            )
            .unwrap(),
        );
        guest.doc.collab.peer = Some(sheetcore::sync::Peer::new(2));
        guest.undo.set_site(2);

        let deadline = Instant::now() + Duration::from_secs(8);
        while guest.doc.collab.in_snapshot || !guest.net.as_ref().unwrap().connected.load(Ordering::Relaxed) {
            host.poll_net();
            guest.poll_net();
            assert!(Instant::now() < deadline, "guest snapshot sync timed out");
            std::thread::sleep(Duration::from_millis(2));
        }
        guest.doc.audit.rev.clear();

        let mut coords = Vec::with_capacity(2_500);
        for row in 0..2_500u32 {
            host.wb.sheet_mut(0).set(
                row,
                0,
                sheetcore::Cell {
                    value: sheetcore::Value::Number(f64::from(row + 1)),
                    formula: None,
                },
            );
            coords.push((0usize, row, 0u32));
        }
        host.broadcast_cells(&coords);

        // Give the 5 compressed Ops frames time to land in guest's channel, then drain with poll_net().
        std::thread::sleep(Duration::from_millis(120));
        guest.doc.audit.rev.clear();
        let drain_deadline = Instant::now() + Duration::from_secs(8);
        while guest.wb.sheet(0).value(2_499, 0) != sheetcore::Value::Number(2_500.0) {
            guest.poll_net();
            assert!(Instant::now() < drain_deadline, "2500-cell burst did not converge");
            std::thread::sleep(Duration::from_millis(5));
        }
        let total_rev_cells: usize = guest.doc.audit.rev.iter().map(|e| e.cells.len()).sum();
        assert!(
            guest.doc.audit.rev.len() <= 3 && total_rev_cells <= 600,
            "coalesced poll_net must cap remote revision entries: entries={}, cells={total_rev_cells}",
            guest.doc.audit.rev.len()
        );

        // Whole-column style via apply_style_xy syncs via O(1) AxisStyleOp instead of 1M per-cell styles.
        host.sheet_idx = 0;
        host.sel = (0, 1);
        host.sel_end = (1_048_575, 1);
        host.doc.view.extra_sel.clear();
        host.apply_style_xy(|st, _, _| {
            st.bold = true;
            st.fill = Some([0xE2, 0xF0, 0xD9]);
        });
        let axis_deadline = Instant::now() + Duration::from_secs(8);
        while !guest.wb.styles.get(guest.wb.sheet(0).style_of(500_000, 1)).bold {
            host.poll_net();
            guest.poll_net();
            assert!(Instant::now() < axis_deadline, "whole-column AxisStyleOp did not converge");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            guest.wb.styles.get(guest.wb.sheet(0).style_of(500_000, 1)).fill,
            Some([0xE2, 0xF0, 0xD9])
        );
    }

    #[test]
    fn transient_disconnect_resumes_via_watermark_without_resending_baseline() {
        let _env = crate::test_env::TestEnv::new("net_watermark_resume");
        let (host, port) = host_for_test(1, "Host", "resume-doc", "pw");
        let mut wb = sheetcore::Workbook::new_blank();
        let mut peer = sheetcore::sync::Peer::new(1);
        for row in 0..800u32 {
            let cell = sheetcore::Cell {
                value: sheetcore::Value::Number(f64::from(row + 10)),
                formula: None,
            };
            wb.sheet_mut(0).set(row, 0, cell);
        }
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

        // Guest joins WITHOUT base_hash: initial join pulls full snapshot (delta_sync == false).
        let guest = join(
            2,
            "Guest".into(),
            "resume-doc".into(),
            &format!("127.0.0.1:{port}"),
            "pw".into(),
        )
        .unwrap();
        let first_welcome = wait_event(&guest, 5000, |e| matches!(e, NetEvent::Welcome { .. }));
        assert!(
            matches!(first_welcome, Some(NetEvent::Welcome { delta_sync: false, .. })),
            "initial join without base_hash must use full snapshot: {first_welcome:?}"
        );
        assert!(wait_event(&guest, 5000, |e| matches!(e, NetEvent::SnapshotDone)).is_some());

        // Guest sends an AxisStyleOp before transient disconnect; Host echoes it back so
        // `unconfirmed_styles` returns to 0 and watermark incremental resume stays enabled.
        let mut bold_col = sheetcore::style::CellStyle::default();
        bold_col.bold = true;
        guest.broadcast_axis_styles(
            0,
            AxisStylePatch {
                rows: Vec::new(),
                cols: vec![(2, Some(bold_col))],
            },
        );
        assert!(
            wait_event(&host, 5000, |e| matches!(e, NetEvent::AxisStyles { sheet: 0, .. }))
                .is_some(),
            "host must receive guest AxisStyleOp"
        );
        let echo_deadline = std::time::Instant::now() + Duration::from_secs(5);
        while guest.unconfirmed_styles.load(Ordering::Acquire) != 0 {
            assert!(
                std::time::Instant::now() < echo_deadline,
                "guest unconfirmed_styles did not drain after Host AxisStyleOp echo"
            );
            std::thread::sleep(Duration::from_millis(5));
        }

        // Drop Guest's TCP socket transiently while Host writes a new cell.
        guest.disconnect_socket_for_test();
        assert!(wait_event(&guest, 5000, |e| matches!(e, NetEvent::Disconnected(_))).is_some());
        let high_clock = 1_u64 << 40;
        host.broadcast_op(sheetcore::sync::Op {
            sheet: 0,
            row: 5,
            col: 3,
            value: sheetcore::sync::ValueWire::Number(9876.0),
            formula: None,
            ts: high_clock,
            site: 1,
        });

        // Guest reconnects automatically using its recorded watermark -> delta_sync == true!
        let second_welcome = wait_event(&guest, 8000, |e| matches!(e, NetEvent::Welcome { .. }));
        assert!(
            matches!(second_welcome, Some(NetEvent::Welcome { delta_sync: true, clock, .. }) if clock == high_clock),
            "transient reconnect must resume incrementally via watermark: {second_welcome:?}"
        );
        let delta_op = wait_event(&guest, 5000, |e| {
            matches!(e, NetEvent::Ops(ops) if ops.iter().any(|o| o.row == 5 && o.col == 3 && o.value == sheetcore::sync::ValueWire::Number(9876.0)))
        });
        assert!(delta_op.is_some(), "missed incremental op during transient disconnect");
        assert!(wait_for(&guest, 5, |e| matches!(e, NetEvent::SnapshotDone)));
        guest.broadcast_op(op(6, 22., high_clock + 1, 2));
        assert!(wait_for(&host, 5, |e| matches!(e, NetEvent::Ops(ops) if ops.iter().any(|o| o.ts == high_clock + 1))));
    }

    #[test]
    fn baseline_explicit_zero_mask_and_session_axis_styles_converge_across_join_and_sort() {
        use sheetcore::{Cell, Value};
        use std::time::Instant;

        let env = crate::test_env::TestEnv::new("net_axis_zero_mask_sort");
        let ctx = eframe::egui::Context::default();
        let mut host = crate::SheetApp::new_with_context(&ctx, None);
        let mut guest = crate::SheetApp::new_with_context(&ctx, None);
        host.wb.path = Some(env.path("host_axis_sort.xlsx"));
        guest.wb.path = Some(env.path("guest_axis_sort.xlsx"));

        // Baseline setup on Host:
        // - Column 0 has whole-column bold style (`bold_id != 0`).
        // - Cell (0, 0) = 20.0 has an explicit `sid == 0` mask (unbolded override inside bold col).
        // - Cells (1, 0) = 10.0 and (2, 0) = 30.0 inherit bold from column 0.
        // - Column 1 has values [200.0, 100.0, 300.0] with default style initially.
        let mut bold_fmt = host.wb.styles.get(0).clone();
        bold_fmt.bold = true;
        let bold_id = host.wb.styles.intern(bold_fmt);
        host.wb.sheet_mut(0).set_col_style(0, bold_id);

        for (r, v0, v1) in [(0u32, 20.0, 200.0), (1, 10.0, 100.0), (2, 30.0, 300.0)] {
            host.wb.sheet_mut(0).set(
                r,
                0,
                Cell {
                    value: Value::Number(v0),
                    formula: None,
                },
            );
            host.wb.sheet_mut(0).set(
                r,
                1,
                Cell {
                    value: Value::Number(v1),
                    formula: None,
                },
            );
        }
        host.wb.sheet_mut(0).set_style(0, 0, 0);
        assert_eq!(host.wb.sheet(0).explicit_style_of(0, 0), Some(0));
        assert!(!host.wb.styles.get(host.wb.sheet(0).style_of(0, 0)).bold);
        assert!(host.wb.styles.get(host.wb.sheet(0).style_of(1, 0)).bold);

        let (net_host, port) = host_for_test(1, "Host", "axis-sort-doc", "pw");
        let mut peer_host = sheetcore::sync::Peer::new(1);
        peer_host.seed_workbook(&host.wb);
        net_host.seed_snapshot(
            &peer_host,
            &host.wb,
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
        host.doc.collab.peer = Some(peer_host);
        host.net = Some(net_host);
        host.undo.set_site(1);

        guest.net = Some(
            join(
                2,
                "Guest".into(),
                "axis-sort-doc".into(),
                &format!("127.0.0.1:{port}"),
                "pw".into(),
            )
            .unwrap(),
        );
        guest.doc.collab.peer = Some(sheetcore::sync::Peer::new(2));
        guest.undo.set_site(2);

        fn poll_until(
            h: &mut crate::SheetApp,
            g: &mut crate::SheetApp,
            label: &str,
            mut pred: impl FnMut(&crate::SheetApp, &crate::SheetApp) -> bool,
        ) {
            let deadline = Instant::now() + Duration::from_secs(8);
            while !pred(h, g) {
                h.poll_net();
                g.poll_net();
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for {label}: H={} G={}",
                    h.status,
                    g.status
                );
                std::thread::sleep(Duration::from_millis(2));
            }
        }

        poll_until(&mut host, &mut guest, "initial snapshot", |_, g| {
            !g.doc.collab.in_snapshot
                && g.net.as_ref().unwrap().connected.load(Ordering::Relaxed)
                && g.wb.sheet(0).value(2, 0) == Value::Number(30.0)
        });

        // 1. Full snapshot must preserve BOTH col 0 bold AND cell (0, 0)'s explicit `sid == 0` mask.
        assert!(guest.wb.styles.get(guest.wb.sheet(0).style_of(1, 0)).bold);
        assert!(guest.wb.styles.get(guest.wb.sheet(0).style_of(500_000, 0)).bold);
        assert!(
            !guest.wb.styles.get(guest.wb.sheet(0).style_of(0, 0)).bold,
            "explicit sid==0 mask at (0,0) must survive full snapshot over bold col 0"
        );

        // 2. Mid-session: Guest sets whole-column italic on column 1 via AxisStyleOp.
        guest.sheet_idx = 0;
        guest.sel = (0, 1);
        guest.sel_end = (1_048_575, 1);
        guest.doc.view.extra_sel.clear();
        assert!(guest.apply_style_xy(|st, _, _| st.italic = true));
        poll_until(&mut host, &mut guest, "live AxisStyleOp on col 1", |h, g| {
            h.wb.styles.get(h.wb.sheet(0).style_of(500_000, 1)).italic
                && g.net.as_ref().unwrap().unconfirmed_styles.load(Ordering::Acquire) == 0
        });

        // 3. Guest sorts (0, 0, 2, 1) ascending by col 0: [10.0, 20.0, 30.0].
        //    RoomGrids::expand on Host must match Guest's digest (preserving both the moved `sid == 0`
        //    mask on 20.0 -> row 1 and live `axis_cols[1]` italic style).
        guest.sort_region((0, 0, 2, 1), 0, true);
        poll_until(&mut host, &mut guest, "ascending sort convergence", |h, g| {
            h.wb.sheet(0).value(0, 0) == Value::Number(10.0)
                && g.net.as_ref().unwrap().pending_sort_ranges().is_empty()
        });
        for app in [&host, &guest] {
            assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(10.0));
            assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(20.0));
            assert_eq!(app.wb.sheet(0).value(2, 0), Value::Number(30.0));
            assert!(app.wb.styles.get(app.wb.sheet(0).style_of(0, 0)).bold);
            assert!(
                !app.wb.styles.get(app.wb.sheet(0).style_of(1, 0)).bold,
                "unbolded sid==0 mask must move with 20.0 to (1, 0)"
            );
            assert!(app.wb.styles.get(app.wb.sheet(0).style_of(2, 0)).bold);
            for r in 0..=2 {
                assert!(
                    app.wb.styles.get(app.wb.sheet(0).style_of(r, 1)).italic,
                    "live col 1 italic style must remain intact at ({r}, 1)"
                );
            }
        }

        // 4. Add an explicit underline+italic style on (0, 1), then trigger a rejected sort on Guest
        //    while Host locks (0, 0): SortCorrection/sort_repairs must restore (2, 1) to col 1's live
        //    italic style rather than clobbering it with default un-italicized style.
        let mut ul_italic = guest.wb.styles.get(guest.wb.sheet(0).style_of(0, 1)).clone();
        ul_italic.underline = true;
        let ul_id = guest.wb.styles.intern(ul_italic);
        guest.wb.sheet_mut(0).set_style(0, 1, ul_id);
        guest.broadcast_cell_styles(&[(0, 0, 1)]);
        poll_until(&mut host, &mut guest, "explicit underline on (0, 1)", |h, g| {
            h.wb.styles.get(h.wb.sheet(0).style_of(0, 1)).underline
                && g.net.as_ref().unwrap().unconfirmed_styles.load(Ordering::Acquire) == 0
        });

        host.editing = Some(crate::EditState::new("10".into()));
        host.editor.edit_sheet = Some(0);
        host.editor.edit_sel = Some((0, 0));
        host.net.as_ref().unwrap().request_lock(0, 0, 0, "Host");
        // Guest has not polled Host's lock yet -> attempts descending sort optimistically.
        guest.sort_region((0, 0, 2, 1), 0, false);
        poll_until(&mut host, &mut guest, "rejected sort repair", |_, g| {
            g.wb.sheet(0).value(0, 0) == Value::Number(10.0)
                && g.net.as_ref().unwrap().pending_sort_ranges().is_empty()
        });
        assert!(guest.wb.styles.get(guest.wb.sheet(0).style_of(0, 1)).underline);
        assert!(guest.wb.styles.get(guest.wb.sheet(0).style_of(0, 1)).italic);
        assert!(!guest.wb.styles.get(guest.wb.sheet(0).style_of(2, 1)).underline);
        assert!(
            guest.wb.styles.get(guest.wb.sheet(0).style_of(2, 1)).italic,
            "sort_repairs must preserve live axis italic on (2, 1)"
        );
    }

    #[test]
    fn watermark_cow_seq_log_deduplicates_and_survives_structural_shift() {
        let mut wm = HostWatermark::default();
        let op1 = Op {
            sheet: 0,
            row: 2,
            col: 1,
            value: ValueWire::Number(1.0),
            formula: None,
            ts: 2,
            site: 1,
        };
        let s1 = wm.record_ops([&op1]);
        let op2 = Op {
            sheet: 0,
            row: 5,
            col: 0,
            value: ValueWire::Number(2.0),
            formula: None,
            ts: 3,
            site: 1,
        };
        let s2 = wm.record_ops([&op2, &op1]);
        let snap = wm.clone();
        // Post-clone mutation does not affect snapshot
        let op3 = Op {
            sheet: 0,
            row: 8,
            col: 0,
            value: ValueWire::Number(3.0),
            formula: None,
            ts: 4,
            site: 1,
        };
        let _s3 = wm.record_ops([&op3]);
        let since_s1: Vec<_> = snap
            .op_log
            .since(s1)
            .filter(|(seq, k)| snap.op_seqs.get(k) == Some(seq))
            .map(|(_, k)| k)
            .collect();
        assert_eq!(since_s1, vec![(0, 5, 0), (0, 2, 1)]);
        assert_eq!(snap.seq, s2);
        // Structural insert shifts op_seqs and advances log_floor_seq
        let s_struct = wm.shift_structural(0, &Structural::InsertRows { at: 3, n: 2 });
        assert_eq!(wm.log_floor_seq, s_struct);
        assert!(wm.op_seqs.get(&(0, 2, 1)).is_some());
        assert!(wm.op_seqs.get(&(0, 7, 0)).is_some());
        assert!(wm.op_seqs.get(&(0, 10, 0)).is_some());
    }

    fn raw_client_handshake(
        port: u16,
        site: u32,
        name: &str,
        password: &str,
        auth: &str,
        binary_v3: bool,
    ) -> (TcpStream, BufReader<TcpStream>, sheetcore::wire::Session, Msg) {
        let stream = TcpStream::connect(("127.0.0.1", port)).expect("connect raw client");
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut w = stream.try_clone().unwrap();
        let mut reader = BufReader::new(stream);
        let challenge_line = read_line_bounded(&mut reader, MAX_PREAUTH_LINE)
            .unwrap()
            .expect("challenge line");
        let Msg::ChallengeSalt { nonce, salt, room_salt, .. } =
            serde_json::from_str::<Msg>(&challenge_line).expect("parse ChallengeSalt")
        else {
            panic!("expected ChallengeSalt, got {challenge_line}");
        };
        let raw_salt = sheetcore::wire::b64_decode(&salt).unwrap();
        let room_raw = sheetcore::wire::b64_decode(&room_salt).unwrap();
        let room = sheetcore::wire::RoomKey::derive(password, &room_raw);
        let mut sess = sheetcore::wire::Session::client_side(&room, &raw_salt);
        let hello = Msg::Hello {
            site,
            name: name.into(),
            doc: "doc".into(),
            proof: room.proof(nonce),
            auth: auth.into(),
            protocol_gen: sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
            min_protocol_gen: sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
            base_hash: String::new(),
            cell_shifts: true,
            room_tx: false,
            full_tx_overlay: false,
            conditional_paste: false,
            reorder_tx: true,
            table_image_sync: false,
            sort_permutation: false,
            palette_styles: true,
            resume_room: String::new(),
            resume_watermark: 0,
            resume_struct_rev: 0,
            binary_v3,
            compact_v3: false,
            overlay_unicode_labels: false,
            pivot_sync: false,
            validation_sync: false,
            table_filter_sync: false,
        };
        let frame = sess.seal(&serde_json::to_string(&hello).unwrap());
        write_line(&mut w, &frame).unwrap();

        // Welcome 握手帧必须始终保持 v2 文本行，确保与旧版客户端/宿主 100% 互通
        let welcome_frame = read_wire_frame(&mut reader, MAX_LINE, false)
            .unwrap()
            .expect("welcome frame");
        let WireFrame::Text(welcome_line) = welcome_frame else {
            panic!("Welcome 必须走 v2 文本帧");
        };
        let welcome_plain = sess.open(&welcome_line).expect("open Welcome");
        let welcome_msg: Msg = serde_json::from_str(&welcome_plain).expect("parse Welcome");
        (w, reader, sess, welcome_msg)
    }

    fn read_decoded_frame(
        reader: &mut BufReader<TcpStream>,
        sess: &mut sheetcore::wire::Session,
        allow_binary: bool,
    ) -> (bool, usize, Msg) {
        let frame = read_wire_frame(reader, MAX_LINE, allow_binary)
            .unwrap()
            .expect("expected frame");
        match frame {
            WireFrame::Text(line) => {
                let wire_bytes = line.len() + 1; // 含 '\n'
                let plain = sess.open(&line).expect("open v2 text frame");
                let msg = serde_json::from_str::<Msg>(&plain).expect("parse v2 json");
                (false, wire_bytes, msg)
            }
            WireFrame::Binary(body) => {
                let wire_bytes = 5 + body.len(); // 含 [0x02][4B LE len]
                let plain = sess.open_binary(&body).expect("open v3 binary frame");
                let msg = serde_json::from_str::<Msg>(&plain).expect("parse v3 json");
                (true, wire_bytes, msg)
            }
        }
    }

    #[test]
    fn binary_v3_host_and_client_bidirectional_live_sync_and_wire_probe() {
        let (host, port) = host_for_test(1, "宿主", "doc", "pw-v3-sync");
        let addr = format!("127.0.0.1:{port}");

        // 1. 真实 v3 客户端接入
        let guest = join(2, "新客户端".into(), "doc".into(), &addr, "pw-v3-sync".into()).unwrap();
        assert!(wait_event(&guest, 4000, |e| matches!(e, NetEvent::SnapshotDone)).is_some());
        assert!(wait_event(&host, 4000, |e| matches!(e, NetEvent::PeerJoined(2, _, _))).is_some());

        // 2. 原始 v3 协议探针验证握手与切帧边界
        let (mut probe_w, mut probe_r, mut probe_sess, welcome) =
            raw_client_handshake(port, 3, "探针V3", "pw-v3-sync", "auth-probe-3", true);
        assert!(
            matches!(welcome, Msg::Welcome { binary_v3: true, .. }),
            "双方支持时 Welcome 必须回传 binary_v3=true，实际：{welcome:?}"
        );
        // Welcome 之后的 Snapshot 帧必须自动切换为 v3 二进制帧（首字节 0x02）
        let mut saw_snap = false;
        for _ in 0..8 {
            let (is_bin, _, msg) = read_decoded_frame(&mut probe_r, &mut probe_sess, true);
            assert!(is_bin, "Welcome 后的后续帧应使用 v3 二进制帧，实际收到 v2：{msg:?}");
            if matches!(msg, Msg::Snapshot { .. } | Msg::SnapshotChunk { last: true, .. }) {
                saw_snap = true;
                break;
            }
        }
        assert!(saw_snap, "探针应通过 v3 二进制帧收到初始快照");
        assert!(wait_event(&host, 4000, |e| matches!(e, NetEvent::PeerJoined(3, _, _))).is_some());

        // 3. 探针发 v3 二进制 Op → 宿主与真实 v3 客户端均收到
        let op_from_probe = Op {
            sheet: 0,
            row: 4,
            col: 2,
            value: ValueWire::Number(321.5),
            formula: None,
            ts: 10,
            site: 3,
        };
        let bin_frame = probe_sess.seal_binary(&serde_json::to_string(&Msg::Op(op_from_probe)).unwrap());
        assert_eq!(bin_frame[0], sheetcore::wire::BINARY_V3_MAGIC);
        write_binary_frame(&mut probe_w, &bin_frame).unwrap();

        assert!(
            wait_event(&host, 4000, |e| matches!(e, NetEvent::Ops(ops) if ops.iter().any(|o| o.row == 4 && o.col == 2 && o.value == ValueWire::Number(321.5)))).is_some(),
            "宿主应正确解开 v3 二进制 Op"
        );
        assert!(
            wait_event(&guest, 4000, |e| matches!(e, NetEvent::Ops(ops) if ops.iter().any(|o| o.row == 4 && o.col == 2 && o.value == ValueWire::Number(321.5)))).is_some(),
            "真实 v3 客户端应收到转发的 Op"
        );

        // 4. 真实 v3 客户端发 Op → 宿主与探针均收到（探针收到的是 v3 二进制帧）
        let op_from_guest = Op {
            sheet: 0,
            row: 7,
            col: 1,
            value: ValueWire::Text("双向V3同步".into()),
            formula: None,
            ts: 11,
            site: 2,
        };
        guest.broadcast_ops(vec![op_from_guest]);
        assert!(
            wait_event(&host, 4000, |e| matches!(e, NetEvent::Ops(ops) if ops.iter().any(|o| o.row == 7 && o.col == 1))).is_some(),
            "宿主应收到真实 v3 客户端发出的 Op"
        );
        let mut probe_got_guest_op = false;
        for _ in 0..8 {
            let (is_bin, _, msg) = read_decoded_frame(&mut probe_r, &mut probe_sess, true);
            assert!(is_bin, "v3 广播帧应为二进制格式");
            match msg {
                Msg::Op(o) if o.row == 7 && o.col == 1 => {
                    assert_eq!(o.value, ValueWire::Text("双向V3同步".into()));
                    probe_got_guest_op = true;
                    break;
                }
                Msg::SnapshotChunk { ops, .. } | Msg::Ops { ops }
                    if ops.iter().any(|o| o.row == 7 && o.col == 1) =>
                {
                    probe_got_guest_op = true;
                    break;
                }
                _ => {}
            }
        }
        assert!(probe_got_guest_op, "v3 探针应通过二进制帧收到 guest 的编辑");
    }

    #[test]
    fn mixed_room_v2_legacy_and_v3_clients_interop_with_wire_reduction() {
        let (host, port) = host_for_test(1, "宿主", "doc", "pw-mix");
        let addr = format!("127.0.0.1:{port}");

        // 1. 模拟 1.74/1.75 旧版 v2 客户端（binary_v3 = false）
        let (mut v2_w, mut v2_r, mut v2_sess, v2_welcome) =
            raw_client_handshake(port, 10, "旧客户端V2", "pw-mix", "auth-v2-10", false);
        assert!(
            matches!(v2_welcome, Msg::Welcome { binary_v3: false, .. }),
            "旧客户端握手后 Welcome 必须回传 binary_v3=false，实际：{v2_welcome:?}"
        );
        // 旧客户端后续快照帧必须全部是 v2 文本行（allow_binary=false 严格校验不出现 0x02）
        loop {
            let (is_bin, _, msg) = read_decoded_frame(&mut v2_r, &mut v2_sess, false);
            assert!(!is_bin);
            if matches!(msg, Msg::Snapshot { .. }) {
                break;
            }
        }
        assert!(wait_event(&host, 4000, |e| matches!(e, NetEvent::PeerJoined(10, _, _))).is_some());

        // 2. 新版 v3 观测客户端（binary_v3 = true）+ 真实 join() v3 客户端
        let (mut v3_w, mut v3_r, mut v3_sess, v3_welcome) =
            raw_client_handshake(port, 11, "新观测V3", "pw-mix", "auth-v3-11", true);
        assert!(matches!(v3_welcome, Msg::Welcome { binary_v3: true, .. }));
        loop {
            let (is_bin, _, msg) = read_decoded_frame(&mut v3_r, &mut v3_sess, true);
            assert!(is_bin, "v3 观测端在 Welcome 后应只收二进制帧");
            if matches!(msg, Msg::Snapshot { .. }) {
                break;
            }
        }
        assert!(wait_event(&host, 4000, |e| matches!(e, NetEvent::PeerJoined(11, _, _))).is_some());

        let v3_real = join(12, "真实V3".into(), "doc".into(), &addr, "pw-mix".into()).unwrap();
        assert!(wait_event(&v3_real, 4000, |e| matches!(e, NetEvent::SnapshotDone)).is_some());
        assert!(wait_event(&host, 4000, |e| matches!(e, NetEvent::PeerJoined(12, _, _))).is_some());

        // 3. 旧 v2 客户端发编辑 → 宿主、真实 v3 客户端、v3 观测端均能收到
        let op_from_v2 = Op {
            sheet: 0,
            row: 2,
            col: 3,
            value: ValueWire::Text("来自V2旧客户端".into()),
            formula: None,
            ts: 20,
            site: 10,
        };
        write_line(&mut v2_w, &v2_sess.seal(&serde_json::to_string(&Msg::Op(op_from_v2)).unwrap()))
            .unwrap();
        assert!(
            wait_event(&v3_real, 4000, |e| matches!(e, NetEvent::Ops(ops) if ops.iter().any(|o| o.row == 2 && o.col == 3))).is_some(),
            "真实 v3 客户端必须收到旧 v2 客户端的编辑"
        );

        // 4. 新 v3 客户端发编辑 → 宿主与旧 v2 客户端（严格 v2 文本帧）均能收到
        let op_from_v3 = Op {
            sheet: 0,
            row: 3,
            col: 4,
            value: ValueWire::Number(888.0),
            formula: None,
            ts: 21,
            site: 11,
        };
        write_binary_frame(
            &mut v3_w,
            &v3_sess.seal_binary(&serde_json::to_string(&Msg::Op(op_from_v3)).unwrap()),
        )
        .unwrap();
        let mut v2_got_v3_op = false;
        for _ in 0..12 {
            let (is_bin, _, msg) = read_decoded_frame(&mut v2_r, &mut v2_sess, false);
            assert!(!is_bin, "旧 v2 客户端只能收到 v2 文本行");
            if matches!(msg, Msg::Op(ref o) if o.row == 3 && o.col == 4 && o.value == ValueWire::Number(888.0))
            {
                v2_got_v3_op = true;
                break;
            }
        }
        assert!(v2_got_v3_op, "旧 v2 客户端必须收到来自 v3 客户端的编辑");

        // 5. 宿主广播大批量操作（同一份 Arc<PreparedPayload> 同时发给 v2 和 v3 混合房间），比对真实线缆字节缩减
        let batch: Vec<Op> = (0..200u32)
            .map(|r| Op {
                sheet: 0,
                row: 100 + r,
                col: 1,
                value: ValueWire::Number(1000.0 + r as f64 * 0.5),
                formula: None,
                ts: 100 + u64::from(r),
                site: 1,
            })
            .collect();
        host.broadcast_ops(batch);

        let mut v2_batch_bytes = 0usize;
        for _ in 0..16 {
            let (is_bin, bytes, msg) = read_decoded_frame(&mut v2_r, &mut v2_sess, false);
            assert!(!is_bin);
            if let Msg::SnapshotChunk { ops, .. } | Msg::Ops { ops } = msg {
                if ops.len() == 200 && ops[0].row == 100 {
                    v2_batch_bytes = bytes;
                    break;
                }
            }
        }
        let mut v3_batch_bytes = 0usize;
        for _ in 0..16 {
            let (is_bin, bytes, msg) = read_decoded_frame(&mut v3_r, &mut v3_sess, true);
            assert!(is_bin);
            if let Msg::SnapshotChunk { ops, .. } | Msg::Ops { ops } = msg {
                if ops.len() == 200 && ops[0].row == 100 {
                    v3_batch_bytes = bytes;
                    break;
                }
            }
        }
        assert!(v2_batch_bytes > 0 && v3_batch_bytes > 0, "v2/v3 双方均应收到完整 200 格广播批次");
        assert!(
            v3_batch_bytes * 100 <= v2_batch_bytes * 78,
            "混合房间同一 PreparedPayload 广播时 v3 线缆字节应比 v2 减少 ≥22%：v3={v3_batch_bytes}B vs v2={v2_batch_bytes}B"
        );
    }

    #[test]
    fn record_capable_client_can_still_use_v2_text_frames() {
        v2_host_handshake(true);
    }

    #[test]
    fn legacy_host_without_record_transactions_is_refused_before_snapshot() {
        v2_host_handshake(false);
    }

    fn v2_host_handshake(record_moves: bool) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind mock legacy host");
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept client");
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut w = BufWriter::new(stream.try_clone().unwrap());
            let mut r = BufReader::new(stream);

            let salt = [7u8; 16];
            let room_salt = [9u8; 16];
            let nonce = 424242u64;
            let room_key = sheetcore::wire::RoomKey::derive("legacy-pw", &room_salt);
            let challenge = Msg::ChallengeSalt {
                nonce,
                salt: sheetcore::wire::b64_encode(&salt),
                room_salt: sheetcore::wire::b64_encode(&room_salt),
                protocol_gen: if record_moves {
                    sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED
                } else {
                    0
                },
                min_protocol_gen: if record_moves { 1 } else { 0 },
            };
            write_line(&mut w, &serde_json::to_string(&challenge).unwrap()).unwrap();

            let mut host_sess = sheetcore::wire::Session::host_side(&room_key, &salt);
            // 旧宿主仅支持 read_line_bounded（v2 文本行）
            let hello_line = read_line_bounded(&mut r, MAX_PREAUTH_LINE)
                .unwrap()
                .expect("hello line");
            let hello_plain = host_sess.open(&hello_line).expect("open v2 Hello");
            let hello: Msg = serde_json::from_str(&hello_plain).expect("parse Hello");
            assert!(
                matches!(hello, Msg::Hello { site: 5, binary_v3: true, .. }),
                "新客户端应在 Hello 中宣告 binary_v3=true"
            );

            // 旧宿主回传不含 binary_v3 字段的传统 Welcome + 空 Snapshot（v2 文本行）
            let mut welcome = serde_json::json!({"t":"Welcome","site":5,"doc":"doc","peers":[[1,"Host",1]],"delta_sync":false,"batch_ops":true,"clock":1});
            if record_moves {
                welcome["reorder_tx"] = true.into();
                welcome["protocol_gen"] = sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED.into();
                welcome["min_protocol_gen"] = 1u16.into();
            }
            write_line(&mut w, &host_sess.seal(&welcome.to_string())).unwrap();
            if !record_moves { return; }
            let snap = serde_json::to_string(&Msg::Snapshot { ops: Vec::new() }).unwrap();
            write_line(&mut w, &host_sess.seal(&snap)).unwrap();

            // 客户端收到旧 Welcome 后必须回退为 v2 文本行发送编辑，旧宿主用 read_line_bounded 应能无误解开
            let op_line = read_line_bounded(&mut r, MAX_LINE)
                .unwrap()
                .expect("client v2 op line");
            assert_ne!(
                op_line.as_bytes().first().copied(),
                Some(sheetcore::wire::BINARY_V3_MAGIC),
                "对旧宿主不得发送 v3 二进制帧"
            );
            let op_plain = host_sess.open(&op_line).expect("open client v2 op");
            let msg: Msg = serde_json::from_str(&op_plain).expect("parse client op");
            assert!(matches!(msg, Msg::Op(ref o) if o.row == 5 && o.col == 6));

            // 旧宿主发回一条 v2 Op，新客户端应能正常接收
            let reply_op = Msg::Op(Op {
                sheet: 0,
                row: 9,
                col: 1,
                value: ValueWire::Number(77.0),
                formula: None,
                ts: 30,
                site: 1,
            });
            write_line(&mut w, &host_sess.seal(&serde_json::to_string(&reply_op).unwrap())).unwrap();
            // 稍等确保客户端读完再结束连接
            std::thread::sleep(Duration::from_millis(200));
        });

        let addr = format!("127.0.0.1:{port}");
        let client = join(5, "新客户端".into(), "doc".into(), &addr, "legacy-pw".into()).unwrap();
        if !record_moves {
            assert!(matches!(wait_event(&client, 5000, |e| matches!(e, NetEvent::Denied(_) | NetEvent::SnapshotDone)),
                Some(NetEvent::Denied(reason)) if reason.contains("升级宿主")));
            assert!(!client.is_live());
            server.join().unwrap();
            return;
        }
        assert!(wait_event(&client, 5000, |e| matches!(e, NetEvent::SnapshotDone)).is_some());
        client.broadcast_ops(vec![Op {
            sheet: 0,
            row: 5,
            col: 6,
            value: ValueWire::Number(12.5),
            formula: None,
            ts: 2,
            site: 5,
        }]);
        assert!(
            wait_event(&client, 5000, |e| matches!(e, NetEvent::Ops(ops) if ops.iter().any(|o| o.row == 9 && o.col == 1 && o.value == ValueWire::Number(77.0)))).is_some(),
            "新客户端对旧宿主应能正常收发 v2 文本帧"
        );
        drop(client);
        server.join().expect("mock legacy host thread should succeed");
    }

    #[cfg(windows)]
    #[test]
    fn concurrent_peer_update_pulls_both_complete_via_compact_slices_without_starving_ops() {
        let env = crate::test_env::TestEnv::new("concurrent-peer-update-queue");
        let official_kp = crate::update::cng::TestKeyPair::generate();
        env.sc("SC_UPDATE_PUBKEY", &official_kp.pubkey_hex);

        // 450 KB 安装包跨越 3 个 192KB 分片，验证双节点并发拉取排队不静默丢包且不阻塞实时 Op
        let raw_exe: Vec<u8> = (0..(450 * 1024)).map(|i| ((i * 17 + 13) & 0xFF) as u8).collect();
        let (manifest, full_exe) = crate::update::make_test_signed_release(
            &official_kp,
            "99.5",
            &raw_exe,
            "并发接力更新测试",
        );
        let seed_exe = env.path("seed-995-CELLAN.exe");
        std::fs::write(&seed_exe, &full_exe).unwrap();

        let (host, port) = host_for_test(1, "宿主", "concurrent-upd.xlsx", "pw");
        let addr = format!("127.0.0.1:{port}");
        let seeder = join(2, "供种成员".into(), "concurrent-upd.xlsx".into(), &addr, "pw".into()).unwrap();
        let peer_b = join(3, "成员B".into(), "concurrent-upd.xlsx".into(), &addr, "pw".into()).unwrap();
        let peer_c = join(4, "成员C".into(), "concurrent-upd.xlsx".into(), &addr, "pw".into()).unwrap();

        for p in [&seeder, &peer_b, &peer_c] {
            assert!(wait_event(p, 5000, |e| matches!(e, NetEvent::SnapshotDone)).is_some());
        }
        seeder.set_update_bundle_for_test(seed_exe, manifest.clone());

        // 两个旧版成员几乎同时向同一供种成员发起拉取（旧实现第二个请求会被 AtomicBool 静默丢弃卡在 0%）
        peer_b.request_peer_update(2, &manifest).unwrap();
        peer_c.request_peer_update(2, &manifest).unwrap();

        // 供种期间宿主并发广播实时单元格操作，验证低优更新队列不饿死高优实时帧
        host.broadcast_op(Op {
            sheet: 0,
            row: 12,
            col: 3,
            value: ValueWire::Number(2026.0),
            formula: None,
            ts: 50,
            site: 1,
        });

        for (idx, receiver) in [(3, &peer_b), (4, &peer_c)] {
            let mut got_live_op = false;
            let mut got_update_ready = false;
            let deadline = std::time::Instant::now() + Duration::from_secs(12);
            while !(got_live_op && got_update_ready) {
                let rem = deadline.saturating_duration_since(std::time::Instant::now());
                let ev = receiver
                    .events
                    .recv_timeout(rem)
                    .unwrap_or_else(|_| panic!("peer {idx} timed out waiting for op+update"));
                match ev {
                    NetEvent::Ops(ops) if ops.iter().any(|o| o.row == 12 && o.col == 3) => {
                        got_live_op = true;
                    }
                    NetEvent::PeerUpdateReady { version, verified_exe } => {
                        assert_eq!(version, "99.5");
                        assert_eq!(std::fs::read(&verified_exe).unwrap(), full_exe);
                        got_update_ready = true;
                    }
                    NetEvent::PeerUpdateFailed(err) => {
                        panic!("peer {idx} update unexpectedly failed: {err}");
                    }
                    _ => {}
                }
            }
        }
    }

    #[test]
    fn save_checkpoints_and_post_structural_delta_reconnect_avoid_full_snapshot() {
        let _env = crate::test_env::TestEnv::new("checkpoint-and-structural-delta");
        let (host, port) = host_for_test(1, "Host", "checkpoint-doc", "pw");
        let mut wb = sheetcore::Workbook::new_blank();
        for r in 0..1_200u32 {
            wb.sheet_mut(0).set(
                r,
                0,
                sheetcore::model::Cell {
                    value: sheetcore::model::Value::Number(f64::from(r + 1)),
                    formula: None,
                },
            );
        }
        let mut host_peer = sheetcore::sync::Peer::new(1);
        host_peer.seed_workbook(&wb);
        host.set_base_hash("hash-v0".into());
        host.seed_snapshot(
            &host_peer,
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

        // 宿主编辑 1 格并保存 v1 检查点，再插行（struct_rev = 1）并再编辑 1 格后保存 v2 检查点
        host.broadcast_op(Op {
            sheet: 0,
            row: 0,
            col: 1,
            value: ValueWire::Number(111.0),
            formula: None,
            ts: 2,
            site: 1,
        });
        host.record_save_checkpoint("hash-v1".into());
        let _ = host.broadcast_structural(0, &sheetcore::structural::Structural::InsertRows { at: 0, n: 2 });
        host.broadcast_op(Op {
            sheet: 0,
            row: 0,
            col: 1,
            value: ValueWire::Number(222.0),
            formula: None,
            ts: 3,
            site: 1,
        });
        host.record_save_checkpoint("hash-v2".into());
        host.broadcast_op(Op {
            sheet: 0,
            row: 1,
            col: 1,
            value: ValueWire::Number(333.0),
            formula: None,
            ts: 4,
            site: 1,
        });

        // 持旧保存版本 hash-v1 的同事入房：即使宿主已插行且又保存了 hash-v2，仍走 delta_sync=true 增量同步！
        let addr = format!("127.0.0.1:{port}");
        let late_v1 = join_with_base(
            2,
            "ColleagueV1".into(),
            "checkpoint-doc".into(),
            &addr,
            "pw".into(),
            "hash-v1".into(),
        )
        .unwrap();

        let mut saw_delta_welcome = false;
        let mut saw_struct_insert = false;
        let mut received_ops = 0usize;
        let deadline = std::time::Instant::now() + Duration::from_secs(6);
        loop {
            let ev = late_v1
                .events
                .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .unwrap();
            match ev {
                NetEvent::Welcome { delta_sync, .. } => saw_delta_welcome = delta_sync,
                NetEvent::Structural {
                    sheet: 0,
                    op: sheetcore::structural::Structural::InsertRows { at: 0, n: 2 },
                    ..
                } => saw_struct_insert = true,
                NetEvent::Ops(ops) => received_ops += ops.len(),
                NetEvent::SnapshotDone => break,
                _ => {}
            }
        }
        assert!(saw_delta_welcome, "历史保存检查点 hash-v1 应命中增量入房");
        assert!(saw_struct_insert, "增量入房应自动补发检查点之后的插行结构变更");
        assert!(
            received_ops <= 5,
            "增量入房仅应收到少量变更格而非 1200 格全量基准，实际收到 {received_ops} 格"
        );

        // 验证在线断线重连期间发生结构插行（resume_struct_rev < struct_rev）仍走增量重连而非回退全量快照
        late_v1.disconnect_socket_for_test();
        assert!(wait_event(&late_v1, 4000, |e| matches!(e, NetEvent::Disconnected(_))).is_some());
        let _ = host.broadcast_structural(0, &sheetcore::structural::Structural::InsertCols { at: 0, n: 1 });
        host.broadcast_op(Op {
            sheet: 0,
            row: 5,
            col: 2,
            value: ValueWire::Number(999.0),
            formula: None,
            ts: 10,
            site: 1,
        });

        let mut reconnected_delta = false;
        let mut reconnected_insert_col = false;
        let mut reconnected_ops = 0usize;
        let reconn_deadline = std::time::Instant::now() + Duration::from_secs(8);
        loop {
            let ev = late_v1
                .events
                .recv_timeout(reconn_deadline.saturating_duration_since(std::time::Instant::now()))
                .unwrap();
            match ev {
                NetEvent::Welcome { delta_sync, .. } => reconnected_delta = delta_sync,
                NetEvent::Structural {
                    sheet: 0,
                    op: sheetcore::structural::Structural::InsertCols { at: 0, n: 1 },
                    ..
                } => reconnected_insert_col = true,
                NetEvent::Ops(ops) => reconnected_ops += ops.len(),
                NetEvent::SnapshotDone => break,
                _ => {}
            }
        }
        assert!(reconnected_delta, "断线期间发生插列后重连应继续走增量水位重连");
        assert!(reconnected_insert_col, "重连应补发断线窗口内的 InsertCols");
        assert!(reconnected_ops <= 4, "重连不应重发 1200 格基准，实际收到 {reconnected_ops} 格");
    }

    #[test]
    fn fast_snapshot_handoff_builds_columnar_workbook_off_ui_thread() {
        let _env = crate::test_env::TestEnv::new("fast-snapshot-handoff");
        let (host, port) = host_for_test(1, "Host", "handoff-doc", "pw");
        let mut wb = sheetcore::Workbook::new_blank();
        let mut bold = sheetcore::style::CellStyle::default();
        bold.bold = true;
        let bold_id = wb.styles.intern(bold);
        wb.sheet_mut(0).set_col_style(0, bold_id);
        wb.sheet_mut(0).set(
            0,
            0,
            sheetcore::model::Cell {
                value: sheetcore::model::Value::Number(50.0),
                formula: None,
            },
        );
        wb.sheet_mut(0).set(
            1,
            0,
            sheetcore::model::Cell {
                value: sheetcore::model::Value::Number(100.0),
                formula: Some("=A1*2".into()),
            },
        );
        let mut host_peer = sheetcore::sync::Peer::new(1);
        host_peer.seed_workbook(&wb);
        host.seed_snapshot(
            &host_peer,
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
        host.broadcast_merge(0, (2, 0, 3, 1), true);

        let guest_net = join(
            2,
            "FastGuest".into(),
            "handoff-doc".into(),
            &format!("127.0.0.1:{port}"),
            "pw".into(),
        )
        .unwrap();
        guest_net.enable_fast_snapshot_handoff();

        let mut ui_ops_events = 0usize;
        let deadline = std::time::Instant::now() + Duration::from_secs(6);
        let prepared = loop {
            let ev = guest_net
                .events
                .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .unwrap();
            match ev {
                NetEvent::Ops(_) => ui_ops_events += 1,
                NetEvent::PreparedSnapshotDone(snapshot) => break snapshot,
                NetEvent::SnapshotDone => panic!("expected a prepared full snapshot"),
                _ => {}
            }
        };
        assert_eq!(ui_ops_events, 0, "后台直接组装列式快照时不应向 UI 通道倾倒逐块 Ops");
        let mut guest_wb = sheetcore::Workbook::new_blank();
        let mut guest_peer = sheetcore::sync::Peer::new(2);
        prepared.install(&mut guest_wb, Some(&mut guest_peer));

        assert_eq!(guest_wb.sheet(0).value(0, 0), sheetcore::model::Value::Number(50.0));
        assert_eq!(
            guest_wb.sheet(0).get(1, 0).unwrap().formula.as_deref(),
            Some("=A1*2")
        );
        assert!(guest_wb.styles.get(guest_wb.sheet(0).style_of(10, 0)).bold);
        assert_eq!(guest_wb.sheet(0).merge_at(2, 0), Some((2, 0, 3, 1)));
    }

    #[test]
    fn fast_snapshot_handoff_retains_queued_full_base_across_delta_reconnect() {
        let _env = crate::test_env::TestEnv::new("handoff-reconnect-fifo");
        let (host, port) = host_for_test(1, "Host", "handoff", "pw");
        host.broadcast_op(super::tests::op(0, 11.0, 2, 1));
        // Keep the first Welcome behind the opt-in, regardless of thread scheduling.
        let (release, gate) = channel();
        *host.after_snapshot.lock().unwrap() = Some(Box::new(move || {
            gate.recv_timeout(Duration::from_secs(8)).unwrap();
        }));
        let mut guest = join(
            2, "Guest".into(), "handoff".into(), &format!("127.0.0.1:{port}"), "pw".into(),
        ).unwrap();
        guest.enable_fast_snapshot_handoff();
        release.send(()).unwrap();

        // The UI has prefetched the terminal event, but has yet to install its data.
        let full = wait_event(&guest, 8000, |e| matches!(e, NetEvent::PreparedSnapshotDone(_)))
            .expect("prepared full snapshot");
        guest.frame_tail.push_back(full);
        guest.disconnect_socket_for_test();
        assert!(wait_event(&guest, 8000, |e| matches!(e, NetEvent::Disconnected(_))).is_some());
        host.broadcast_op(super::tests::op(1, 22.0, 3, 1));
        assert!(matches!(
            wait_event(&guest, 8000, |e| matches!(e, NetEvent::Welcome { .. })),
            Some(NetEvent::Welcome { delta_sync: true, .. })
        ));
        let delta = wait_event(&guest, 8000, |e| matches!(e, NetEvent::DeltaSnapshotDone(_)))
            .expect("delta snapshot");
        guest.frame_tail.push_back(delta);

        let mut wb = sheetcore::Workbook::new_blank();
        let mut peer = sheetcore::sync::Peer::new(2);
        let Some(NetEvent::PreparedSnapshotDone(full)) = guest.frame_tail.pop_front() else {
            panic!("lost the first snapshot on reconnect");
        };
        full.install(&mut wb, Some(&mut peer));
        assert_eq!(wb.sheet(0).value(0, 0), sheetcore::Value::Number(11.0));
        assert_eq!(wb.sheet(0).value(1, 0), sheetcore::Value::Empty);
        peer.cells.clear(); // Delta Welcome resets the replica but keeps the workbook.
        let Some(NetEvent::DeltaSnapshotDone(delta)) = guest.frame_tail.pop_front() else {
            panic!("missing reconnect delta");
        };
        let (keys, _) = delta.install(&mut peer, &mut wb);
        assert_eq!(keys, [(0, 1, 0)]);
        assert_eq!(wb.sheet(0).value(0, 0), sheetcore::Value::Number(11.0));
        assert_eq!(wb.sheet(0).value(1, 0), sheetcore::Value::Number(22.0));

        host.broadcast_ops(vec![super::tests::op(2, 33.0, 4, 1), super::tests::op(3, 44.0, 5, 1)]);
        assert!(wait_event(&guest, 8000, |e| matches!(e, NetEvent::Ops(ops) if ops.len() == 2)).is_some());
    }

    #[test]
    fn fast_snapshot_handoff_preserves_layout_freeze_themes_trailing_sheets_and_baseline_merges() {
        let _env = crate::test_env::TestEnv::new("fast-snapshot-metadata-preservation");
        let (host, port) = host_for_test(1, "Host", "preserve-doc", "pw");

        let mut host_wb = sheetcore::Workbook::new_blank();
        let mut italic = sheetcore::style::CellStyle::default();
        italic.italic = true;
        let italic_id = host_wb.styles.intern(italic);
        host_wb.sheet_mut(0).set_style(0, 0, italic_id);
        host_wb.sheet_mut(0).set(
            0,
            0,
            sheetcore::model::Cell {
                value: sheetcore::model::Value::Number(42.0),
                formula: None,
            },
        );
        let mut host_peer = sheetcore::sync::Peer::new(1);
        host_peer.seed_workbook(&host_wb);
        host.seed_snapshot(
            &host_peer,
            &host_wb,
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
        // 宿主开房后编辑一格 (ts=5) + 拆并原文件合并格 (8,0,9,1) + 新增房间合并格 (2,0,3,1)
        host.broadcast_op(Op {
            sheet: 0,
            row: 0,
            col: 1,
            value: ValueWire::Number(84.0),
            formula: None,
            ts: 5,
            site: 1,
        });
        host.broadcast_merge(0, (8, 0, 9, 1), false);
        host.broadcast_merge(0, (2, 0, 3, 1), true);

        for (idx, seed_mode) in [true, false].into_iter().enumerate() {
            // 模拟加入者本地已打开共享盘原文件：含列宽、行高、冻结、CF、DV、表格、图表、原文件合并格、样式主题/quotePrefix 及尾表
            let mut guest_wb = sheetcore::Workbook::new_blank();
            let mut quoted_style = sheetcore::style::CellStyle::default();
            quoted_style.underline = true;
            let q_id = guest_wb.styles.intern(quoted_style);
            let q_theme = sheetcore::style_theme::XfTheme {
                font: Some(sheetcore::style_theme::ThemeRef { idx: 5, tint: -0.25 }),
                fill: None,
            };
            guest_wb.styles.set_theme(q_id, q_theme);
            guest_wb.styles.set_quote(q_id, true);
            let orig_id0 = guest_wb.sheets[0].identity;
            guest_wb.sheets[0].source_part = Some("xl/worksheets/sheet1.xml".into());
            guest_wb.sheets[0].cols.set(0, 180.0);
            guest_wb.sheets[0].rows.set(0, 32.0);
            guest_wb.sheets[0].freeze = Some((1, 2));
            guest_wb.sheets[0].cf.blocks.push(sheetcore::cf::CfBlock {
                ranges: vec![(0, 0, 20, 0)],
                rules: Vec::new(),
                pivot: false,
            });
            guest_wb.sheets[0].dv.push(sheetcore::dv::DataValidation {
                ranges: vec![(0, 0, 10, 0)],
                kind: sheetcore::dv::DvKind::List,
                op: sheetcore::dv::DvOp::Between,
                f1: "甲,乙,丙".into(),
                f2: String::new(),
                allow_blank: true,
                show_dropdown: true,
                multi_select: false,
                error_style: sheetcore::dv::DvStyle::Stop,
                show_error: true,
                show_prompt: false,
                error_title: String::new(),
                error_msg: String::new(),
                prompt_title: String::new(),
                prompt_msg: String::new(),
            });
            guest_wb.sheets[0].tables.push(sheetcore::table::Table {
                name: "TblSales".into(),
                display: "TblSales".into(),
                range: (0, 0, 4, 2),
                columns: vec!["地区".into(), "销量".into(), "单价".into()],
                column_ids: vec![1, 2, 3],
                header_row: true,
                totals_row: false,
                ..Default::default()
            });
            guest_wb.sheets[0].charts.push(sheetcore::charts::Chart {
                kind: sheetcore::charts::ChartKind::Line,
                title: "趋势图".into(),
                legend: true,
                anchor: (0, 4, 12, 10),
                legend_pos: "r".into(),
                part: "xl/charts/chart1.xml".into(),
                drawing: "xl/drawings/drawing1.xml".into(),
                ..Default::default()
            });
            guest_wb.sheets[0].merge_range(5, 0, 6, 1); // 原文件基础合并格（宿主未动，必须保留）
            guest_wb.sheets[0].merge_range(8, 0, 9, 1); // 原文件基础合并格（宿主已拆并，必须移除）

            let mut tail = sheetcore::model::Sheet::new("Sheet2");
            tail.freeze = Some((2, 0));
            tail.merge_range(1, 1, 2, 2);
            tail.set(
                0,
                0,
                sheetcore::model::Cell {
                    value: sheetcore::model::Value::Number(999.0),
                    formula: None,
                },
            );
            tail.set_style(0, 0, q_id);
            guest_wb.sheets.push(tail);

            let guest_net = join(
                10 + idx as u32,
                format!("Guest{idx}"),
                "preserve-doc".into(),
                &format!("127.0.0.1:{port}"),
                "pw".into(),
            )
            .unwrap();
            if seed_mode {
                guest_net.enable_fast_snapshot_handoff_with_styles(&guest_wb.styles);
            } else {
                guest_net.enable_fast_snapshot_handoff();
            }

            let Some(NetEvent::PreparedSnapshotDone(prepared)) =
                wait_event(&guest_net, 6000, |e| matches!(e, NetEvent::PreparedSnapshotDone(_)))
            else {
                panic!("expected a prepared full snapshot");
            };
            let mut guest_peer = sheetcore::sync::Peer::new(10 + idx as u32);
            prepared.install(&mut guest_wb, Some(&mut guest_peer));

            // 1. 宿主单元格、样式与 ts>1 LWW 水位准确写入
            assert_eq!(guest_wb.sheet(0).value(0, 0), sheetcore::model::Value::Number(42.0));
            assert_eq!(guest_wb.sheet(0).value(0, 1), sheetcore::model::Value::Number(84.0));
            assert!(guest_wb.styles.get(guest_wb.sheet(0).style_of(0, 0)).italic);
            assert!(
                !guest_peer.apply(Op {
                    sheet: 0,
                    row: 0,
                    col: 1,
                    value: ValueWire::Number(1.0),
                    formula: None,
                    ts: 3,
                    site: 99,
                }),
                "ts=3 过期乱序编辑必须被 ts=5 的快照增量格拒绝"
            );
            // 2. 非单元格布局、冻结、CF、DV、表格、图表、source_part、identity 与原样式表主题/quotePrefix 100% 保留
            assert_eq!(guest_wb.sheet(0).identity, orig_id0);
            assert_eq!(guest_wb.sheet(0).source_part.as_deref(), Some("xl/worksheets/sheet1.xml"));
            assert!((guest_wb.sheet(0).cols.pos(1) - 180.0).abs() < 0.05);
            assert!((guest_wb.sheet(0).rows.pos(1) - 32.0).abs() < 0.05);
            assert_eq!(guest_wb.sheet(0).freeze, Some((1, 2)));
            assert_eq!(guest_wb.sheet(0).cf.blocks.len(), 1);
            assert_eq!(guest_wb.sheet(0).dv.len(), 1);
            assert_eq!(guest_wb.sheet(0).tables.len(), 1);
            assert_eq!(guest_wb.sheet(0).charts.len(), 1);
            assert_eq!(guest_wb.styles.theme_of(q_id), q_theme, "StyleTable themes must survive");
            assert!(guest_wb.styles.quote_of(q_id), "StyleTable quotePrefix must survive");
            // 3. 原文件未动合并格保留、宿主拆并的原合并格移除、新增合并格生效
            assert_eq!(guest_wb.sheet(0).merge_at(5, 0), Some((5, 0, 6, 1)));
            assert_eq!(guest_wb.sheet(0).merge_at(8, 0), None);
            assert_eq!(guest_wb.sheet(0).merge_at(2, 0), Some((2, 0, 3, 1)));
            // 4. 快照未触及的尾表旧单元格与旧显式样式被清空，但其自身冻结窗格与基础合并格保留
            assert_eq!(guest_wb.sheet(1).value(0, 0), sheetcore::model::Value::Empty);
            assert_eq!(guest_wb.sheet(1).explicit_style_of(0, 0), None);
            assert_eq!(guest_wb.sheet(1).freeze, Some((2, 0)));
            assert_eq!(guest_wb.sheet(1).merge_at(1, 1), Some((1, 1, 2, 2)));
        }
    }

    #[test]
    fn host_save_cursor_waits_for_coalesced_writes_across_ui_frames() {
        let _env = crate::test_env::TestEnv::new("save-cursor-frame-tail");
        let ctx = eframe::egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        let (net, _) = host_for_test(1, "Host", "queued", "pw");
        app.doc.collab.peer = Some(sheetcore::sync::Peer::new(1));
        app.doc.calc.manual_calc = true;
        let cursor = net.current_watermark_cursor().unwrap();
        net.inject_event_for_test(NetEvent::Cursor(Cursor {
            site: 2, name: "Editor".into(), color: 2, sheet: 0, row: 0, col: 0,
            end_row: None, end_col: None,
        }));
        assert_eq!(net.current_watermark_cursor(), Some(cursor));

        // More than one UI batch. Coalescing must retire every source chunk
        // exactly once, even after the receiver itself has been drained.
        for row in 0..160 {
            net.inject_event_for_test(NetEvent::Ops(vec![
                super::tests::op(row, f64::from(row), u64::from(row) + 2, 2),
            ]));
        }
        for row in 0..2 {
            net.inject_event_for_test(NetEvent::Styles {
                site: 2, snapshot: false,
                items: vec![(0, row, 0, CellStyle { bold: true, ..Default::default() })],
            });
        }
        app.net = Some(net);
        app.poll_net_frame(&ctx);
        let net = app.net.as_mut().unwrap();
        net.frame_tail.extend(net.events.try_iter());
        assert!(!net.frame_tail.is_empty());
        let info = crate::collab_session::doc_save_host_info(Some(net), &app.doc.collab).unwrap();
        assert_eq!(info.0, net.session_id);
        assert!(info.2.is_none());
        net.record_save_checkpoint("old-save".into());
        net.set_base_hash("old-open".into());
        {
            let wm = net.host_watermark.as_ref().unwrap().lock().unwrap();
            assert!(wm.find_checkpoint("old-save").is_none());
            assert!(wm.find_checkpoint("old-open").is_none());
        }
        app.poll_net();
        assert_eq!(app.wb.sheet(0).value(159, 0), sheetcore::Value::Number(159.0));
        assert!(app.wb.styles.get(app.wb.sheet(0).style_of(1, 0)).bold);
        let net = app.net.as_ref().unwrap();
        assert_eq!(net.current_watermark_cursor(), Some(cursor));
        assert_eq!(net.note_save_snapshot(161), Some(cursor));
    }

    #[test]
    fn save_during_pending_guest_style_cannot_skip_it_for_a_late_joiner() {
        let _env = crate::test_env::TestEnv::new("save-cursor-guest-style");
        let (host, port) = host_for_test(1, "Host", "queued", "pw");
        let addr = format!("127.0.0.1:{port}");
        let editor = join(2, "Editor".into(), "queued".into(), &addr, "pw".into()).unwrap();
        assert!(wait_event(&editor, 8000, |e| matches!(e, NetEvent::SnapshotDone)).is_some());
        editor.broadcast_style(0, vec![(7, 3, CellStyle { italic: true, ..Default::default() })]);
        let style = wait_event(&host, 8000, |e| matches!(e, NetEvent::Styles { site: 2, .. }))
            .expect("guest style committed by the host reader");
        // A style does not advance the cell clock. Even a high clock cannot
        // prove the write was present in the workbook captured for the save.
        let old_cursor = host.note_save_snapshot(100);
        assert!(old_cursor.is_none());
        let applying = host.mark_event_applying(&style).unwrap();
        assert!(host.current_watermark_cursor().is_none());
        drop(applying);
        let caught_up = host.current_watermark_cursor().unwrap();
        let receipt = |digest| sheetcore::sync::Biff8SaveReceipt {
            prev_source: None, new_source: [digest; 32], committed_row_ops: Vec::new(),
        };
        let old_hash = hex::encode(receipt(11).new_source);
        // Simulate completion after the UI has caught up. A physical receipt
        // may still be needed for rebasing, but it cannot clear unsaved edits.
        // The compatibility entry point must respect the staged absence too.
        host.notify_saved_receipt(100, old_cursor);
        host.notify_saved_receipt_with_receipts(100, old_cursor, Some(receipt(11)), None);
        assert!(matches!(
            wait_event(&editor, 8000, |e| matches!(e, NetEvent::Saved { .. })),
            Some(NetEvent::Saved { clock: 0, watermark_seq: None, biff8: Some(b), .. }) if b == receipt(11)
        ));
        assert!(host.host_watermark.as_ref().unwrap().lock().unwrap()
            .find_checkpoint(&old_hash).is_none());
        let late = join_with_base(3, "Late".into(), "queued".into(), &addr, "pw".into(), old_hash).unwrap();
        assert!(matches!(
            wait_event(&late, 8000, |e| matches!(e, NetEvent::Welcome { .. })),
            Some(NetEvent::Welcome { delta_sync: false, .. })
        ));
        assert!(wait_event(&late, 8000, |e| matches!(e, NetEvent::Styles { items, .. }
            if items.iter().any(|(si, r, c, s)| (*si, *r, *c) == (0, 7, 3) && s.italic))).is_some());
        let new_cursor = host.note_save_snapshot(100);
        assert_eq!(new_cursor, Some(caught_up));
        host.notify_saved_receipt_with_receipts(100, new_cursor, Some(receipt(22)), None);
        assert_eq!(host.host_watermark.as_ref().unwrap().lock().unwrap()
            .find_checkpoint(&hex::encode(receipt(22).new_source)), new_cursor);
    }

    #[test]
    fn ooxml_revision_requires_explicit_snapshot_and_non_biff8_save() {
        let _env = crate::test_env::TestEnv::new("ooxml-save-revision");
        let (host, port) = host_for_test(1, "Host", "revision", "pw");
        let addr = format!("127.0.0.1:{port}");
        let guest = join(2, "Editor".into(), "revision".into(), &addr, "pw".into()).unwrap();
        assert!(wait_event(&guest, 8000, |e| matches!(e, NetEvent::SnapshotDone)).is_some());
        let next = || wait_event(&guest, 8000, |e| matches!(e, NetEvent::Saved { .. })).unwrap();
        let revision = sheetcore::sync::OoxmlSaveRevision { previous: [11; 32], saved: [22; 32] };
        let digest = hex::encode(revision.saved);
        let cursor = host.note_save_snapshot(1).unwrap();
        host.broadcast_op(super::tests::op(1, 42.0, 2, 1));
        // The newer live edit must not move the revision's saved watermark forward.
        host.notify_saved_receipt_with_digest(1, Some(cursor), None, None, Some(digest), Some(revision));
        assert!(matches!(next(), NetEvent::Saved {
            watermark_seq: Some(seq), ooxml_revision: Some(r), ..
        } if seq == cursor.0 && r == revision));

        // Physical chart metadata still travels without a cursor, but no revision or ACK.
        let charts = sheetcore::sync::OoxmlChartSaveReceipt {
            assigned_parts: Vec::new(), cleared_deleted: Vec::new(),
        };
        host.notify_saved_receipt_with_digest(2, None, None, Some(charts), None, Some(revision));
        assert!(matches!(next(), NetEvent::Saved {
            clock: 0, watermark_seq: None, ooxml_charts: Some(_), ooxml_revision: None, ..
        }));
        let biff = sheetcore::sync::Biff8SaveReceipt {
            prev_source: None, new_source: [33; 32], committed_row_ops: Vec::new(),
        };
        let current = host.note_save_snapshot(2);
        assert!(current.is_some());
        host.notify_saved_receipt_with_digest(2, current, Some(biff), None, None, Some(revision));
        assert!(matches!(next(), NetEvent::Saved { biff8: Some(_), ooxml_revision: None, .. }));
    }

    #[test]
    fn saved_digest_uses_exact_snapshot_cursor_without_rereading_file() {
        let _env = crate::test_env::TestEnv::new("save-checkpoint-digest");
        let (host, _) = host_for_test(1, "Host", "digest-doc", "pw");
        let checkpoint = |hash: &str| {
            lock_unpoison(host.host_watermark.as_ref().unwrap()).find_checkpoint(hash)
        };
        // 无可读文件，检查点只能来自本次写盘回执。写盘期间房间继续推进。
        assert!(lock_unpoison(host.host_file_path.as_ref().unwrap()).is_none());
        let saved = host.note_save_snapshot(1).unwrap();
        let digest = hex::encode(Sha256::digest(b"saved-workbook"));
        host.broadcast_structural(0, &Structural::InsertRows { at: 0, n: 1 }).unwrap();
        host.broadcast_op(super::tests::op(1, 42.0, 2, 1));
        let current = host.current_watermark_cursor().unwrap();
        assert!(current.0 > saved.0 && current.1 > saved.1);
        host.notify_saved_receipt_with_digest(1, Some(saved), None, None, Some(digest.clone()), None);
        assert_eq!(checkpoint(&digest), Some(saved));

        // 快照时游标缺失，即使现在已追平也不能登记。BIFF8 仍以自身回执为准。
        let other = hex::encode(Sha256::digest(b"other-workbook"));
        host.notify_saved_receipt_with_digest(2, None, None, None, Some(other.clone()), None);
        assert_eq!(checkpoint(&other), None);
        let biff = sheetcore::sync::Biff8SaveReceipt {
            prev_source: None, new_source: [22; 32], committed_row_ops: Vec::new(),
        };
        let biff_hash = hex::encode(biff.new_source);
        host.notify_saved_receipt_with_digest(2, Some(current), Some(biff), None, Some(other.clone()), None);
        assert_eq!(checkpoint(&biff_hash), Some(current));
        assert_eq!(checkpoint(&other), None);
    }

    #[test]
    fn late_readback_cannot_replace_a_newer_saved_digest_checkpoint() {
        let _env = crate::test_env::TestEnv::new("save-checkpoint-late-readback");
        let (host, _) = host_for_test(1, "Host", "late-readback-doc", "pw");
        let wm = host.host_watermark.as_ref().unwrap();
        let old = host.note_save_snapshot(1).unwrap();
        host.broadcast_saved_with_cursor(1, Some(old));
        let old_gen = lock_unpoison(wm).readback_gen;
        host.broadcast_op(super::tests::op(1, 42.0, 2, 1));
        let new = host.note_save_snapshot(2).unwrap();
        assert_ne!(new, old);
        let digest = hex::encode(Sha256::digest(b"new-workbook"));
        {
            let mut pending = lock_unpoison(wm);
            pending.record_readback_checkpoint(old_gen, digest.clone(), old.0, old.1);
            assert_eq!(pending.find_checkpoint(&digest), None);
        }
        host.notify_saved_receipt_with_digest(2, Some(new), None, None, Some(digest.clone()), None);
        // 确定性模拟上次异步回读在新文件已落盘后才开始读，避免依赖线程时序。
        let mut wm = lock_unpoison(wm);
        wm.record_readback_checkpoint(old_gen, digest.clone(), old.0, old.1);
        assert_eq!(wm.find_checkpoint(&digest), Some(new));
        let before_reset = wm.readback_gen;
        wm.reset();
        wm.record_readback_checkpoint(before_reset, digest.clone(), new.0, new.1);
        assert_eq!(wm.find_checkpoint(&digest), None);
    }

    #[test]
    fn broadcast_saved_guards_against_inflight_edits_and_supports_snapshot_cursor() {
        let env = crate::test_env::TestEnv::new("save-checkpoint-race-guard");
        let save_path = env.path("shared_budget.xlsx");
        let v1_bytes = b"xlsx-snapshot-v1-bytes";
        std::fs::write(&save_path, v1_bytes).unwrap();
        let v1_hash = hex::encode(Sha256::digest(v1_bytes));

        let (host, port) = host_for_test(1, "Host", "race-doc", "pw");
        let mut wb = sheetcore::Workbook::new_blank();
        wb.path = Some(save_path.clone());
        wb.sheet_mut(0).set(
            0,
            0,
            sheetcore::model::Cell {
                value: sheetcore::model::Value::Number(10.0),
                formula: None,
            },
        );
        let mut host_peer = sheetcore::sync::Peer::new(1);
        host_peer.seed_workbook(&wb);
        host.seed_snapshot(
            &host_peer,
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

        // 1. 模拟未调 note_save_snapshot 时，后台写盘期间（clock=1）发生了并发新编辑（ts=2）：
        //    默认 broadcast_saved(1) 必须拒绝把已推进到 ts=2 的水位错绑到旧 v1 文件哈希上！
        host.broadcast_op(Op {
            sheet: 0,
            row: 4,
            col: 0,
            value: ValueWire::Number(555.0),
            formula: None,
            ts: 2,
            site: 1,
        });
        host.broadcast_saved(1);
        std::thread::sleep(Duration::from_millis(60));
        assert!(
            host.host_watermark
                .as_ref()
                .unwrap()
                .lock()
                .unwrap()
                .find_checkpoint(&v1_hash)
                .is_none(),
            "写盘期间已发生新编辑时，未捕获快照游标的默认 broadcast_saved 不得错绑超前水位"
        );

        // 2. 模拟在拍保存快照时刻（clock=2）先调 note_save_snapshot(2) 锁存精确水位，
        //    随后写盘期间并发发生插行 + 新编辑（ts=3），再完成写盘并调 broadcast_saved_with_cursor：
        //    持 v2 文件入房的同事应命中 delta_sync=true 且完整收到写盘期间的插行与 ts=3 编辑！
        let snap_cursor = host.note_save_snapshot(2);
        assert!(snap_cursor.is_some());
        let v2_bytes = b"xlsx-snapshot-v2-at-clock-2";
        std::fs::write(&save_path, v2_bytes).unwrap();
        let v2_hash = hex::encode(Sha256::digest(v2_bytes));

        let _ = host.broadcast_structural(0, &sheetcore::structural::Structural::InsertRows { at: 0, n: 1 });
        host.broadcast_op(Op {
            sheet: 0,
            row: 9,
            col: 0,
            value: ValueWire::Number(777.0),
            formula: None,
            ts: 3,
            site: 1,
        });
        host.broadcast_saved_with_cursor(2, snap_cursor);

        let wait_cp = std::time::Instant::now() + Duration::from_secs(3);
        while host
            .host_watermark
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .find_checkpoint(&v2_hash)
            .is_none()
        {
            assert!(std::time::Instant::now() < wait_cp, "v2 checkpoint was not recorded");
            std::thread::sleep(Duration::from_millis(5));
        }

        let joiner = join_with_base(
            2,
            "ColleagueV2".into(),
            "race-doc".into(),
            &format!("127.0.0.1:{port}"),
            "pw".into(),
            v2_hash,
        )
        .unwrap();
        let mut saw_delta = false;
        let mut saw_inflight_struct = false;
        let mut saw_inflight_777 = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(6);
        loop {
            let ev = joiner
                .events
                .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .unwrap();
            match ev {
                NetEvent::Welcome { delta_sync, .. } => saw_delta = delta_sync,
                NetEvent::Structural {
                    sheet: 0,
                    op: sheetcore::structural::Structural::InsertRows { at: 0, n: 1 },
                    ..
                } => saw_inflight_struct = true,
                NetEvent::Ops(ops) if ops.iter().any(|o| o.row == 9 && o.value == ValueWire::Number(777.0)) => {
                    saw_inflight_777 = true;
                }
                NetEvent::SnapshotDone => break,
                _ => {}
            }
        }
        assert!(saw_delta && saw_inflight_struct && saw_inflight_777);
    }

    #[test]
    fn cursor_sender_throttles_burst_to_30hz_preserving_edges_and_compact_prepared_fallback_works() {
        let _env = crate::test_env::TestEnv::new("cursor-30hz-throttle-and-fallback");
        let (host, port) = host_for_test(1, "Host", "cursor-doc", "pw");
        let guest = join(
            2,
            "Guest".into(),
            "cursor-doc".into(),
            &format!("127.0.0.1:{port}"),
            "pw".into(),
        )
        .unwrap();
        assert!(wait_event(&guest, 5000, |e| matches!(e, NetEvent::SnapshotDone)).is_some());

        // 1. 模拟 120Hz 高频拖选连发 40 次光标：前缘第 1 帧立即发出，中间帧合并，尾随末帧 row=40 必达！
        for r in 1..=40u32 {
            guest.broadcast_cursor(Cursor {
                site: 2,
                name: "Guest".into(),
                color: 2,
                sheet: 0,
                row: r,
                col: 1,
                end_row: None,
                end_col: None,
            });
        }
        let mut seen_rows = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while seen_rows.last().copied() != Some(40) {
            let ev = host
                .events
                .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .expect("trailing cursor row=40 should arrive");
            if let NetEvent::Cursor(c) = ev
                && c.site == 2
            {
                seen_rows.push(c.row);
            }
        }
        assert_eq!(seen_rows.first().copied(), Some(1), "leading-edge cursor must arrive immediately");
        assert_eq!(seen_rows.last().copied(), Some(40), "trailing-edge final cursor must never be dropped");
        assert!(
            seen_rows.len() <= 5,
            "40 rapid cursor updates should coalesce to <= 5 wire frames, got {seen_rows:?}"
        );

        // 2. 验证 GuestSend / HostOutput 的 write_prepared_opt 对未压缩与预压缩 compact_bin 负载在非 compact 通道（v2 文本与 v3 JSON）下的安全转码防御
        let room = sheetcore::wire::RoomKey::derive_with_iters("fb-pw", b"fb-salt", 4);
        let big_ops: Vec<Op> = (0..64u32)
            .map(|r| Op {
                sheet: 0,
                row: r,
                col: 1,
                value: ValueWire::Text("重复文本用于触发预压缩路径".into()),
                formula: None,
                ts: 10 + r as u64,
                site: 1,
            })
            .collect();
        let ops_msg = Msg::Ops { ops: big_ops };
        let compact_prep_compressed = sheetcore::wire::prepare_compact_payload(
            sheetcore::sync::encode_msg_compact(&ops_msg),
            true,
        );
        assert!(compact_prep_compressed.is_compact_bin());

        let wm_msg = Msg::Watermark { seq: 77, structure_revision: 3, ack_site: 0, ack_ts: 0 };
        let compact_prep = sheetcore::wire::prepare_compact_payload(
            sheetcore::sync::encode_msg_compact(&wm_msg),
            false,
        );
        assert!(compact_prep.is_compact_bin());

        for binary_v3 in [false, true] {
            let (_ack_tx, ack_rx) = channel();
            let mut gs = GuestSend {
                last_cell_ts: 0,
                sess: sheetcore::wire::Session::client_side(&room, b"fb-conn"),
                batch_ops: true,
                sort_permutation: true,
                binary_v3,
                compact_v3: false,
                use_lz4: false,
                use_compact_v8: false,
                scratch: Vec::new(),
                acks: Arc::new(Mutex::new(ack_rx)),
            };
            let mut host_recv = sheetcore::wire::Session::host_side(&room, b"fb-conn");
            let mut wire_buf = Vec::new();
            gs.write_prepared_opt(&mut wire_buf, &compact_prep, true)
                .expect("GuestSend compact prepared fallback must not panic or fail");
            let mut cursor = std::io::Cursor::new(wire_buf);
            let frame = read_wire_frame(&mut cursor, MAX_LINE, binary_v3)
                .unwrap()
                .unwrap();
            let plain = match frame {
                WireFrame::Text(line) => host_recv.open(&line).unwrap(),
                WireFrame::Binary(body) => host_recv.open_binary(&body).unwrap(),
            };
            let decoded: Msg = serde_json::from_str(&plain).unwrap();
            assert!(matches!(
                decoded,
                Msg::Watermark { seq: 77, structure_revision: 3, .. }
            ));

            // 同步验证 HostOutput::write_prepared_opt 对预压缩 compact_bin 的降级转码
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let laddr = listener.local_addr().unwrap();
            let cli_sock = TcpStream::connect(laddr).unwrap();
            let (srv_sock, _) = listener.accept().unwrap();
            let mut ho = HostOutput::new(
                BufWriter::new(srv_sock),
                sheetcore::wire::Session::host_side(&room, b"fb-host"),
            );
            ho.binary_v3 = binary_v3;
            ho.compact_v3 = false;
            ho.write_prepared_opt(&compact_prep_compressed, true)
                .expect("HostOutput compressed compact fallback must not panic or fail");
            drop(ho);
            let mut cli_reader = BufReader::new(cli_sock);
            let mut cli_recv = sheetcore::wire::Session::client_side(&room, b"fb-host");
            let hframe = read_wire_frame(&mut cli_reader, MAX_LINE, binary_v3)
                .unwrap()
                .unwrap();
            let hplain = match hframe {
                WireFrame::Text(line) => cli_recv.open(&line).unwrap(),
                WireFrame::Binary(body) => cli_recv.open_binary(&body).unwrap(),
            };
            let hdecoded: Msg = serde_json::from_str(&hplain).unwrap();
            assert!(matches!(hdecoded, Msg::Ops { ref ops } if ops.len() == 64));
        }
    }

    /// D3 (P1): 水位增量重连（delta_sync == true）必须补发断线期间的批注和行高/列宽等 SheetMetaOp。
    #[test]
    fn v180_d3_watermark_delta_reconnect_replays_offline_sheet_meta() {
        let _env = crate::test_env::TestEnv::new("v180_d3_wm_sheet_meta");
        let (host, port) = host_for_test(1, "Host", "meta-resume-doc", "pw");
        let mut wb = sheetcore::Workbook::new_blank();
        let mut peer = sheetcore::sync::Peer::new(1);
        wb.sheet_mut(0).set(
            0,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Number(1.0),
                formula: None,
            },
        );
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

        let guest = join(
            2,
            "Guest".into(),
            "meta-resume-doc".into(),
            &format!("127.0.0.1:{port}"),
            "pw".into(),
        )
        .unwrap();
        let first_welcome = wait_event(&guest, 5000, |e| matches!(e, NetEvent::Welcome { .. }));
        assert!(matches!(first_welcome, Some(NetEvent::Welcome { delta_sync: false, .. })));
        assert!(wait_event(&guest, 5000, |e| matches!(e, NetEvent::SnapshotDone)).is_some());

        // 断线前先同步一条单元格更新，确认水位已推进
        host.broadcast_op(sheetcore::sync::Op {
            sheet: 0,
            row: 0,
            col: 1,
            value: sheetcore::sync::ValueWire::Number(42.0),
            formula: None,
            ts: 100,
            site: 1,
        });
        assert!(
            wait_event(&guest, 5000, |e| {
                matches!(e, NetEvent::Ops(ops) if ops.iter().any(|o| o.row == 0 && o.col == 1))
            })
            .is_some()
        );

        // 模拟访客短暂断网
        guest.disconnect_socket_for_test();
        assert!(wait_event(&guest, 5000, |e| matches!(e, NetEvent::Disconnected(_))).is_some());

        // 断网期间宿主新增批注并修改列宽、行高
        host.broadcast_sheet_meta(
            0,
            sheetcore::sync::SheetMetaKind::Note {
                row: 2,
                col: 3,
                author: "Host".into(),
                text: Some("断线期间批注".into()),
            },
        );
        host.broadcast_sheet_meta(
            0,
            sheetcore::sync::SheetMetaKind::ColWidths(vec![(3, 165.0)]),
        );
        host.broadcast_sheet_meta(
            0,
            sheetcore::sync::SheetMetaKind::RowHeights(vec![(2, 44.0)]),
        );

        // 访客自动水位增量重连（delta_sync == true）
        let second_welcome = wait_event(&guest, 8000, |e| matches!(e, NetEvent::Welcome { .. }));
        assert!(
            matches!(second_welcome, Some(NetEvent::Welcome { delta_sync: true, .. })),
            "短暂断线重连必须走水位增量同步: {second_welcome:?}"
        );

        let mut got_note = false;
        let mut got_col = false;
        let mut got_row = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(6);
        while !(got_note && got_col && got_row) && std::time::Instant::now() < deadline {
            if let Some(ev) = wait_event(&guest, 300, |_| true) {
                if let NetEvent::SheetMeta { sheet: 0, kind, .. } = ev {
                    match kind {
                        sheetcore::sync::SheetMetaKind::Note {
                            row: 2,
                            col: 3,
                            text: Some(t),
                            ..
                        } if t == "断线期间批注" => got_note = true,
                        sheetcore::sync::SheetMetaKind::ColWidths(items)
                            if items.iter().any(|&(c, w)| c == 3 && (w - 165.0).abs() < 0.5) =>
                        {
                            got_col = true;
                        }
                        sheetcore::sync::SheetMetaKind::RowHeights(items)
                            if items.iter().any(|&(r, h)| r == 2 && (h - 44.0).abs() < 0.5) =>
                        {
                            got_row = true;
                        }
                        _ => {}
                    }
                }
            }
        }
        assert!(got_note, "水位增量重连后必须收到断线期间的批注");
        assert!(got_col, "水位增量重连后必须收到断线期间的列宽修改");
        assert!(got_row, "水位增量重连后必须收到断线期间的行高修改");
    }

    #[test]
    fn unrelated_peer_bad_base64_update_slice_cannot_abort_active_download() {
        let env = crate::test_env::TestEnv::new("net_slice_hijack");
        let part_path = env.path("dl.part");
        let file = std::fs::File::create(&part_path).unwrap();
        let dl_slot = Arc::new(Mutex::new(Some(ActivePeerDownload {
            peer_site: 2,
            manifest: crate::update::SignedManifest {
                version: "99.1".into(),
                exe: "CELLAN.exe".into(),
                size: 16,
                sha256: "0".repeat(64),
                sig: "0".repeat(128),
                notes: String::new(),
            },
            file,
            part_path: part_path.clone(),
            prefix_hash: crate::update::PrefixSha256::new(16),
            written: 0,
            last_pct: 0,
        })));
        let (tx, rx) = channel();
        let (evt_tx, _wake) = EvtTx::new(tx, false);
        // Site 3 sends invalid base64 claiming version "99.1": must NOT abort site 2's download!
        accept_incoming_update_slice(&dl_slot, &evt_tx, 3, "99.1", 0, 16, "!!!bad!!!", &[], false);
        assert!(dl_slot.lock().unwrap().is_some(), "unrelated peer must not abort active download");
        assert!(rx.try_recv().is_err());
        assert!(part_path.exists());
        // Clean up handle before env drops
        dl_slot.lock().unwrap().take();
    }

    #[test]
    fn same_site_reconnect_with_matching_auth_evicts_stale_socket() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let s1_client = TcpStream::connect(addr).unwrap();
        let (s1_srv, _) = listener.accept().unwrap();
        let s2_client = TcpStream::connect(addr).unwrap();
        let (s2_srv, _) = listener.accept().unwrap();
        let s1 = Arc::new(s1_srv);
        let s2 = Arc::new(s2_srv);
        let (ltx1, _lrx1) = std::sync::mpsc::sync_channel(LIVE_FRAME_CHANNEL_CAP);
        let (tx1, _) = LiveSender::new(ltx1, Arc::new(AtomicBool::new(false)));
        let (ltx2, _lrx2) = std::sync::mpsc::sync_channel(LIVE_FRAME_CHANNEL_CAP);
        let (tx2, _) = LiveSender::new(ltx2, Arc::new(AtomicBool::new(false)));

        let mut roster = RoomRoster::new(1, "Host".into());
        let (cid1, _, _, evicted1) = roster.admit(2, "Alice", "secret-token", &s1).unwrap();
        assert!(evicted1.is_none());
        roster.finish_admit(2, cid1, tx1, &s1);

        // Wrong auth for same site must still be rejected
        assert!(roster.admit(2, "Mallory", "wrong-token", &s2).is_err());

        // Same site with matching auth must evict stale socket cleanly
        let (cid2, _, _, evicted2) = roster.admit(2, "Alice", "secret-token", &s2).unwrap();
        assert!(evicted2.is_some());
        assert_ne!(cid1, cid2);
        roster.finish_admit(2, cid2, tx2, &s2);

        // Stale reader thread calling remove_member(2, cid1) must NOT remove the new connection!
        assert!(roster.remove_member(2, cid1).is_none());
        assert!(roster.sender_of(2).is_some());

        // Current connection calling remove_member(2, cid2) removes cleanly
        assert!(roster.remove_member(2, cid2).is_some());
        assert!(roster.sender_of(2).is_none());
        drop((s1_client, s2_client));
    }

    #[test]
    fn comments_phase1_sheet_meta_thread_live_and_watermark_delta_sync() {
        let _env = crate::test_env::TestEnv::new("comments_p1_thread_sync");
        let (host, port) = host_for_test(1, "Host", "thread-sync-doc", "pw");
        let mut wb = sheetcore::Workbook::new_blank();
        let mut peer = sheetcore::sync::Peer::new(1);
        wb.sheet_mut(0).set(
            0,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Number(1.0),
                formula: None,
            },
        );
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

        let guest = join(
            2,
            "Guest".into(),
            "thread-sync-doc".into(),
            &format!("127.0.0.1:{port}"),
            "pw".into(),
        )
        .unwrap();
        assert!(matches!(
            wait_event(&guest, 5000, |e| matches!(e, NetEvent::Welcome { .. })),
            Some(NetEvent::Welcome { delta_sync: false, .. })
        ));
        assert!(wait_event(&guest, 5000, |e| matches!(e, NetEvent::SnapshotDone)).is_some());

        // 1) 在线实时同步 Thread 创建与删除
        let live_tc = sheetcore::notes::ThreadedComment {
            r: 1,
            c: 2,
            resolved: false,
            entries: vec![sheetcore::notes::ThreadEntry {
                id: sheetcore::notes::new_ooxml_guid(),
                author: "Host".into(),
                timestamp: "2026-11-26T08:00:00Z".into(),
                text: "在线线程批注".into(),
            }],
        };
        assert!(host.broadcast_sheet_meta(
            0,
            sheetcore::sync::SheetMetaKind::Thread {
                row: 1,
                col: 2,
                thread: Some(live_tc.clone()),
            },
        ));
        let got_live = wait_event(&guest, 5000, |e| {
            matches!(
                e,
                NetEvent::SheetMeta {
                    sheet: 0,
                    kind: sheetcore::sync::SheetMetaKind::Thread {
                        row: 1,
                        col: 2,
                        thread: Some(tc)
                    },
                    ..
                } if tc == &live_tc
            )
        });
        assert!(got_live.is_some(), "访客必须实时收到 Thread 批注广播");

        assert!(host.broadcast_sheet_meta(
            0,
            sheetcore::sync::SheetMetaKind::Thread {
                row: 1,
                col: 2,
                thread: None,
            },
        ));
        let got_del = wait_event(&guest, 5000, |e| {
            matches!(
                e,
                NetEvent::SheetMeta {
                    sheet: 0,
                    kind: sheetcore::sync::SheetMetaKind::Thread {
                        row: 1,
                        col: 2,
                        thread: None
                    },
                    ..
                }
            )
        });
        assert!(got_del.is_some(), "访客必须实时收到 Thread 删除广播");

        // 2) 短暂断线期间新增线程批注，水位增量重连必须补发
        guest.disconnect_socket_for_test();
        assert!(wait_event(&guest, 5000, |e| matches!(e, NetEvent::Disconnected(_))).is_some());

        let offline_tc = sheetcore::notes::ThreadedComment {
            r: 4,
            c: 1,
            resolved: true,
            entries: vec![sheetcore::notes::ThreadEntry {
                id: sheetcore::notes::new_ooxml_guid(),
                author: "Host".into(),
                timestamp: "2026-11-26T08:10:00Z".into(),
                text: "断线补发线程".into(),
            }],
        };
        assert!(host.broadcast_sheet_meta(
            0,
            sheetcore::sync::SheetMetaKind::Thread {
                row: 4,
                col: 1,
                thread: Some(offline_tc.clone()),
            },
        ));

        let second_welcome = wait_event(&guest, 8000, |e| matches!(e, NetEvent::Welcome { .. }));
        assert!(
            matches!(second_welcome, Some(NetEvent::Welcome { delta_sync: true, .. })),
            "短断线重连应走水位增量同步: {second_welcome:?}"
        );
        let got_replayed = wait_event(&guest, 6000, |e| {
            matches!(
                e,
                NetEvent::SheetMeta {
                    sheet: 0,
                    kind: sheetcore::sync::SheetMetaKind::Thread {
                        row: 4,
                        col: 1,
                        thread: Some(tc)
                    },
                    ..
                } if tc == &offline_tc
            )
        });
        assert!(got_replayed.is_some(), "水位增量重连后必须补发断线期间的 Thread 批注");
    }

    #[test]
    fn phase5_tx_room_tx_legacy_peer_rejected_until_upgrade() {
        let _env = crate::test_env::TestEnv::new("p5-room-tx-legacy");
        let (host, port) = host_for_test(1, "Host", "doc", "test-pw");
        let wb = sheetcore::Workbook::new_blank();
        let peer = sheetcore::sync::Peer::new(host.site);
        host.seed_snapshot(
            &peer,
            &wb,
            Cursor {
                site: host.site,
                name: "Host".into(),
                color: 1,
                sheet: 0,
                row: 0,
                col: 0,
                end_row: None,
                end_col: None,
            },
        );
        // Connect a legacy peer (missing `room_tx` capability).
        let (legacy, welcome) = thread_compat_tests::LegacyPeer::handshake(port, 2, "", 0);
        assert_eq!(welcome["t"], "Welcome");
        assert_eq!(welcome["room_tx"], serde_json::json!(true));

        let patch = Arc::new(RoomTxPatch::DefinedNames(
            sheetcore::tx::DefinedNamesPatch::prepare(
                &wb,
                &sheetcore::tx::DefinedNameIntent::Define {
                    name: "Rate".into(),
                    scope: None,
                    formula: "0.13".into(),
                },
            )
            .expect("prepare DefinedNamesPatch"),
        ));

        // While legacy peer is present, RoomTx must be rejected gracefully.
        host.request_room_tx(7, CellShiftPhase::Forward, patch.clone())
            .unwrap();
        let rejected = wait_event(&host, 5000, |e| {
            matches!(e, NetEvent::StructuralRejected(msg) if msg.contains("旧版本"))
        });
        assert!(rejected.is_some(), "expected legacy-peer rejection for RoomTx");
        host.finish_structure();

        // Once legacy peer leaves, RoomTx succeeds and late legacy joiners are denied.
        drop(legacy);
        assert!(wait_event(&host, 5000, |e| matches!(e, NetEvent::PeerLeft(2))).is_some());

        host.request_room_tx(8, CellShiftPhase::Forward, patch.clone())
            .unwrap();
        let Some(NetEvent::CheckRoomTx { reply, .. }) =
            wait_event(&host, 5000, |e| matches!(e, NetEvent::CheckRoomTx { .. }))
        else {
            panic!("expected CheckRoomTx event");
        };
        reply.send(Ok(patch)).unwrap();
        let committed = wait_event(&host, 5000, |e| {
            matches!(e, NetEvent::RoomTxCommitted { id: 8, .. })
        });
        assert!(committed.is_some(), "expected RoomTxCommitted");

        let (_, refusal) = thread_compat_tests::LegacyPeer::handshake(port, 2, "", 0);
        assert_eq!(refusal["t"], "Denied");
        assert!(refusal["reason"].as_str().unwrap_or("").contains("升级"));
    }

    #[test]
    fn m3c_protocol_gen_n_to_n_interop_is_compatible_without_upgrade_notice() {
        let _env = crate::test_env::TestEnv::new("m3c-proto-n-to-n");
        let (host, port) = host_for_test(1, "Host", "doc", "test-pw");
        let guest = join(
            2,
            "Guest".into(),
            "doc".into(),
            &format!("127.0.0.1:{port}"),
            "test-pw".into(),
        )
        .unwrap();

        let mut saw_upgrade = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            match guest
                .events
                .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
            {
                Ok(NetEvent::ProtocolUpgradeNotice { .. }) => saw_upgrade = true,
                Ok(NetEvent::SnapshotDone) => break,
                Ok(_) => {}
                Err(_) => panic!("timed out waiting for SnapshotDone"),
            }
        }
        assert!(!saw_upgrade, "N <-> N handshake must NOT emit ProtocolUpgradeNotice");
        assert_eq!(
            guest.protocol_negotiation(),
            Some(sheetcore::sync::ProtocolNegotiation::Compatible {
                local_gen: sheetcore::sync::PROTOCOL_GEN_CURRENT,
                peer_gen: sheetcore::sync::PROTOCOL_GEN_CURRENT,
            })
        );
        assert_eq!(guest.protocol_upgrade_notice(), None);
        assert_eq!(
            guest.peer_protocol_gen(),
            Some(sheetcore::sync::PROTOCOL_GEN_CURRENT)
        );
        assert!(wait_event(&host, 5000, |e| matches!(e, NetEvent::PeerJoined(2, ..))).is_some());
        assert_eq!(host.protocol_upgrade_notice(), None);

        // Live edit still roundtrips cleanly.
        guest.broadcast_op(op(3, 42.0, 10, 2));
        assert!(
            wait_event(&host, 5000, |e| {
                matches!(e, NetEvent::Ops(ops) if ops.iter().any(|o| o.row == 3 && o.value == ValueWire::Number(42.0)))
            })
            .is_some()
        );
        guest.shutdown();
        host.shutdown();
    }

    #[test]
    fn m3c_protocol_gen_n_to_n_minus_1_interops_and_surfaces_upgrade_guidance_both_sides() {
        let _env = crate::test_env::TestEnv::new("m3c-proto-n-to-n-1");

        // 1. Gen N (8) Host <-> Gen N-1 (7) Guest: admitted + host gets ProtocolUpgradeNotice + clears when guest leaves.
        let (host, port) = host_for_test(1, "Host", "doc", "test-pw");
        let (mut legacy, welcome) = thread_compat_tests::LegacyPeer::handshake(port, 2, "", 0);
        assert_eq!(welcome["t"], "Welcome");
        assert_eq!(
            welcome["protocol_gen"],
            serde_json::json!(sheetcore::sync::PROTOCOL_GEN_CURRENT)
        );
        assert_eq!(
            welcome["min_protocol_gen"],
            serde_json::json!(sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED)
        );
        let host_notice = wait_event(&host, 5000, |e| {
            matches!(e, NetEvent::ProtocolUpgradeNotice { .. })
        });
        assert!(
            matches!(
                host_notice,
                Some(NetEvent::ProtocolUpgradeNotice {
                    negotiation: sheetcore::sync::ProtocolNegotiation::UpgradeRecommended {
                        local_gen: sheetcore::sync::PROTOCOL_GEN_CURRENT,
                        peer_gen: sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
                        ..
                    },
                    ref message,
                }) if message.contains("过渡版协作协议") && message.contains("升级")
            ),
            "host should emit ProtocolUpgradeNotice for N-1 peer: {host_notice:?}"
        );
        assert!(host.protocol_upgrade_notice().is_some());

        // N-1 guest can still sync ordinary cell edits.
        let edit = op(5, 88.0, 15, 2);
        legacy.send(serde_json::json!({
            "t": "Op", "site": edit.site, "ts": edit.ts, "row": edit.row,
            "col": edit.col, "sheet": edit.sheet, "value": edit.value, "formula": null
        }));
        assert!(
            wait_event(&host, 5000, |e| {
                matches!(e, NetEvent::Ops(ops) if ops.iter().any(|o| o.row == 5))
            })
            .is_some()
        );
        drop(legacy);
        assert!(wait_event(&host, 5000, |e| matches!(e, NetEvent::PeerLeft(2))).is_some());
        assert_eq!(
            host.protocol_upgrade_notice(),
            None,
            "host upgrade notice should clear after the last N-1 peer leaves"
        );
        host.shutdown();

        // 2. Gen N (8) Guest <-> Gen N-1 (7) Host: admitted + guest gets ProtocolUpgradeNotice + v2 text interop.
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let mock_port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut w = BufWriter::new(stream.try_clone().unwrap());
            let mut r = BufReader::new(stream);
            let salt = [3u8; 16];
            let room_salt = [5u8; 16];
            let room_key = sheetcore::wire::RoomKey::derive("pw", &room_salt);
            let challenge = Msg::ChallengeSalt {
                nonce: 901,
                salt: sheetcore::wire::b64_encode(&salt),
                room_salt: sheetcore::wire::b64_encode(&room_salt),
                protocol_gen: sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
                min_protocol_gen: 1,
            };
            write_line(&mut w, &serde_json::to_string(&challenge).unwrap()).unwrap();
            let mut sess = sheetcore::wire::Session::host_side(&room_key, &salt);
            let hello_line = read_line_bounded(&mut r, MAX_PREAUTH_LINE).unwrap().unwrap();
            let hello_plain = sess.open(&hello_line).unwrap();
            let hello: Msg = serde_json::from_str(&hello_plain).unwrap();
            assert!(matches!(
                hello,
                Msg::Hello {
                    protocol_gen: sheetcore::sync::PROTOCOL_GEN_CURRENT,
                    min_protocol_gen: sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
                    ..
                }
            ));
            let welcome = serde_json::json!({
                "t": "Welcome", "site": 2, "doc": "doc", "peers": [[1, "Gen2Host", 1]],
                "protocol_gen": sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED, "min_protocol_gen": 1,
                "delta_sync": false, "clock": 1, "batch_ops": true, "reorder_tx": true,
                "binary_v3": false, "compact_v3": false
            });
            write_line(&mut w, &sess.seal(&welcome.to_string())).unwrap();
            let snap = serde_json::to_string(&Msg::Snapshot { ops: Vec::new() }).unwrap();
            write_line(&mut w, &sess.seal(&snap)).unwrap();
            let _ = read_line_bounded(&mut r, MAX_LINE);
        });

        let guest = join(
            2,
            "Guest".into(),
            "doc".into(),
            &format!("127.0.0.1:{mock_port}"),
            "pw".into(),
        )
        .unwrap();
        let mut saw_notice = None;
        let mut saw_snap = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline && !(saw_notice.is_some() && saw_snap) {
            match guest
                .events
                .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
            {
                Ok(NetEvent::ProtocolUpgradeNotice { negotiation, message }) => {
                    saw_notice = Some((negotiation, message));
                }
                Ok(NetEvent::SnapshotDone) => saw_snap = true,
                Ok(_) => {}
                Err(_) => break,
            }
        }
        assert!(saw_snap, "N <-> N-1 guest should complete snapshot");
        let (neg, msg) = saw_notice.expect("N <-> N-1 guest must emit ProtocolUpgradeNotice");
        assert!(neg.is_upgrade_recommended());
        assert!(msg.contains("宿主") && msg.contains("升级"));
        assert!(guest.protocol_upgrade_notice().is_some());
        guest.shutdown();
        let _ = server.join();
    }

    #[test]
    fn m3c_protocol_gen_rejected_on_initial_join_and_reconnect_both_directions() {
        let _env = crate::test_env::TestEnv::new("m3c-proto-reject-init-reconnect");

        // 1. Gen N (8) Host rejects explicit Gen 1, retired Gen N-2 (6), AND future client requiring min_protocol_gen = N+1.
        let (host, port) = host_for_test(1, "Host", "doc", "test-pw");
        for (site, pgen, pmin, expect_substr) in [
            (2, 1u16, 1u16, "升级客户端"),
            (
                4,
                sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED - 1,
                sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED - 1,
                "升级客户端",
            ),
            (
                3,
                sheetcore::sync::PROTOCOL_GEN_CURRENT + 2,
                sheetcore::sync::PROTOCOL_GEN_CURRENT + 1,
                "升级宿主",
            ),
        ] {
            let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut w = stream.try_clone().unwrap();
            let mut r = BufReader::new(stream);
            let ch_line = read_line_bounded(&mut r, MAX_PREAUTH_LINE).unwrap().unwrap();
            let Msg::ChallengeSalt {
                nonce,
                salt,
                room_salt,
                protocol_gen,
                min_protocol_gen,
            } = serde_json::from_str(&ch_line).unwrap()
            else {
                panic!("expected ChallengeSalt");
            };
            assert_eq!(protocol_gen, sheetcore::sync::PROTOCOL_GEN_CURRENT);
            assert_eq!(min_protocol_gen, sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED);
            let raw_salt = sheetcore::wire::b64_decode(&salt).unwrap();
            let room_raw = sheetcore::wire::b64_decode(&room_salt).unwrap();
            let rk = sheetcore::wire::RoomKey::derive("test-pw", &room_raw);
            let mut sess = sheetcore::wire::Session::client_side(&rk, &raw_salt);
            let hello = serde_json::json!({
                "t": "Hello", "site": site, "name": format!("Peer{site}"), "doc": "doc",
                "proof": rk.proof(nonce), "auth": format!("a{site}"),
                "protocol_gen": pgen, "min_protocol_gen": pmin,
                "reorder_tx": pgen >= 2
            });
            write_line(&mut w, &sess.seal(&hello.to_string())).unwrap();
            let resp_line = read_line_bounded(&mut r, MAX_LINE).unwrap().unwrap();
            let resp_plain = sess.open(&resp_line).unwrap();
            let resp: Msg = serde_json::from_str(&resp_plain).unwrap();
            assert!(
                matches!(resp, Msg::Denied { ref reason } if reason.contains(expect_substr)),
                "host must deny gen={pgen} min={pmin} with `{expect_substr}`, got {resp:?}"
            );
        }
        assert!(
            !host.events.try_iter().any(|e| matches!(e, NetEvent::PeerJoined(..))),
            "rejected incompatible peers must NEVER be admitted"
        );
        host.shutdown();

        // 2. Gen 3 Guest rejects unencrypted Gen 0 Challenge AND future Gen 5 (min=4) ChallengeSalt before PBKDF2.
        for (challenge_json, expect_substr) in [
            (
                serde_json::to_string(&Msg::Challenge { nonce: 11 }).unwrap(),
                "升级宿主",
            ),
            (
                serde_json::to_string(&Msg::ChallengeSalt {
                    nonce: 12,
                    salt: sheetcore::wire::b64_encode(&[1u8; 16]),
                    room_salt: sheetcore::wire::b64_encode(&[2u8; 16]),
                    protocol_gen: sheetcore::sync::PROTOCOL_GEN_CURRENT + 2,
                    min_protocol_gen: sheetcore::sync::PROTOCOL_GEN_CURRENT + 1,
                })
                .unwrap(),
                "升级客户端",
            ),
        ] {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let p = listener.local_addr().unwrap().port();
            let srv = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let _ = write_line(&mut stream, &challenge_json);
                std::thread::sleep(Duration::from_millis(120));
            });
            let guest = join(
                2,
                "Guest".into(),
                "doc".into(),
                &format!("127.0.0.1:{p}"),
                "pw".into(),
            )
            .unwrap();
            let ev = wait_event(&guest, 5000, |e| matches!(e, NetEvent::Denied(_)));
            assert!(
                matches!(ev, Some(NetEvent::Denied(ref r)) if r.contains(expect_substr)),
                "guest must reject incompatible challenge with `{expect_substr}`, got {ev:?}"
            );
            assert!(
                guest.protocol_negotiation().is_some_and(|n| n.is_rejected()),
                "protocol_negotiation must record RejectedTooOld"
            );
            guest.shutdown();
            let _ = srv.join();
        }

        // 3. Reconnect path: Guest joins valid Gen 3 host, disconnects, then reconnects to the same address
        //    after host restarts on incompatible Gen 5 (min=4) -> guest cleanly emits Denied and stops reconnecting.
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let reconn_port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            // Connection #1: valid Gen 3 handshake + empty snapshot, then drop connection to force reconnect.
            {
                let (stream, _) = listener.accept().unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut w = BufWriter::new(stream.try_clone().unwrap());
                let mut r = BufReader::new(stream);
                let salt = [4u8; 16];
                let room_salt = [6u8; 16];
                let rk = sheetcore::wire::RoomKey::derive("pw", &room_salt);
                let ch = Msg::ChallengeSalt {
                    nonce: 100,
                    salt: sheetcore::wire::b64_encode(&salt),
                    room_salt: sheetcore::wire::b64_encode(&room_salt),
                    protocol_gen: sheetcore::sync::PROTOCOL_GEN_CURRENT,
                    min_protocol_gen: sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
                };
                write_line(&mut w, &serde_json::to_string(&ch).unwrap()).unwrap();
                let mut sess = sheetcore::wire::Session::host_side(&rk, &salt);
                let hello_line = read_line_bounded(&mut r, MAX_PREAUTH_LINE).unwrap().unwrap();
                let _ = sess.open(&hello_line).unwrap();
                let welcome = Msg::Welcome {
                    site: 2,
                    doc: "doc".into(),
                    peers: vec![(1, "Host".into(), 1)],
                    protocol_gen: sheetcore::sync::PROTOCOL_GEN_CURRENT,
                    min_protocol_gen: sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
                    delta_sync: false,
                    clock: 1,
                    batch_ops: true,
                    cell_shifts: true,
                    room_tx: true,
                    full_tx_overlay: true,
                    conditional_paste: true,
                    reorder_tx: true,
                    table_image_sync: true,
                    pivot_sync: true,
                    validation_sync: true,
                    table_filter_sync: true,
                    sort_permutation: true,
                    structural_ack: true,
                    thread_changes: true,
                    palette_styles: true,
                    room_id: "reconn-room".into(),
                    watermark: 1,
                    structure_revision: 0,
                    binary_v3: false,
                    compact_v3: false,
                    acked_op_ts: 0,
                };
                write_line(&mut w, &sess.seal(&serde_json::to_string(&welcome).unwrap())).unwrap();
                let snap = serde_json::to_string(&Msg::Snapshot { ops: Vec::new() }).unwrap();
                write_line(&mut w, &sess.seal(&snap)).unwrap();
                // Wait briefly for guest to finish reading SnapshotDone, then sever connection.
                std::thread::sleep(Duration::from_millis(120));
            }
            // Connection #2 (reconnect): restarted host now requires min_protocol_gen = 4.
            {
                let (mut stream, _) = listener.accept().unwrap();
                let ch = Msg::ChallengeSalt {
                    nonce: 200,
                    salt: sheetcore::wire::b64_encode(&[8u8; 16]),
                    room_salt: sheetcore::wire::b64_encode(&[9u8; 16]),
                    protocol_gen: sheetcore::sync::PROTOCOL_GEN_CURRENT + 2,
                    min_protocol_gen: sheetcore::sync::PROTOCOL_GEN_CURRENT + 1,
                };
                let _ = write_line(&mut stream, &serde_json::to_string(&ch).unwrap());
                std::thread::sleep(Duration::from_millis(150));
            }
        });

        let guest = join(
            2,
            "Guest".into(),
            "doc".into(),
            &format!("127.0.0.1:{reconn_port}"),
            "pw".into(),
        )
        .unwrap();
        assert!(wait_event(&guest, 5000, |e| matches!(e, NetEvent::SnapshotDone)).is_some());
        assert!(wait_event(&guest, 5000, |e| matches!(e, NetEvent::Disconnected(_))).is_some());
        let reconn_denied = wait_event(&guest, 6000, |e| matches!(e, NetEvent::Denied(_)));
        let expected_gen_label = format!("第 {} 代", sheetcore::sync::PROTOCOL_GEN_CURRENT + 1);
        assert!(
            matches!(reconn_denied, Some(NetEvent::Denied(ref r)) if r.contains("升级客户端") && r.contains(&expected_gen_label)),
            "reconnect to incompatible host must emit Denied with upgrade guidance, got {reconn_denied:?}"
        );
        assert!(guest.protocol_negotiation().is_some_and(|n| n.is_rejected()));
        guest.shutdown();
        let _ = server.join();
    }

    #[test]
    fn host_graceful_shutdown_withdraws_before_host_closing_and_stops_client_backoff() {
        let env = crate::test_env::TestEnv::new("host-graceful-closing");
        let shared_file = env.path("shared_graceful.xlsx");
        std::fs::write(&shared_file, b"xlsx").unwrap();

        let (host, port) = host_for_test(1, "Host", "graceful", "pw");
        let host_sess = host.session_id.clone();
        let addr = format!("127.0.0.1:{port}");
        assert!(crate::session_lock::claim_election_for(&shared_file, &host_sess));
        crate::session_lock::write_session_full(
            &shared_file,
            &addr,
            std::slice::from_ref(&addr),
            "Host",
            &host_sess,
            host.started_ms,
            "",
            Some(1),
        )
        .unwrap();

        let guest = join(2, "Guest".into(), "graceful".into(), &addr, "pw".into()).unwrap();
        assert!(wait_event(&guest, 5000, |e| matches!(e, NetEvent::SnapshotDone)).is_some());
        assert!(wait_event(&host, 5000, |e| matches!(e, NetEvent::PeerJoined(2, ..))).is_some());

        // Enqueue a final cell edit right before graceful close and withdraw .elect/.lock in the hook.
        host.broadcast_op(Op {
            sheet: 0,
            row: 3,
            col: 4,
            value: sheetcore::sync::ValueWire::Text("final_edit".into()),
            formula: None,
            ts: 42,
            site: 1,
        });
        let outcome = host.shutdown_after_flush_with_hook(
            Duration::from_secs(2),
            0,
            1,
            || crate::session_lock::withdraw_host_session(&shared_file, &host_sess),
        );
        assert_eq!(outcome, crate::collab_outbox::DeliveryFlushOutcome::Delivered);

        // Listener must already be released synchronously when shutdown returns: rebinding same port must succeed.
        let replacement = TcpListener::bind(("127.0.0.1", port))
            .expect("host listener must be closed before shutdown() returns");
        replacement.set_nonblocking(true).unwrap();

        // Guest must receive final_edit first, then HostClosing with matching site+session,
        // and at that exact moment .lock/.elect are ALREADY withdrawn on disk.
        let mut saw_final_op = false;
        let mut saw_host_closing = None;
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while saw_host_closing.is_none() && std::time::Instant::now() < deadline {
            match guest.events.recv_timeout(Duration::from_millis(50)) {
                Ok(NetEvent::Ops(ops)) => {
                    if ops.iter().any(|o| o.row == 3 && o.col == 4 && o.ts == 42) {
                        saw_final_op = true;
                    }
                }
                Ok(NetEvent::HostClosing { site, session }) => {
                    assert!(
                        crate::session_lock::read(&shared_file).is_none(),
                        ".lock must already be withdrawn before guest receives HostClosing"
                    );
                    assert!(
                        !crate::session_lock::elect_path(&shared_file).exists(),
                        ".elect must already be withdrawn before guest receives HostClosing"
                    );
                    saw_host_closing = Some((site, session));
                }
                Ok(NetEvent::Disconnected(msg)) => {
                    panic!("graceful host close must emit HostClosing instead of Disconnected({msg})");
                }
                Ok(_) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        assert!(saw_final_op, "pending op before graceful close must arrive before HostClosing");
        assert_eq!(saw_host_closing, Some((1, host_sess)));
        assert!(!guest.is_live(), "guest must immediately be non-live after HostClosing");

        // Ensure guest does NOT emit a duplicate Disconnected nor attempt backoff reconnect to the closed port!
        let quiet_until = std::time::Instant::now() + Duration::from_millis(1300);
        while std::time::Instant::now() < quiet_until {
            if let Ok(ev) = guest.events.try_recv() {
                assert!(
                    !matches!(ev, NetEvent::Disconnected(_) | NetEvent::Connected),
                    "guest must not reconnect or emit duplicate Disconnected after HostClosing: {ev:?}"
                );
            }
            match replacement.accept() {
                Ok(_) => panic!("guest must stop backoff reconnecting to closed host after HostClosing"),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => panic!("unexpected accept error: {e}"),
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        guest.shutdown();
    }

    #[test]
    fn unknown_control_frame_in_json_and_compact_v3_is_ignored_without_disconnect() {
        let _env = crate::test_env::TestEnv::new("unknown-host-closing-compat");
        for use_compact in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = std::thread::spawn(move || {
                let (stream, _) = listener.accept().unwrap();
                let _ = stream.set_nodelay(true);
                stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut w = stream.try_clone().unwrap();
                let mut r = BufReader::new(stream);
                let salt = [0x33u8; 16];
                let room_salt = [0x44u8; 16];
                let rk = sheetcore::wire::RoomKey::derive("pw", &room_salt);
                let ch = Msg::ChallengeSalt {
                    nonce: 99,
                    salt: sheetcore::wire::b64_encode(&salt),
                    room_salt: sheetcore::wire::b64_encode(&room_salt),
                    protocol_gen: sheetcore::sync::PROTOCOL_GEN_CURRENT,
                    min_protocol_gen: sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
                };
                write_line(&mut w, &serde_json::to_string(&ch).unwrap()).unwrap();
                let mut hs = sheetcore::wire::Session::host_side(&rk, &salt);
                let hello_line = read_line_bounded(&mut r, MAX_LINE).unwrap().unwrap();
                let _ = hs.open(&hello_line).unwrap();
                let welcome = Msg::Welcome {
                    site: 2,
                    doc: "doc".into(),
                    peers: vec![(1, "Host".into(), 1), (2, "Guest".into(), 2)],
                    protocol_gen: sheetcore::sync::PROTOCOL_GEN_CURRENT,
                    min_protocol_gen: sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
                    delta_sync: false,
                    batch_ops: true,
                    cell_shifts: true,
                    sort_permutation: true,
                    structural_ack: true,
                    thread_changes: true,
                    clock: 1,
                    palette_styles: true,
                    room_id: "sess-compat".into(),
                    watermark: 1,
                    structure_revision: 0,
                    binary_v3: use_compact,
                    compact_v3: use_compact,
                    acked_op_ts: 0,
                    room_tx: true,
                    full_tx_overlay: true,
                    conditional_paste: true,
                    reorder_tx: true,
                    table_image_sync: true,
                    pivot_sync: true,
                    validation_sync: true,
                    table_filter_sync: true,
                };
                write_line(&mut w, &hs.seal(&serde_json::to_string(&welcome).unwrap())).unwrap();
                let snap = Msg::SnapshotChunk { ops: Vec::new(), last: true };
                let unknown_json = r#"{"t":"FutureHostSignalV99","site":1,"session":"sess-compat"}"#;
                let follow_op = Msg::Op(Op {
                    sheet: 0,
                    row: 1,
                    col: 2,
                    value: sheetcore::sync::ValueWire::Number(77.0),
                    formula: None,
                    ts: 5,
                    site: 1,
                });
                let closing = Msg::HostClosing {
                    site: 1,
                    session: "sess-compat".into(),
                };
                if use_compact {
                    let mut buf = Vec::new();
                    hs.seal_compact_binary_into(&sheetcore::sync::encode_msg_compact(&snap), true, &mut buf);
                    write_binary_frame(&mut w, &buf).unwrap();
                    let mut raw_unknown = vec![0u8]; // COMPACT_TAG_JSON
                    raw_unknown.extend_from_slice(unknown_json.as_bytes());
                    hs.seal_compact_binary_into(&raw_unknown, true, &mut buf);
                    write_binary_frame(&mut w, &buf).unwrap();
                    hs.seal_compact_binary_into(&sheetcore::sync::encode_msg_compact(&follow_op), true, &mut buf);
                    write_binary_frame(&mut w, &buf).unwrap();
                    hs.seal_compact_binary_into(&sheetcore::sync::encode_msg_compact(&closing), true, &mut buf);
                    write_binary_frame(&mut w, &buf).unwrap();
                } else {
                    write_line(&mut w, &hs.seal(&serde_json::to_string(&snap).unwrap())).unwrap();
                    write_line(&mut w, &hs.seal(unknown_json)).unwrap();
                    write_line(&mut w, &hs.seal(&serde_json::to_string(&follow_op).unwrap())).unwrap();
                    write_line(&mut w, &hs.seal(&serde_json::to_string(&closing).unwrap())).unwrap();
                }
                let _ = w.flush();
                std::thread::sleep(Duration::from_millis(200));
            });

            let guest = join(2, "Guest".into(), "doc".into(), &format!("127.0.0.1:{port}"), "pw".into()).unwrap();
            let mut saw_op = false;
            let mut saw_closing = false;
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !(saw_op && saw_closing) && std::time::Instant::now() < deadline {
                match guest.events.recv_timeout(Duration::from_millis(50)) {
                    Ok(NetEvent::Ops(ops)) if ops.iter().any(|o| o.row == 1 && o.col == 2) => saw_op = true,
                    Ok(NetEvent::HostClosing { site: 1, session }) if session == "sess-compat" => {
                        saw_closing = true;
                    }
                    Ok(NetEvent::Disconnected(m)) => {
                        panic!("unknown frame (use_compact={use_compact}) caused unexpected disconnect: {m}");
                    }
                    Ok(_) => {}
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            assert!(saw_op, "client must keep receiving ops after unknown frame (use_compact={use_compact})");
            assert!(saw_closing, "client must receive HostClosing (use_compact={use_compact})");
            guest.shutdown();
            let _ = server.join();
        }
    }

    #[test]
    fn concurrent_multi_net_instances_auto_port_and_isolated_shutdown() {
        let _env = crate::test_env::TestEnv::new("concurrent-multi-net");
        // Ensure SC_NET_PORT is not pinning the port so host_auto_with_session exercises 7878..=7898 auto-increment.
        let host_a = host_auto_with_session(
            1,
            "HostA".into(),
            "DocA".into(),
            "pw-a".into(),
            "sess-multi-a".into(),
            1000,
        )
        .expect("start host A via host_auto_with_session");
        let host_b = host_auto_with_session(
            1,
            "HostB".into(),
            "DocB".into(),
            "pw-b".into(),
            "sess-multi-b".into(),
            1001,
        )
        .expect("start host B via host_auto_with_session");
        assert_ne!(host_a.port, host_b.port, "two same-process hosts must auto-increment onto distinct ports");
        assert_ne!(host_a.handle_id, host_b.handle_id);

        let guest_a = join(
            2,
            "GuestA".into(),
            "DocA".into(),
            &format!("127.0.0.1:{}", host_a.port),
            "pw-a".into(),
        )
        .unwrap();
        let guest_b = join(
            3,
            "GuestB".into(),
            "DocB".into(),
            &format!("127.0.0.1:{}", host_b.port),
            "pw-b".into(),
        )
        .unwrap();
        assert!(wait_event(&guest_a, 5000, |e| matches!(e, NetEvent::SnapshotDone)).is_some());
        assert!(wait_event(&guest_b, 5000, |e| matches!(e, NetEvent::SnapshotDone)).is_some());

        // Independent cell traffic & notify_saved_receipt with zero cross-talk.
        host_a.broadcast_op(Op {
            sheet: 0,
            row: 0,
            col: 0,
            value: sheetcore::sync::ValueWire::Text("only-a".into()),
            formula: None,
            ts: 10,
            site: 1,
        });
        host_b.broadcast_op(Op {
            sheet: 0,
            row: 0,
            col: 1,
            value: sheetcore::sync::ValueWire::Text("only-b".into()),
            formula: None,
            ts: 11,
            site: 1,
        });
        host_a.notify_saved_receipt(10, None);
        assert!(wait_event(&guest_a, 3000, |e| matches!(e, NetEvent::Saved { clock: 10, .. })).is_some());
        assert!(
            wait_event(&guest_b, 3000, |e| matches!(e, NetEvent::Ops(ops) if ops.iter().any(|o| o.col == 1)))
                .is_some()
        );
        assert!(
            !guest_b.events.try_iter().any(|e| matches!(e, NetEvent::Saved { .. })),
            "host_a Saved receipt must never leak to guest_b"
        );

        // Shutting down host_a gracefully must NOT disturb host_b <-> guest_b.
        host_a.shutdown_graceful();
        assert!(
            wait_event(&guest_a, 3000, |e| matches!(
                e,
                NetEvent::HostClosing { site: 1, session } if session == "sess-multi-a"
            ))
            .is_some()
        );
        assert!(!guest_a.is_live());
        assert!(host_b.is_live());
        assert!(guest_b.is_live());

        // Room B stays fully interactive after Room A shuts down.
        guest_b.broadcast_op(Op {
            sheet: 0,
            row: 2,
            col: 2,
            value: sheetcore::sync::ValueWire::Number(123.0),
            formula: None,
            ts: 20,
            site: 3,
        });
        assert!(
            wait_event(&host_b, 3000, |e| matches!(e, NetEvent::Ops(ops) if ops.iter().any(|o| o.row == 2 && o.col == 2)))
                .is_some()
        );

        // Clean teardown of remaining instances.
        host_b.shutdown_graceful();
        assert!(
            wait_event(&guest_b, 3000, |e| matches!(
                e,
                NetEvent::HostClosing { site: 1, session } if session == "sess-multi-b"
            ))
            .is_some()
        );
        guest_a.shutdown();
        guest_b.shutdown();
    }

    #[test]
    fn live_sender_bounded_overflow_disconnects_slow_peer_without_blocking() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let mut client = TcpStream::connect(addr).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let (server_raw, _) = listener.accept().unwrap();
        let server = Arc::new(server_raw);

        let (ltx, _lrx) = std::sync::mpsc::sync_channel(2);
        let (sender, _) = LiveSender::with_stream(
            ltx,
            Arc::new(AtomicBool::new(false)),
            Some(Arc::clone(&server)),
        );
        assert!(sender.send("frame-1".into()).is_ok());
        assert!(sender.send("frame-2".into()).is_ok());
        // Third frame overflows bounded queue immediately without blocking and shuts down the peer socket.
        assert!(sender.send("frame-3".into()).is_err());
        assert!(sender.overflowed.load(Ordering::Acquire));
        let mut buf = [0u8; 8];
        let n = std::io::Read::read(&mut client, &mut buf).unwrap_or(0);
        assert_eq!(n, 0, "overflowed peer socket must receive EOF/shutdown");
    }

    #[test]
    fn cursor_send_throttle_reuses_worker_across_bursts_and_delivers_trailing_position() {
        let throttle = CursorSendThrottle::default();
        let (cmd_tx, cmd_rx) = channel();
        let alive = Arc::new(AtomicBool::new(true));
        let mk = |row| Cursor {
            site: 2,
            name: "Peer".into(),
            color: 1,
            sheet: 0,
            row,
            col: 0,
            end_row: None,
            end_col: None,
        };

        // Burst 1: leading edge sends row=1 immediately, trailing coalesces 2..=5 into row=5.
        throttle.send_throttled(mk(1), &cmd_tx, &alive);
        for r in 2..=5 {
            throttle.send_throttled(mk(r), &cmd_tx, &alive);
        }
        assert!(matches!(
            cmd_rx.recv_timeout(Duration::from_millis(50)),
            Ok(Cmd::BroadcastMsg(Msg::CursorMsg(c))) if c.row == 1
        ));
        assert!(matches!(
            cmd_rx.recv_timeout(Duration::from_millis(300)),
            Ok(Cmd::BroadcastMsg(Msg::CursorMsg(c))) if c.row == 5
        ));
        assert_eq!(throttle.spawns.load(Ordering::Relaxed), 1);

        // Wait past throttle window, then run Burst 2: worker must be reused without spawning again.
        std::thread::sleep(CURSOR_SEND_THROTTLE + Duration::from_millis(15));
        throttle.send_throttled(mk(10), &cmd_tx, &alive);
        throttle.send_throttled(mk(11), &cmd_tx, &alive);
        throttle.send_throttled(mk(12), &cmd_tx, &alive);
        assert!(matches!(
            cmd_rx.recv_timeout(Duration::from_millis(50)),
            Ok(Cmd::BroadcastMsg(Msg::CursorMsg(c))) if c.row == 10
        ));
        assert!(matches!(
            cmd_rx.recv_timeout(Duration::from_millis(300)),
            Ok(Cmd::BroadcastMsg(Msg::CursorMsg(c))) if c.row == 12
        ));
        assert_eq!(
            throttle.spawns.load(Ordering::Relaxed),
            1,
            "second burst within idle TTL must reuse the single parked worker thread"
        );
        throttle.shutdown();
    }

    #[test]
    fn host_watermark_merges_and_sheet_meta_are_bounded_and_advance_floor_seq() {
        let mut wm = HostWatermark::default();
        for i in 0..(MAX_WATERMARK_META_LOG + 25) as u32 {
            wm.record_merge(0, (i, 0, i, 1), true);
        }
        assert_eq!(wm.merges.len(), MAX_WATERMARK_META_LOG);
        let first_merge_seq = wm.merges.front().unwrap().0;
        assert!(wm.meta_floor_seq >= first_merge_seq - 1);
        assert_eq!(
            deque_partition_point(&wm.merges, |(s, ..)| *s <= first_merge_seq),
            1
        );

        for i in 0..(MAX_WATERMARK_META_LOG + 10) as u32 {
            wm.record_sheet_meta(0, sheetcore::sync::SheetMetaKind::RowHeights(vec![(i, 20.0)]));
        }
        assert_eq!(wm.sheet_meta.len(), MAX_WATERMARK_META_LOG);
        let first_meta_seq = wm.sheet_meta.front().unwrap().0;
        assert!(wm.meta_floor_seq >= first_meta_seq - 1);
    }

    #[test]
    fn host_meta_log_vecdeque_bounds_fifo_at_max_watermark_meta_log() {
        let mut log = HostMetaLog::new();
        for i in 0..(MAX_WATERMARK_META_LOG as u32 + 37) {
            push_bounded_meta_log(
                &mut log,
                0,
                sheetcore::sync::SheetMetaKind::RowHeights(vec![(i, 18.0)]),
            );
        }
        assert_eq!(log.len(), MAX_WATERMARK_META_LOG);
        assert!(matches!(
            log.front(),
            Some((0, sheetcore::sync::SheetMetaKind::RowHeights(v))) if v == &[(37, 18.0)]
        ));
        assert!(matches!(
            log.back(),
            Some((0, sheetcore::sync::SheetMetaKind::RowHeights(v)))
                if v == &[(MAX_WATERMARK_META_LOG as u32 + 36, 18.0)]
        ));
    }

    #[test]
    fn delta_merges_compacts_toggles_and_caps_distinct_rects() {
        let mut dm = DeltaMergeLog::new();
        // Repeated toggles on the same rect compact down to the single latest state without eviction.
        for i in 0..32u32 {
            dm.push_back((0, 0, 0, 1, 1, i % 2 == 0));
        }
        let evicted_toggles = compact_and_cap_delta_merges_with_limit(&mut dm, 8);
        assert!(!evicted_toggles, "redundant toggles on the same rect must compact without evicting");
        assert_eq!(dm.len(), 1);
        assert_eq!(dm.back(), Some(&(0, 0, 0, 1, 1, false)));

        // Distinct rects beyond the cap evict oldest entries from the front and signal eviction.
        for r in 1..=12u32 {
            dm.push_back((0, r, 0, r, 1, true));
        }
        let evicted_distinct = compact_and_cap_delta_merges_with_limit(&mut dm, 8);
        assert!(evicted_distinct, "distinct rects exceeding cap must evict oldest entries");
        assert_eq!(dm.len(), 8);
        assert_eq!(dm.front(), Some(&(0, 5, 0, 5, 1, true)));
        assert_eq!(dm.back(), Some(&(0, 12, 0, 12, 1, true)));

        // Hysteresis in push_bounded_delta_merge amortizes compaction across DELTA_MERGE_COMPACT_SLACK pushes.
        let mut hys = DeltaMergeLog::new();
        let high_water = MAX_WATERMARK_META_LOG + DELTA_MERGE_COMPACT_SLACK;
        for r in 0..(high_water as u32) {
            assert!(
                !push_bounded_delta_merge(&mut hys, (0, r, 0, r, 1, true)),
                "must not compact before exceeding high-water mark"
            );
        }
        assert_eq!(hys.len(), high_water);
        assert!(
            push_bounded_delta_merge(&mut hys, (0, high_water as u32, 0, high_water as u32, 1, true)),
            "crossing high-water mark must compact down to MAX_WATERMARK_META_LOG and signal eviction"
        );
        assert_eq!(hys.len(), MAX_WATERMARK_META_LOG);
        assert_eq!(
            hys.front(),
            Some(&(0, (DELTA_MERGE_COMPACT_SLACK + 1) as u32, 0, (DELTA_MERGE_COMPACT_SLACK + 1) as u32, 1, true))
        );
        assert_eq!(
            hys.back(),
            Some(&(0, high_water as u32, 0, high_water as u32, 1, true))
        );
    }

    #[test]
    fn host_struct_history_bounds_retained_window_with_monotonic_revision() {
        let mut hist = HostStructHistory::default();
        for i in 0..25u32 {
            hist.push_with_cap(
                (0, sheetcore::structural::Structural::InsertRows { at: i, n: 1 }),
                10,
            );
        }
        assert_eq!(hist.len(), 25, "cumulative structure_revision must stay strictly monotonic");
        assert_eq!(hist.retained_len(), 10);
        assert_eq!(hist.base_rev(), 15);
        assert!(hist.since_iter(14).is_none(), "revision predating base_rev must degrade cleanly");
        assert_eq!(hist.since_vec(15).unwrap().len(), 10);
        assert_eq!(hist.since_vec(22).unwrap().len(), 3);
        assert!(hist.since_vec(25).unwrap().is_empty());
        assert!(hist.since_iter(26).is_none());
    }

    #[test]
    fn host_state_and_delta_ops_share_cow_grid_when_seeded_without_overlay() {
        let _env = crate::test_env::TestEnv::new("host-state-delta-share");
        let (host, _) = host_for_test(1, "Host", "Doc", "pw");
        let wb = sheetcore::Workbook::new_blank();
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
        host.broadcast_ops(vec![Op {
            sheet: 0,
            row: 0,
            col: 0,
            value: sheetcore::sync::ValueWire::Number(42.0),
            formula: None,
            ts: 2,
            site: 1,
        }]);
        let st = lock_unpoison(host.state.as_ref().unwrap());
        let dt = lock_unpoison(host.delta_ops.as_ref().unwrap());
        assert!(
            Arc::ptr_eq(&st, &dt),
            "host state and delta_ops must share one CoW Grid<Op> when seeded with empty overlay"
        );
        assert_eq!(st.get(&(0, 0, 0)).map(|o| &o.value), Some(&sheetcore::sync::ValueWire::Number(42.0)));
    }

    #[test]
    fn host_audit_sync_sender_deduplicates_coalesces_and_preserves_wire_parity() {
        use std::sync::atomic::AtomicBool;
        use std::sync::Condvar;

        let _env = crate::test_env::TestEnv::new("host-audit-sync-sender");
        let kp = sheetcore::audit::generate_keypair().unwrap();
        let author = sheetcore::audit::AuditAuthor {
            display_name: "Host".into(),
            os_user: "tester".into(),
            machine: "box".into(),
            pubkey_hex: kp.pubkey_hex.clone(),
        };

        let mut wb = sheetcore::Workbook::new_blank();
        wb.sheets[0].set(
            0,
            0,
            sheetcore::model::Cell {
                value: sheetcore::model::Value::Number(10.0),
                formula: None,
            },
        );
        let mut log = sheetcore::audit::AuditLog::enable(&wb, author.clone(), &kp, 1_700_000_000_000)
            .unwrap();
        let log1 = Arc::new(log.clone());
        let expected_b64_1 = log1.encode_base64().unwrap();

        let mut logs = vec![Arc::clone(&log1)];
        for seq in 2..=4u64 {
            wb.sheets[0].set(
                0,
                0,
                sheetcore::model::Cell {
                    value: sheetcore::model::Value::Number(seq as f64 * 10.0),
                    formula: None,
                },
            );
            let delta = sheetcore::audit::PendingAuditDelta::default();
            log.append_commit(
                &wb,
                author.clone(),
                &kp,
                "autosave",
                &delta,
                &[],
                None,
                1_700_000_000_000 + seq * 1000,
            )
            .unwrap();
            logs.push(Arc::new(log.clone()));
        }
        let expected_b64_4 = logs[3].encode_base64().unwrap();

        // 1. Unit-test AuditSyncSender: deduplication, burst coalescing, single worker reuse, exact wire JSON.
        let sender = AuditSyncSender::default();
        let (cmd_tx, cmd_rx) = channel();
        let alive = Arc::new(AtomicBool::new(true));
        let slot: Arc<Mutex<Option<HostAuditSyncEntry>>> = Arc::new(Mutex::new(None));

        let gate = Arc::new((Mutex::new((false, false)), Condvar::new()));
        let gate_cb = Arc::clone(&gate);
        {
            let (lock, _) = &*sender.inner;
            lock.lock().unwrap().before_encode_hook = Some(Arc::new(move |seq| {
                if seq == 1 {
                    let (m, cv) = &*gate_cb;
                    let mut st = m.lock().unwrap();
                    st.0 = true;
                    cv.notify_all();
                    while !st.1 {
                        st = cv.wait(st).unwrap();
                    }
                }
            }));
        }

        // Enqueue #1 twice -> second is deduplicated immediately.
        sender.enqueue(
            AuditSyncKey::from_log(&logs[0]),
            Arc::clone(&logs[0]),
            Some(Arc::clone(&slot)),
            None,
            None,
            &cmd_tx,
            &alive,
        );
        sender.enqueue(
            AuditSyncKey::from_log(&logs[0]),
            Arc::clone(&logs[0]),
            Some(Arc::clone(&slot)),
            None,
            None,
            &cmd_tx,
            &alive,
        );
        assert_eq!(sender.dedup_skips.load(Ordering::Relaxed), 1);

        // Wait until worker is paused inside #1, then enqueue #2, #3, #4 (burst).
        {
            let (m, cv) = &*gate;
            let mut st = m.lock().unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !st.0 {
                let rem = deadline.saturating_duration_since(std::time::Instant::now());
                assert!(!rem.is_zero(), "audit sync worker must start promptly");
                let (next, _) = cv.wait_timeout(st, rem).unwrap();
                st = next;
            }
        }
        for l in &logs[1..] {
            sender.enqueue(
                AuditSyncKey::from_log(l),
                Arc::clone(l),
                Some(Arc::clone(&slot)),
                None,
                None,
                &cmd_tx,
                &alive,
            );
        }
        // Release worker: stale #1 is skipped after seeing pending #4; only #4 is broadcast!
        {
            let (m, cv) = &*gate;
            let mut st = m.lock().unwrap();
            st.1 = true;
            cv.notify_all();
        }
        let wire = match cmd_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Cmd::Broadcast(s)) => s,
            Ok(_) => panic!("expected Cmd::Broadcast with AuditSync wire frame"),
            Err(err) => panic!("timed out waiting for Cmd::Broadcast AuditSync frame: {err}"),
        };
        assert!(
            cmd_rx.recv_timeout(Duration::from_millis(120)).is_err(),
            "superseded intermediate AuditSync frames must not be broadcast"
        );
        let decoded_msg: Msg = serde_json::from_str(&wire).expect("valid Msg JSON");
        match decoded_msg {
            Msg::AuditSync {
                doc_id,
                head_seq,
                payload_b64,
            } => {
                assert_eq!(doc_id, logs[3].doc_id);
                assert_eq!(head_seq, 4);
                assert_eq!(
                    payload_b64, expected_b64_4,
                    "async encoded AuditSync payload must match exact wire format"
                );
                let parsed = sheetcore::audit::AuditLog::decode_base64(&payload_b64).unwrap();
                let ver = parsed.verify_against_workbook(&wb);
                assert_eq!(ver.severity, sheetcore::audit::AuditSeverity::Verified);
            }
            other => panic!("expected Msg::AuditSync, got {other:?}"),
        }
        assert_eq!(sender.spawns.load(Ordering::Relaxed), 1, "must reuse single worker thread");
        assert!(sender.coalesced_skips.load(Ordering::Relaxed) >= 2);
        sender.shutdown();

        // 2. End-to-end loopback TCP host -> guest parity (including late joiner seeing Pending slot & dedup).
        let (host, _) = host_for_test(1, "Host", "AuditDoc", "pw");
        let mut peer = sheetcore::sync::Peer::new(1);
        peer.seed_workbook(&wb);
        host.seed_snapshot(
            &peer,
            &wb,
            Cursor {
                sheet: 0,
                site: 1,
                name: "Host".into(),
                color: 1,
                row: 0,
                col: 0,
                end_row: None,
                end_col: None,
            },
        );
        // Publish #1 before any guest connects (solo host skips worker encode, stores Pending slot).
        host.publish_audit_sync_arc(Arc::clone(&log1));
        // Duplicate #1 is ignored in O(1).
        host.publish_audit_sync_arc(Arc::clone(&log1));
        assert_eq!(host.audit_sync_sender.dedup_skips.load(Ordering::Relaxed), 1);

        let addr = format!("127.0.0.1:{}", host.port);
        let guest = join(2, "Guest".into(), "AuditDoc".into(), &addr, "pw".into()).unwrap();
        let sync1 = wait_event(&guest, 5000, |e| {
            matches!(e, NetEvent::AuditSync { head_seq: 1, .. })
        });
        match sync1 {
            Some(NetEvent::AuditSync { payload_b64, .. }) => {
                assert_eq!(payload_b64, expected_b64_1);
            }
            other => panic!("late joiner must receive Pending AuditSync #1, got {other:?}"),
        }

        // Now publish #4 while guest is connected -> async background encode delivers exact wire payload.
        host.publish_audit_sync_arc(Arc::clone(&logs[3]));
        let sync4 = wait_event(&guest, 5000, |e| {
            matches!(e, NetEvent::AuditSync { head_seq: 4, .. })
        });
        match sync4 {
            Some(NetEvent::AuditSync { payload_b64, .. }) => {
                assert_eq!(payload_b64, expected_b64_4);
                let parsed = sheetcore::audit::AuditLog::decode_base64(&payload_b64).unwrap();
                let ver = parsed.verify_against_workbook(&wb);
                assert_eq!(ver.severity, sheetcore::audit::AuditSeverity::Verified);
            }
            other => panic!("online guest must receive async AuditSync #4, got {other:?}"),
        }

        // Re-publishing identical #4 produces zero redundant network traffic.
        host.publish_audit_sync_arc(Arc::clone(&logs[3]));
        assert!(
            wait_event(&guest, 200, |e| matches!(e, NetEvent::AuditSync { .. })).is_none(),
            "identical AuditLog state must not re-broadcast AuditSync"
        );
        guest.shutdown();
        host.shutdown();
    }

    #[test]
    fn host_audit_sync_senders_share_single_process_worker_and_collect_heap_across_rooms() {
        let _env = crate::test_env::TestEnv::new("host-audit-sync-shared-worker");
        let kp = sheetcore::audit::generate_keypair().unwrap();
        let author = sheetcore::audit::AuditAuthor {
            display_name: "Host".into(),
            os_user: "tester".into(),
            machine: "box".into(),
            pubkey_hex: kp.pubkey_hex.clone(),
        };
        let mut wb = sheetcore::Workbook::new_blank();
        wb.sheets[0].set(
            0,
            0,
            sheetcore::model::Cell {
                value: sheetcore::model::Value::Number(7.0),
                formula: None,
            },
        );
        let log = Arc::new(
            sheetcore::audit::AuditLog::enable(&wb, author, &kp, 1_700_000_000_000).unwrap(),
        );
        let expected_b64 = log.encode_base64().unwrap();
        let key = AuditSyncKey::from_log(&log);

        let (spawns_before, collected_before) = shared_audit_sync_tx_stats();
        let mut senders = Vec::with_capacity(6);
        let mut rxs = Vec::with_capacity(6);
        let alive = Arc::new(AtomicBool::new(true));
        for _ in 0..6 {
            let sender = AuditSyncSender::default();
            let (cmd_tx, cmd_rx) = channel();
            let slot: Arc<Mutex<Option<HostAuditSyncEntry>>> = Arc::new(Mutex::new(None));
            sender.enqueue(
                key.clone(),
                Arc::clone(&log),
                Some(slot),
                None,
                None,
                &cmd_tx,
                &alive,
            );
            senders.push(sender);
            rxs.push(cmd_rx);
        }

        for rx in rxs {
            let wire = match rx.recv_timeout(Duration::from_secs(10)) {
                Ok(Cmd::Broadcast(s)) => s,
                Ok(_) => panic!("expected Cmd::Broadcast AuditSync frame"),
                Err(err) => panic!("timed out waiting for Cmd::Broadcast AuditSync frame: {err}"),
            };
            let decoded: Msg = serde_json::from_str(&wire).expect("valid Msg JSON");
            match decoded {
                Msg::AuditSync { payload_b64, .. } => assert_eq!(payload_b64, expected_b64),
                other => panic!("expected Msg::AuditSync, got {other:?}"),
            }
        }
        for sender in senders {
            sender.shutdown();
        }

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while shared_audit_sync_tx_stats().1 < collected_before + 6
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        let (spawns_after, collected_after) = shared_audit_sync_tx_stats();
        assert!(
            spawns_after.saturating_sub(spawns_before) <= 1,
            "6 rooms must share ONE process-wide cellan-audit-sync-tx worker (spawns delta = {})",
            spawns_after.saturating_sub(spawns_before)
        );
        assert!(
            collected_after >= collected_before + 6,
            "shared audit sync tx worker must run per-job heap collection after every job"
        );
    }

    #[test]
    fn host_state_and_delta_ops_share_cow_grid_with_nonempty_baseline_workbook() {
        let _env = crate::test_env::TestEnv::new("host-state-delta-share-nonempty");
        let (host, _) = host_for_test(1, "Host", "Doc", "pw");
        let mut wb = sheetcore::Workbook::new_blank();
        for r in 0..50u32 {
            wb.sheets[0].set(
                r,
                0,
                sheetcore::Cell {
                    value: sheetcore::Value::Number(r as f64),
                    formula: None,
                },
            );
        }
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
        host.broadcast_ops(vec![Op {
            sheet: 0,
            row: 0,
            col: 0,
            value: sheetcore::sync::ValueWire::Number(999.0),
            formula: None,
            ts: 2,
            site: 1,
        }]);
        let st = lock_unpoison(host.state.as_ref().unwrap());
        let dt = lock_unpoison(host.delta_ops.as_ref().unwrap());
        assert!(
            Arc::ptr_eq(&st, &dt),
            "host state and delta_ops must share one CoW Grid<Op> even when baseline workbook is non-empty"
        );
        assert_eq!(
            st.get(&(0, 0, 0)).map(|o| &o.value),
            Some(&sheetcore::sync::ValueWire::Number(999.0))
        );
        host.shutdown();
    }

    #[test]
    fn host_lazy_baseline_snapshot_stream_and_tail_overflow_match_after_batch_shifts() {
        use sheetcore::structural::Structural as S;
        use sheetcore::sync::{MAX_ROWS, StructuralBatch, ValueWire};

        let _env = crate::test_env::TestEnv::new("host-lazy-baseline-snapshot");
        let (host, _) = host_for_test(1, "Host", "Doc", "pw");
        let mut wb = sheetcore::Workbook::new_blank();
        wb.sheets[0].name = "Main".into();
        wb.sheets.push(sheetcore::Sheet::new("Ref"));
        let mut bold = sheetcore::style::CellStyle::default();
        bold.bold = true;
        let bold_id = wb.styles.intern(bold.clone());

        for r in 0..160u32 {
            wb.sheets[0].set(
                r,
                0,
                sheetcore::Cell {
                    value: sheetcore::Value::Number((r + 1) as f64),
                    formula: None,
                },
            );
            if r % 4 == 0 {
                wb.sheets[0].set_style(r, 0, bold_id);
            }
        }
        wb.sheets[0].set(
            MAX_ROWS - 4,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Number(777.0),
                formula: None,
            },
        );
        wb.sheets[1].set(
            0,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Number(0.0),
                formula: Some(Arc::from("=SUM(Main!A1:A160)")),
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

        // Apply K=50 disjoint row deletions + InsertRows(2) via single-pass shift_state_batch.
        let intervals: Vec<(u32, u32)> = (0..50u32).map(|k| (k * 3 + 1, k * 3 + 1)).collect();
        let del_batch = StructuralBatch::from_delete_row_intervals(&intervals);
        let ins_batch = StructuralBatch::from_structural(&S::InsertRows { at: 0, n: 2 });
        let names = vec!["Main".to_string(), "Ref".to_string()];

        for batch in [&del_batch, &ins_batch] {
            shift_state_batch(
                host.host_baseline.as_ref().unwrap(),
                host.formula_keys.as_ref().unwrap(),
                host.state.as_ref().unwrap(),
                host.delta_ops.as_ref().unwrap(),
                host.host_base_hash.as_ref().unwrap(),
                host.host_styles.as_ref().unwrap(),
                host.delta_styles.as_ref().unwrap(),
                host.host_locks.as_ref().unwrap(),
                host.host_cursors.as_ref().unwrap(),
                &names,
                0,
                batch,
            );
        }

        // Baseline must STILL be lazy (not eagerly materialized)!
        let base_arc = lock_unpoison(host.host_baseline.as_ref().unwrap())
            .clone()
            .unwrap();
        assert!(base_arc.has_pending_structural());

        // Single-cell reads through lazy host_baseline:
        // Newly inserted rows 0..2 are empty; old row 0 (val=1.0, bold) moved to row 2!
        assert!(latest_cell_op(host.host_baseline.as_ref(), host.state.as_ref().unwrap(), 0, 0, 0).is_none());
        assert_eq!(
            latest_cell_op(host.host_baseline.as_ref(), host.state.as_ref().unwrap(), 0, 2, 0)
                .map(|o| o.value),
            Some(ValueWire::Number(1.0))
        );
        assert_eq!(
            latest_cell_style(
                host.host_baseline.as_ref(),
                None,
                host.host_styles.as_ref().unwrap(),
                host.delta_styles.as_ref(),
                0,
                2,
                0,
            ),
            Some(bold.clone())
        );
        // Cross-sheet formula on Ref!A1 must reflect -50 deleted rows and +2 inserted rows (=SUM(Main!A3:A112)).
        assert_eq!(
            latest_cell_op(host.host_baseline.as_ref(), host.state.as_ref().unwrap(), 1, 0, 0)
                .and_then(|o| o.formula),
            Some(Arc::from("=SUM(Main!A3:A112)"))
        );

        // Tail overflow check against lazy host_baseline:
        // Original row MAX_ROWS-4 shifted up by 50 (to MAX_ROWS-54) then down by 2 (to MAX_ROWS-52).
        // Inserting 51 rows fits (MAX_ROWS-52 + 51 = MAX_ROWS-1 < MAX_ROWS); inserting 52 overflows!
        assert!(
            host_structural_tail_overflow(
                host.host_baseline.as_ref().unwrap(),
                host.state.as_ref().unwrap(),
                host.host_styles.as_ref().unwrap(),
                host.delta_merges.as_ref().unwrap(),
                host.host_threads.as_ref().unwrap(),
                host.host_watermark.as_ref().unwrap(),
                0,
                &S::InsertRows { at: 0, n: 51 },
            )
            .is_none()
        );
        assert!(
            host_structural_tail_overflow(
                host.host_baseline.as_ref().unwrap(),
                host.state.as_ref().unwrap(),
                host.host_styles.as_ref().unwrap(),
                host.delta_merges.as_ref().unwrap(),
                host.host_threads.as_ref().unwrap(),
                host.host_watermark.as_ref().unwrap(),
                0,
                &S::InsertRows { at: 0, n: 52 },
            )
            .is_some()
        );

        // Streamed snapshot (styles + ops) from lazy baseline must match materialized baseline 100%!
        let mut materialized = (*base_arc).clone();
        materialized.materialize();
        assert!(!materialized.has_pending_structural());

        let collect_ops = |base: &BaselineBook| -> BTreeMap<(usize, u32, u32), (ValueWire, Option<Arc<str>>)> {
            let (tx, rx) = std::sync::mpsc::sync_channel::<IntroFrame>(256);
            let empty_overlay: Grid<Op> = Default::default();
            assert!(stream_snapshot_ops(Some(base), &empty_overlay, false, &tx));
            drop(tx);
            let mut out = BTreeMap::new();
            for frame in rx {
                let IntroFrame::Line(line) = frame else { panic!("expected json line") };
                let Msg::SnapshotChunk { ops, .. } = serde_json::from_str(&line).unwrap() else {
                    panic!("expected SnapshotChunk");
                };
                for op in ops {
                    out.insert((op.sheet, op.row, op.col), (op.value, op.formula));
                }
            }
            out
        };
        let collect_styles = |base: &BaselineBook| -> BTreeMap<(usize, u32, u32), sheetcore::style::CellStyle> {
            let (tx, rx) = std::sync::mpsc::sync_channel::<IntroFrame>(256);
            let empty_overlay: Grid<sheetcore::style::CellStyle> = Default::default();
            assert!(stream_snapshot_styles(Some(base), &empty_overlay, true, false, &tx));
            drop(tx);
            let mut out = BTreeMap::new();
            for frame in rx {
                let IntroFrame::Line(line) = frame else { panic!("expected json line") };
                let Msg::StylePaletteSnapshot { palette, items, .. } =
                    serde_json::from_str(&line).unwrap()
                else {
                    panic!("expected StylePaletteSnapshot");
                };
                for (si, r, c, pidx) in items {
                    out.insert((si, r, c), palette[pidx as usize].clone());
                }
            }
            out
        };

        assert_eq!(collect_ops(&base_arc), collect_ops(&materialized));
        assert_eq!(collect_styles(&base_arc), collect_styles(&materialized));
        host.shutdown();
    }

    #[test]
    fn stage25_host_bulk_ops_palette_styles_and_shift_grid_batch_parity() {
        use sheetcore::axis_structural_sync::PortableAxisCell;
        use sheetcore::cell_shift_patch::{ShiftValue, StyleExtras};
        use sheetcore::structural::Structural as S;
        use sheetcore::sync::{StructuralBatch, ValueWire};

        // 1. update_host_shared_ops bulk (>64) vs cell-by-cell reference (shared_tree + split_tree + exact (ts, site) tie!)
        let shared_state: SharedGrid<Op> = Arc::new(Mutex::new(Arc::new(Grid::new())));
        let shared_delta: SharedGrid<Op> = Arc::new(Mutex::new(Arc::clone(&lock_unpoison(&shared_state))));
        let shared_fk: Mutex<BTreeSet<SeqKey>> = Mutex::new(BTreeSet::new());
        let shared_clock = AtomicU64::new(0);

        let ref_state: SharedGrid<Op> = Arc::new(Mutex::new(Arc::new(Grid::new())));
        let ref_delta: SharedGrid<Op> = Arc::new(Mutex::new(Arc::clone(&lock_unpoison(&ref_state))));
        let ref_fk: Mutex<BTreeSet<SeqKey>> = Mutex::new(BTreeSet::new());
        let ref_clock = AtomicU64::new(0);

        // Build 10,000 restored ops (1,000 rows x 10 cols, rows 500..1500) + out-of-order & exact-ts tie!
        let mut ops: Vec<Arc<Op>> = Vec::with_capacity(10_002);
        let mut ts = 10u64;
        for r in 500..1500u32 {
            for c in 0..10u32 {
                let formula = (c == 9).then(|| Arc::<str>::from(format!("=A{}", r + 1)));
                ops.push(Arc::new(Op {
                    sheet: 0,
                    row: r,
                    col: c,
                    value: if formula.is_some() { ValueWire::Empty } else { ValueWire::Number((r * 10 + c) as f64) },
                    formula,
                    ts,
                    site: 1,
                }));
                ts += 1;
            }
        }
        // Duplicate key with exact same (ts, site) as (0, 500, 0) -> FIRST op must win!
        ops.push(Arc::new(Op {
            sheet: 0,
            row: 500,
            col: 0,
            value: ValueWire::Number(-999.0),
            formula: None,
            ts: 10,
            site: 1,
        }));
        // Newer overwrite replacing a formula at (0, 500, 9) with a plain number -> must clear formula_keys!
        ops.push(Arc::new(Op {
            sheet: 0,
            row: 500,
            col: 9,
            value: ValueWire::Number(42.0),
            formula: None,
            ts: ts + 5,
            site: 2,
        }));

        let bulk_touched = update_host_shared_ops(
            &shared_state,
            &shared_delta,
            &shared_fk,
            &shared_clock,
            ops.clone(),
        );
        // Reference: apply one op at a time (always enters <=64 sequential branch).
        let mut ref_touched = false;
        for op in &ops {
            ref_touched |= update_host_shared_ops(
                &ref_state,
                &ref_delta,
                &ref_fk,
                &ref_clock,
                std::iter::once(Arc::clone(op)),
            );
        }
        assert_eq!(bulk_touched, ref_touched);
        assert_eq!(shared_clock.load(Ordering::Acquire), ref_clock.load(Ordering::Acquire));
        assert!(Arc::ptr_eq(&lock_unpoison(&shared_state), &lock_unpoison(&shared_delta)));
        assert_eq!(*lock_unpoison(&shared_fk), *lock_unpoison(&ref_fk));
        assert_eq!(lock_unpoison(&shared_state).len(), lock_unpoison(&ref_state).len());
        assert_eq!(
            lock_unpoison(&shared_state).get(&(0, 500, 0)).unwrap().value,
            ValueWire::Number(5000.0),
            "exact (ts, site) tie must preserve first op"
        );
        assert!(!lock_unpoison(&shared_fk).contains(&(0, 500, 9)));

        // 2. update_host_palette_cells_styles bulk (>64) with mixed palette styles + None clears
        //    vs sequential single-cell updates (verifying state omits None, delta records default_dark!).
        let mut bold = sheetcore::style::CellStyle::default_dark();
        bold.bold = true;
        let mut italic = sheetcore::style::CellStyle::default_dark();
        italic.italic = true;
        let palette = vec![
            (bold.clone(), StyleExtras::default()),
            (italic.clone(), StyleExtras::default()),
        ];
        let mut pcells: Vec<PortableAxisCell> = Vec::with_capacity(10_000);
        for r in 500..1500u32 {
            for c in 0..10u32 {
                let style_idx = match c % 3 {
                    0 => Some(0),
                    1 => Some(1),
                    _ => None,
                };
                pcells.push(PortableAxisCell {
                    sheet: 0,
                    row: r,
                    col: c,
                    value: ShiftValue { value: ValueWire::Empty, formula: None },
                    style_idx,
                    changes_input: false,
                });
            }
        }
        let bulk_st: SharedStyles = Arc::new(Mutex::new(Arc::new(Grid::new())));
        let bulk_dst: SharedStyles = Arc::new(Mutex::new(Arc::clone(&lock_unpoison(&bulk_st))));
        let seq_st: SharedStyles = Arc::new(Mutex::new(Arc::new(Grid::new())));
        let seq_dst: SharedStyles = Arc::new(Mutex::new(Arc::clone(&lock_unpoison(&seq_st))));

        let applied_bulk = update_host_palette_cells_styles(&bulk_st, &bulk_dst, &palette, &pcells, false);
        assert_eq!(applied_bulk, 10_000);
        // Apply sequential in chunks of 32 (always takes <=64 path).
        for chunk in pcells.chunks(32) {
            update_host_palette_cells_styles(&seq_st, &seq_dst, &palette, chunk, false);
        }
        assert_eq!(lock_unpoison(&bulk_st).len(), lock_unpoison(&seq_st).len());
        assert_eq!(lock_unpoison(&bulk_dst).len(), lock_unpoison(&seq_dst).len());
        for probe in [(0, 500, 0), (0, 500, 1), (0, 500, 2), (0, 1499, 9)] {
            assert_eq!(
                lock_unpoison(&bulk_st).get(&probe).map(|s| s.as_ref()),
                lock_unpoison(&seq_st).get(&probe).map(|s| s.as_ref()),
                "state style mismatch at {probe:?}"
            );
            assert_eq!(
                lock_unpoison(&bulk_dst).get(&probe).map(|s| s.as_ref()),
                lock_unpoison(&seq_dst).get(&probe).map(|s| s.as_ref()),
                "delta style mismatch at {probe:?}"
            );
        }

        // 3. HostWatermark bulk barrier + shift_grid_batch / shift_seq_map_batch whole-map & partial-map Redo delete!
        let mut wm = HostWatermark::default();
        let op_vals: Vec<Op> = ops.iter().map(|o| (**o).clone()).collect();
        wm.record_ops_for_barrier(op_vals.iter());
        wm.record_style_keys_for_barrier(
            pcells.len(),
            pcells.iter().map(|c| (c.sheet, c.row, c.col)),
        );
        assert_eq!(wm.op_seqs.len(), 10_000);
        assert_eq!(wm.style_seqs.len(), 10_000);

        // Whole-map delete (rows 500..1500 == ALL entries in shared_state & wm!) -> must become empty!
        let del_all = StructuralBatch::from_structural(&S::DeleteRows { at: 500, n: 1000 });
        shift_grid_batch(&shared_state, 0, &del_all, |v, r, c| {
            let cell = Arc::make_mut(v);
            cell.row = r;
            cell.col = c;
        });
        shift_seq_map_batch(&mut wm.op_seqs, 0, &del_all);
        shift_seq_map_batch(&mut wm.style_seqs, 0, &del_all);
        assert_eq!(lock_unpoison(&shared_state).len(), 0);
        assert_eq!(wm.op_seqs.len(), 0);
        assert_eq!(wm.style_seqs.len(), 0);

        // Partial-map delete (entries exist BEFORE at=500, INSIDE [500..1500), AFTER >=1500, and on sheet 1!)
        update_host_shared_ops(
            &ref_state,
            &ref_delta,
            &ref_fk,
            &ref_clock,
            [
                Arc::new(Op { sheet: 0, row: 10, col: 0, value: ValueWire::Number(10.0), formula: None, ts: ts + 10, site: 1 }),
                Arc::new(Op { sheet: 0, row: 2000, col: 0, value: ValueWire::Number(2000.0), formula: None, ts: ts + 11, site: 1 }),
                Arc::new(Op { sheet: 1, row: 600, col: 0, value: ValueWire::Number(600.0), formula: None, ts: ts + 12, site: 1 }),
            ],
        );
        shift_grid_batch(&ref_state, 0, &del_all, |v, r, c| {
            let cell = Arc::make_mut(v);
            cell.row = r;
            cell.col = c;
        });
        let post = lock_unpoison(&ref_state);
        assert_eq!(post.len(), 3);
        assert_eq!(post.get(&(0, 10, 0)).unwrap().value, ValueWire::Number(10.0));
        assert_eq!(post.get(&(0, 1000, 0)).unwrap().value, ValueWire::Number(2000.0));
        assert_eq!(post.get(&(0, 1000, 0)).unwrap().row, 1000);
        assert_eq!(post.get(&(1, 600, 0)).unwrap().value, ValueWire::Number(600.0));
    }

    #[test]
    fn net_set_wake_ctx_replays_missed_wake_and_pushes_arrival_and_watermark_ack() {
        // 1. 事件在 set_wake_ctx 之前入队时，绑定 wake_ctx 必须立刻补发一次唤醒，绝不漏首包
        let (tx, _rx) = channel();
        let (evt_tx, wake_slot) = EvtTx::new(tx, false);
        let wakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let wakes_cb = Arc::clone(&wakes);
        let ctx = eframe::egui::Context::default();
        ctx.set_request_repaint_callback(move |_| {
            wakes_cb.fetch_add(1, Ordering::AcqRel);
        });

        evt_tx.send(NetEvent::Connected).unwrap();
        assert_eq!(wakes.load(Ordering::Acquire), 0);
        {
            let mut g = wake_slot.lock().unwrap();
            assert!(g.missed_wake, "未绑定 ctx 前发送的事件必须登记 missed_wake");
            g.ctx = Some(ctx.clone());
            if std::mem::take(&mut g.missed_wake) {
                drop(g);
                ctx.request_repaint();
            }
        }
        assert_eq!(wakes.load(Ordering::Acquire), 1, "首次绑定 wake_ctx 必须重放错过的唤醒");

        // 2. 真实 Host/Guest 通道：到达事件与 Msg::Watermark 确认均主动调用 wake_ctx
        let (host, port) = host_for_test(1, "Host", "wake.xlsx", "pw");
        let host_wakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let host_wakes_cb = Arc::clone(&host_wakes);
        let host_ctx = eframe::egui::Context::default();
        host_ctx.set_request_repaint_callback(move |_| {
            host_wakes_cb.fetch_add(1, Ordering::AcqRel);
        });
        host.set_wake_ctx(&host_ctx);
        assert!(host.has_wake_ctx());

        let guest = join(
            2,
            "Guest".into(),
            "wake.xlsx".into(),
            &format!("127.0.0.1:{port}"),
            "pw".into(),
        )
        .unwrap();
        let guest_wakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let guest_wakes_cb = Arc::clone(&guest_wakes);
        let guest_ctx = eframe::egui::Context::default();
        guest_ctx.set_request_repaint_callback(move |_| {
            guest_wakes_cb.fetch_add(1, Ordering::AcqRel);
        });
        guest.set_wake_ctx(&guest_ctx);
        assert!(guest.has_wake_ctx());

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut guest_synced = false;
        while std::time::Instant::now() < deadline {
            while let Ok(ev) = guest.events.try_recv() {
                if matches!(
                    ev,
                    NetEvent::SnapshotDone
                        | NetEvent::PreparedSnapshotDone(_)
                        | NetEvent::DeltaSnapshotDone(_)
                ) {
                    guest_synced = true;
                }
            }
            while host.events.try_recv().is_ok() {}
            if guest_synced {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(guest_synced, "guest 应完成初始快照同步");
        assert!(host_wakes.load(Ordering::Acquire) > 0);
        assert!(guest_wakes.load(Ordering::Acquire) > 0);

        // 先排空 egui 首帧及残留的 0ms 尾随 pass，直至进入稳态 0Hz 休眠，再重置唤醒计数
        for _ in 0..4 {
            let out = host_ctx.run(Default::default(), |_| {});
            if out.viewport_output[&eframe::egui::ViewportId::ROOT].repaint_delay == Duration::MAX {
                break;
            }
        }
        for _ in 0..4 {
            let out = guest_ctx.run(Default::default(), |_| {});
            if out.viewport_output[&eframe::egui::ViewportId::ROOT].repaint_delay == Duration::MAX {
                break;
            }
        }
        host_wakes.store(0, Ordering::Release);
        guest_wakes.store(0, Ordering::Release);
        let mut peer = sheetcore::sync::Peer::new(2);
        let op = peer.local_set_shared(
            0,
            0,
            0,
            &sheetcore::Cell {
                value: sheetcore::Value::Number(123.0),
                formula: None,
            },
        );
        guest.broadcast_ops(vec![(*op).clone()]);
        guest.broadcast_merge(0, (1, 0, 1, 1), true);

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut host_got_op = false;
        while std::time::Instant::now() < deadline {
            while let Ok(ev) = host.events.try_recv() {
                if matches!(ev, NetEvent::Ops(_)) {
                    host_got_op = true;
                }
            }
            if host_got_op
                && host_wakes.load(Ordering::Acquire) > 0
                && !guest.has_unconfirmed_guest_edits()
                && guest_wakes.load(Ordering::Acquire) > 0
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            host_got_op && host_wakes.load(Ordering::Acquire) > 0,
            "host_got_op={host_got_op}, host_wakes={}",
            host_wakes.load(Ordering::Acquire)
        );
        assert!(!guest.has_unconfirmed_guest_edits());
        assert!(
            guest_wakes.load(Ordering::Acquire) > 0,
            "Guest 收到 Host Watermark 确认后应主动唤醒 UI 清理未确认计时"
        );

        guest.shutdown();
        host.shutdown();
    }

    struct RawCompactPeer {
        w: TcpStream,
        r: BufReader<TcpStream>,
        sess: sheetcore::wire::Session,
        binary_v3: bool,
        compact_v3: bool,
        use_lz4: bool,
        use_compact_v8: bool,
        #[allow(dead_code)]
        welcome: Msg,
    }

    impl RawCompactPeer {
        #[allow(clippy::too_many_arguments)]
        fn connect(
            port: u16,
            site: u32,
            name: &str,
            doc: &str,
            password: &str,
            protocol_gen: u16,
            min_protocol_gen: u16,
            binary_v3: bool,
            compact_v3: bool,
            sort_permutation: bool,
            palette_styles: bool,
        ) -> Self {
            let stream = TcpStream::connect(("127.0.0.1", port)).expect("connect RawCompactPeer");
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut w = stream.try_clone().unwrap();
            let mut r = BufReader::new(stream);
            let ch_line = read_line_bounded(&mut r, MAX_PREAUTH_LINE)
                .unwrap()
                .expect("ChallengeSalt");
            let Msg::ChallengeSalt {
                nonce,
                salt,
                room_salt,
                ..
            } = serde_json::from_str::<Msg>(&ch_line).expect("parse ChallengeSalt")
            else {
                panic!("expected ChallengeSalt, got {ch_line}");
            };
            let raw_salt = sheetcore::wire::b64_decode(&salt).unwrap();
            let room_raw = sheetcore::wire::b64_decode(&room_salt).unwrap();
            let rk = sheetcore::wire::RoomKey::derive(password, &room_raw);
            let mut sess = sheetcore::wire::Session::client_side(&rk, &raw_salt);
            let hello = Msg::Hello {
                site,
                name: name.into(),
                doc: doc.into(),
                proof: rk.proof(nonce),
                auth: format!("raw-compact-auth-{site}"),
                protocol_gen,
                min_protocol_gen,
                base_hash: String::new(),
                cell_shifts: true,
                room_tx: true,
                full_tx_overlay: true,
                conditional_paste: true,
                reorder_tx: true,
                table_image_sync: true,
                sort_permutation,
                palette_styles,
                resume_room: String::new(),
                resume_watermark: 0,
                resume_struct_rev: 0,
                binary_v3,
                compact_v3,
                overlay_unicode_labels: true,
                pivot_sync: true,
                validation_sync: true,
                table_filter_sync: true,
            };
            write_line(&mut w, &sess.seal(&serde_json::to_string(&hello).unwrap())).unwrap();
            let welcome_frame = read_wire_frame(&mut r, MAX_LINE, false)
                .unwrap()
                .expect("Welcome frame");
            let WireFrame::Text(welcome_line) = welcome_frame else {
                panic!("Welcome must be a v2 text frame");
            };
            let welcome_plain = sess.open(&welcome_line).expect("open Welcome");
            let welcome: Msg = serde_json::from_str(&welcome_plain).expect("parse Welcome");
            let (neg_bin, neg_compact) = match &welcome {
                Msg::Welcome {
                    binary_v3,
                    compact_v3,
                    ..
                } => (*binary_v3, *compact_v3),
                other => panic!("expected Welcome, got {other:?}"),
            };
            let use_lz4 =
                protocol_gen >= sheetcore::sync::PROTOCOL_GEN_COMPACT_PERF_V8 && neg_bin;
            let use_compact_v8 = use_lz4 && neg_compact;
            Self {
                w,
                r,
                sess,
                binary_v3: neg_bin,
                compact_v3: neg_compact,
                use_lz4,
                use_compact_v8,
                welcome,
            }
        }

        fn read_frame(&mut self) -> (Option<u8>, Option<u8>, Msg) {
            let frame = read_wire_frame(&mut self.r, MAX_LINE, self.binary_v3)
                .expect("read wire frame")
                .expect("unexpected EOF");
            match frame {
                WireFrame::Text(line) => {
                    let plain = self.sess.open(&line).expect("open v2 text frame");
                    let msg: Msg = serde_json::from_str(&plain).expect("parse v2 json");
                    (None, None, msg)
                }
                WireFrame::Binary(body) => {
                    let flags = body[0];
                    match self
                        .sess
                        .open_binary_frame_owned(body)
                        .expect("open v3 binary frame")
                    {
                        sheetcore::wire::DecodedWireFrame::Text(plain) => {
                            let msg: Msg = serde_json::from_str(&plain).expect("parse v3 json");
                            (Some(flags), None, msg)
                        }
                        sheetcore::wire::DecodedWireFrame::Compact(raw) => {
                            let tag = raw.first().copied();
                            let msg = sheetcore::sync::decode_msg_compact(&raw)
                                .expect("decode compact frame");
                            (Some(flags), tag, msg)
                        }
                    }
                }
            }
        }

        fn send_msg(&mut self, msg: &Msg) {
            let codec = if self.use_lz4 {
                sheetcore::wire::WireCompression::Lz4
            } else {
                sheetcore::wire::WireCompression::Deflate
            };
            if self.binary_v3 && self.compact_v3 {
                let raw = sheetcore::sync::encode_msg_compact_for_gen(msg, self.use_compact_v8);
                let mut scratch = Vec::new();
                self.sess
                    .seal_compact_binary_with_codec_into(&raw, codec, &mut scratch);
                write_binary_frame(&mut self.w, &scratch).unwrap();
            } else if self.binary_v3 {
                let plain = serde_json::to_string(msg).unwrap();
                let mut scratch = Vec::new();
                self.sess
                    .seal_binary_with_codec_into(&plain, codec, &mut scratch);
                write_binary_frame(&mut self.w, &scratch).unwrap();
            } else {
                let plain = serde_json::to_string(msg).unwrap();
                write_line(&mut self.w, &self.sess.seal(&plain)).unwrap();
            }
        }
    }

    #[test]
    fn host_sort_reply_timeout_falls_back_without_hanging_writer() {
        let _env = crate::test_env::TestEnv::new("sort-reply-timeout-fallback");
        let (host, port) = host_for_test(1, "Host", "sort-doc", "pw-sort-timeout");
        host.set_host_sort_reply_timeout_for_test(Duration::from_millis(150));

        let mut wb = sheetcore::Workbook::new_blank();
        let mut style_a = CellStyle::default();
        style_a.bold = true;
        let mut style_b = CellStyle::default();
        style_b.italic = true;
        let sid_a = wb.styles.intern(style_a.clone());
        let sid_b = wb.styles.intern(style_b.clone());
        for r in 0..8u32 {
            wb.sheet_mut(0).set(
                r,
                0,
                sheetcore::Cell {
                    value: sheetcore::Value::Number(f64::from(r + 1)),
                    formula: None,
                },
            );
            wb.sheet_mut(0).set(
                r,
                1,
                sheetcore::Cell {
                    value: sheetcore::Value::text(format!("row-{r}")),
                    formula: None,
                },
            );
            wb.sheet_mut(0).set_style(r, 0, if r % 2 == 0 { sid_a } else { sid_b });
        }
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

        let mut silent = RawCompactPeer::connect(
            port,
            2,
            "SilentPeer",
            "sort-doc",
            "pw-sort-timeout",
            sheetcore::sync::PROTOCOL_GEN_CURRENT,
            sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
            true,
            true,
            true,
            true,
        );
        loop {
            let (_, _, msg) = silent.read_frame();
            if matches!(msg, Msg::Snapshot { .. } | Msg::SnapshotChunk { last: true, .. }) {
                break;
            }
        }
        assert!(wait_event(&host, 4000, |e| matches!(e, NetEvent::PeerJoined(2, ..))).is_some());

        // Construct a reverse-row SortBatch (rows 7..=0 -> 0..=7) with styles and broadcast it.
        let plan = sheetcore::sync::SortPermutation {
            structural_revision: 0,
            sheet: 0,
            name: wb.sheet(0).name.clone(),
            region: (0, 0, 7, 1),
            horizontal: false,
            order: (0..8u32).rev().collect(),
            first_ts: 100,
            site: 1,
            digest: [0u8; 32],
        };
        let mut ops = Vec::new();
        let mut styles = Vec::new();
        let mut ts = 100u64;
        for dst_r in 0..8u32 {
            let src_r = 7 - dst_r;
            ops.push(Arc::new(Op {
                sheet: 0,
                row: dst_r,
                col: 0,
                value: ValueWire::Number(f64::from(src_r + 1)),
                formula: None,
                ts,
                site: 1,
            }));
            ts += 1;
            ops.push(Arc::new(Op {
                sheet: 0,
                row: dst_r,
                col: 1,
                value: ValueWire::Text(format!("row-{src_r}").into()),
                formula: None,
                ts,
                site: 1,
            }));
            ts += 1;
            styles.push((
                dst_r,
                0,
                if src_r % 2 == 0 {
                    style_a.clone()
                } else {
                    style_b.clone()
                },
            ));
        }
        host.broadcast_sort(crate::net_sort::SortBatch::new(plan, ops, styles));

        // Peer receives SortPermutation and intentionally NEVER replies with SortReply.
        // Host writer must time out (~150ms) and stream fallback ops + styles cleanly.
        let mut saw_offer_at: Option<std::time::Instant> = None;
        let mut fallback_ops: BTreeMap<(u32, u32), ValueWire> = BTreeMap::new();
        let mut fallback_styles: BTreeMap<(u32, u32), CellStyle> = BTreeMap::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(4);
        while std::time::Instant::now() < deadline
            && (fallback_ops.len() < 16 || fallback_styles.len() < 8)
        {
            let (_, _, msg) = silent.read_frame();
            match msg {
                Msg::SortPermutation(p) => {
                    assert_eq!(p.first_ts, 100);
                    saw_offer_at = Some(std::time::Instant::now());
                }
                Msg::Ops { ops } | Msg::SnapshotChunk { ops, .. } => {
                    for o in ops {
                        fallback_ops.insert((o.row, o.col), o.value);
                    }
                }
                Msg::Op(o) => {
                    fallback_ops.insert((o.row, o.col), o.value);
                }
                Msg::StylePaletteOp { palette, items, .. } => {
                    for (r, c, idx) in items {
                        fallback_styles.insert((r, c), palette[idx as usize].clone());
                    }
                }
                Msg::StyleOp { items, .. } => {
                    for (r, c, st) in items {
                        fallback_styles.insert((r, c), st);
                    }
                }
                _ => {}
            }
        }
        let offer_time = saw_offer_at.expect("peer must receive SortPermutation offer first");
        assert!(
            offer_time.elapsed() < Duration::from_secs(3),
            "fallback after timeout must finish promptly without hanging"
        );
        assert_eq!(fallback_ops.len(), 16, "all 16 sorted cells must be sent via fallback");
        assert_eq!(fallback_ops.get(&(0, 0)), Some(&ValueWire::Number(8.0)));
        assert_eq!(fallback_ops.get(&(7, 0)), Some(&ValueWire::Number(1.0)));
        assert_eq!(fallback_styles.len(), 8, "all 8 sorted styles must be sent via fallback");
        assert_eq!(fallback_styles.get(&(0, 0)), Some(&style_b));
        assert_eq!(fallback_styles.get(&(7, 0)), Some(&style_a));

        // Verify the peer writer resumed normally after timeout fallback by delivering a live Op.
        host.broadcast_op(Op {
            sheet: 0,
            row: 20,
            col: 0,
            value: ValueWire::Text("after-sort-timeout".into()),
            formula: None,
            ts: 500,
            site: 1,
        });
        let mut saw_live_after = false;
        for _ in 0..16 {
            let (_, _, msg) = silent.read_frame();
            match msg {
                Msg::Op(o) if o.row == 20 && o.value == ValueWire::Text("after-sort-timeout".into()) => {
                    saw_live_after = true;
                    break;
                }
                Msg::Ops { ops }
                    if ops
                        .iter()
                        .any(|o| o.row == 20 && o.value == ValueWire::Text("after-sort-timeout".into())) =>
                {
                    saw_live_after = true;
                    break;
                }
                _ => {}
            }
        }
        assert!(
            saw_live_after,
            "host peer writer must keep delivering live frames after sort reply timeout"
        );
        drop(silent);
        host.shutdown();
    }

    #[test]
    fn snapshot_v8_shared_style_palette_and_batched_merge_snapshot_converge_with_gen7_fallback() {
        let _env = crate::test_env::TestEnv::new("snap-v8-pal-merge-conv");
        let (host, port) = host_for_test(1, "Host", "snap-v8-doc", "pw-v8-snap");
        let addr = format!("127.0.0.1:{port}");

        let mut wb = sheetcore::Workbook::new_blank();
        wb.sheets.push(sheetcore::Sheet::new("Second".to_string()));
        let mut st_bold = CellStyle::default();
        st_bold.bold = true;
        let mut st_italic = CellStyle::default();
        st_italic.italic = true;
        let mut st_fill = CellStyle::default();
        st_fill.underline = true;
        let sid_bold = wb.styles.intern(st_bold.clone());
        let sid_italic = wb.styles.intern(st_italic.clone());
        let sid_fill = wb.styles.intern(st_fill.clone());

        // Column 1 has bold default style; row 2 col 1 overrides with explicit default style (sid=0).
        wb.sheet_mut(0).set_col_style(1, sid_bold);
        wb.sheet_mut(0).set_style(2, 1, 0);

        let unpaired_units = vec![0xD83Du16, b'V' as u16, b'8' as u16];
        let unpaired_text = sheetcore::model::CellText::from_utf16(unpaired_units.clone());
        wb.sheet_mut(0).set(
            0,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Text(unpaired_text.clone()),
                formula: None,
            },
        );
        for r in 1..40u32 {
            wb.sheet_mut(0).set(
                r,
                0,
                sheetcore::Cell {
                    value: sheetcore::Value::text(format!("snapshot-cell-payload-row-{r:03}")),
                    formula: None,
                },
            );
            wb.sheet_mut(0).set(
                r,
                1,
                sheetcore::Cell {
                    value: sheetcore::Value::Number(f64::from(r) * 1.25),
                    formula: None,
                },
            );
            if r != 2 {
                wb.sheet_mut(0).set_style(
                    r,
                    0,
                    match r % 3 {
                        0 => sid_bold,
                        1 => sid_italic,
                        _ => sid_fill,
                    },
                );
            }
        }
        for r in 0..10u32 {
            wb.sheet_mut(1).set(
                r,
                0,
                sheetcore::Cell {
                    value: sheetcore::Value::text(format!("sheet2-item-{r}")),
                    formula: None,
                },
            );
            wb.sheet_mut(1).set_style(r, 0, sid_fill);
        }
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
        // Broadcast 12 merges across both sheets into host `delta_merges` so full snapshot streams them.
        for i in 0..8u32 {
            host.broadcast_merge(0, (i * 2, 3, i * 2, 4), true);
        }
        for i in 0..2u32 {
            host.broadcast_merge(1, (i * 2, 2, i * 2, 3), true);
        }
        host.broadcast_merge(0, (30, 3, 30, 5), true);
        host.broadcast_merge(1, (8, 2, 8, 4), true);

        let (seed0, cells_rev0, styles_rev0, merges_rev0) = {
            let wm = lock_unpoison(host.host_watermark.as_ref().unwrap());
            (wm.seed_gen, wm.cells_rev, wm.styles_rev, wm.merges_rev)
        };

        // 1. Gen 8 raw compact probe: verify LZ4 + 0x0B + 0x0C + 0x0D wire tags & exact data.
        let mut p8 = RawCompactPeer::connect(
            port,
            2,
            "ProbeGen8",
            "snap-v8-doc",
            "pw-v8-snap",
            sheetcore::sync::PROTOCOL_GEN_CURRENT,
            sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
            true,
            true,
            true,
            true,
        );
        let mut p8_lz4 = false;
        let mut p8_pal_def = false;
        let mut p8_pal_refs = false;
        let mut p8_merge_snap = false;
        let mut p8_palette: Vec<CellStyle> = Vec::new();
        let mut p8_styles: BTreeMap<(usize, u32, u32), CellStyle> = BTreeMap::new();
        let mut p8_merges: BTreeSet<(usize, u32, u32, u32, u32, bool)> = BTreeSet::new();
        let mut p8_ops: BTreeMap<(usize, u32, u32), ValueWire> = BTreeMap::new();
        loop {
            let (flags, tag, msg) = p8.read_frame();
            if flags.is_some_and(|f| (f & sheetcore::wire::V3_FLAG_LZ4) != 0) {
                p8_lz4 = true;
            }
            if tag == Some(sheetcore::sync::COMPACT_TAG_STYLE_PALETTE_DEF) {
                p8_pal_def = true;
            }
            if tag == Some(sheetcore::sync::COMPACT_TAG_STYLE_PALETTE_REFS) {
                p8_pal_refs = true;
            }
            if tag == Some(sheetcore::sync::COMPACT_TAG_MERGE_SNAPSHOT) {
                p8_merge_snap = true;
            }
            match msg {
                Msg::StylePaletteDef { styles } => p8_palette.extend(styles),
                Msg::StylePaletteRefs { items } => {
                    for (si, r, c, idx) in items {
                        p8_styles.insert((si, r, c), p8_palette[idx as usize].clone());
                    }
                }
                Msg::MergeSnapshot { items } => {
                    for m in items {
                        p8_merges.insert(m);
                    }
                }
                Msg::SnapshotChunk { ops, last } => {
                    for o in ops {
                        p8_ops.insert((o.sheet, o.row, o.col), o.value);
                    }
                    if last {
                        break;
                    }
                }
                Msg::Snapshot { ops } => {
                    for o in ops {
                        p8_ops.insert((o.sheet, o.row, o.col), o.value);
                    }
                    break;
                }
                _ => {}
            }
        }
        assert!(p8_lz4, "Gen 8 snapshot must use V3_FLAG_LZ4 on compressible chunks");
        assert!(p8_pal_def && p8_pal_refs, "Gen 8 snapshot must use 0x0B + 0x0C shared palette");
        assert!(p8_merge_snap, "Gen 8 snapshot must batch merges in 0x0D MergeSnapshot");
        assert_eq!(p8_styles.get(&(0, 2, 1)), Some(wb.styles.get(0)), "explicit sid=0 override must be preserved");
        assert_eq!(p8_merges.len(), 12);
        assert!(matches!(
            p8_ops.get(&(0, 0, 0)),
            Some(ValueWire::Text(t)) if t.unpaired_units() == Some(unpaired_units.as_slice())
        ));
        assert!(
            host.host_snapshot_cache.as_ref().unwrap().cached_bytes() > 0,
            "HostSnapshotCache must cache built snapshot chunks"
        );

        // 2. Gen 7 raw compact probe: ZERO LZ4, ZERO Gen 8 tags, identical decoded state.
        let mut p7 = RawCompactPeer::connect(
            port,
            3,
            "ProbeGen7",
            "snap-v8-doc",
            "pw-v8-snap",
            sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
            sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
            true,
            true,
            true,
            true,
        );
        let mut p7_pal_snap = false;
        let mut p7_merge_ops = 0usize;
        let mut p7_styles: BTreeMap<(usize, u32, u32), CellStyle> = BTreeMap::new();
        let mut p7_merges: BTreeSet<(usize, u32, u32, u32, u32, bool)> = BTreeSet::new();
        let mut p7_ops: BTreeMap<(usize, u32, u32), ValueWire> = BTreeMap::new();
        loop {
            let (flags, tag, msg) = p7.read_frame();
            assert_eq!(
                flags.unwrap_or(0) & sheetcore::wire::V3_FLAG_LZ4,
                0,
                "Gen 7 peer must NEVER receive V3_FLAG_LZ4"
            );
            assert!(
                !matches!(
                    tag,
                    Some(
                        sheetcore::sync::COMPACT_TAG_OVERLAY_PART
                            | sheetcore::sync::COMPACT_TAG_STYLE_PALETTE_DEF
                            | sheetcore::sync::COMPACT_TAG_STYLE_PALETTE_REFS
                            | sheetcore::sync::COMPACT_TAG_MERGE_SNAPSHOT
                            | sheetcore::sync::COMPACT_TAG_MERGE_OP
                    )
                ),
                "Gen 7 peer must NEVER receive Gen 8 compact tags: {tag:?}"
            );
            match msg {
                Msg::StylePaletteSnapshot { palette, items } => {
                    p7_pal_snap = true;
                    for (si, r, c, idx) in items {
                        p7_styles.insert((si, r, c), palette[idx as usize].clone());
                    }
                }
                Msg::MergeOp {
                    sheet,
                    r1,
                    c1,
                    r2,
                    c2,
                    on,
                    ..
                } => {
                    p7_merge_ops += 1;
                    p7_merges.insert((sheet, r1, c1, r2, c2, on));
                }
                Msg::SnapshotChunk { ops, last } => {
                    for o in ops {
                        p7_ops.insert((o.sheet, o.row, o.col), o.value);
                    }
                    if last {
                        break;
                    }
                }
                Msg::Snapshot { ops } => {
                    for o in ops {
                        p7_ops.insert((o.sheet, o.row, o.col), o.value);
                    }
                    break;
                }
                _ => {}
            }
        }
        assert!(p7_pal_snap, "Gen 7 peer must receive StylePaletteSnapshot");
        assert_eq!(p7_merge_ops, 12, "Gen 7 peer must receive individual MergeOp frames");
        assert_eq!(p7_styles, p8_styles, "Gen 7 and Gen 8 snapshot styles must converge identically");
        assert_eq!(p7_merges, p8_merges, "Gen 7 and Gen 8 snapshot merges must converge identically");
        assert_eq!(p7_ops, p8_ops, "Gen 7 and Gen 8 snapshot cells must converge identically");

        // 3. Real Gen 8 guest (event stream mode) & real Gen 8 guest (fast prepared handoff mode).
        let g_stream = join(4, "GuestStream".into(), "snap-v8-doc".into(), &addr, "pw-v8-snap".into()).unwrap();
        let mut gs_styles: BTreeMap<(usize, u32, u32), CellStyle> = BTreeMap::new();
        let mut gs_merges: BTreeSet<(usize, u32, u32, u32, u32, bool)> = BTreeSet::new();
        let mut gs_ops: BTreeMap<(usize, u32, u32), ValueWire> = BTreeMap::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut stream_done = false;
        while std::time::Instant::now() < deadline && !stream_done {
            match g_stream
                .events
                .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
            {
                Ok(NetEvent::Styles { items, .. }) => {
                    for (si, r, c, st) in items {
                        gs_styles.insert((si, r, c), st);
                    }
                }
                Ok(NetEvent::Merge {
                    sheet,
                    rect: (r1, c1, r2, c2),
                    on,
                    ..
                }) => {
                    gs_merges.insert((sheet, r1, c1, r2, c2, on));
                }
                Ok(NetEvent::Ops(ops)) => {
                    for o in ops {
                        gs_ops.insert((o.sheet, o.row, o.col), o.value);
                    }
                }
                Ok(NetEvent::SnapshotDone) => stream_done = true,
                Ok(_) => {}
                Err(_) => break,
            }
        }
        assert!(stream_done, "streaming Gen 8 guest must complete SnapshotDone");
        assert_eq!(gs_styles, p8_styles);
        assert_eq!(gs_merges, p8_merges);
        assert_eq!(gs_ops, p8_ops);

        let g_fast = join(5, "GuestFast".into(), "snap-v8-doc".into(), &addr, "pw-v8-snap".into()).unwrap();
        g_fast.enable_fast_snapshot_handoff();
        let Some(NetEvent::PreparedSnapshotDone(prepared)) = wait_event(&g_fast, 5000, |e| {
            matches!(e, NetEvent::PreparedSnapshotDone(_))
        }) else {
            panic!("fast Gen 8 guest must deliver PreparedSnapshotDone");
        };
        let mut fast_wb = sheetcore::Workbook::new_blank();
        let mut fast_peer = sheetcore::sync::Peer::new(5);
        prepared.install(&mut fast_wb, Some(&mut fast_peer));
        assert_eq!(
            fast_wb.sheet(0).value(0, 0),
            sheetcore::Value::Text(unpaired_text)
        );
        assert_eq!(
            fast_wb.styles.get(fast_wb.sheet(0).style_of(1, 0)),
            &st_italic
        );
        assert_eq!(
            fast_wb.styles.get(fast_wb.sheet(0).style_of(2, 1)),
            wb.styles.get(0)
        );
        assert_eq!(fast_wb.sheet(0).merges.len() + fast_wb.sheet(1).merges.len(), 12);

        // 4. Value-only edit bumps only cells_rev; seed_snapshot clears cache & bumps seed_gen.
        host.broadcast_op(Op {
            sheet: 0,
            row: 50,
            col: 0,
            value: ValueWire::Number(999.0),
            formula: None,
            ts: 800,
            site: 1,
        });
        {
            let wm = lock_unpoison(host.host_watermark.as_ref().unwrap());
            assert!(wm.cells_rev > cells_rev0, "value edit must bump cells_rev");
            assert_eq!(wm.styles_rev, styles_rev0, "value edit must NOT bump styles_rev");
            assert_eq!(wm.merges_rev, merges_rev0, "value edit must NOT bump merges_rev");
            assert_eq!(wm.seed_gen, seed0);
        }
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
        assert_eq!(
            host.host_snapshot_cache.as_ref().unwrap().cached_bytes(),
            0,
            "seed_snapshot must clear HostSnapshotCache"
        );
        assert!(
            lock_unpoison(host.host_watermark.as_ref().unwrap()).seed_gen > seed0,
            "seed_snapshot must bump seed_gen"
        );

        g_stream.shutdown();
        g_fast.shutdown();
        drop((p8, p7));
        host.shutdown();
    }

    #[test]
    fn gen8_host_and_gen7_guest_full_bidirectional_interop_snapshot_overlay_merges_and_utf16() {
        let _env = crate::test_env::TestEnv::new("gen8-gen7-full-bidir-interop");
        let (host, port) = host_for_test(1, "Host", "interop-doc", "pw-interop");
        let addr = format!("127.0.0.1:{port}");

        // Part A: Gen 8 Host + mixed room (Gen 7 compact peer + Gen 8 compact probe + real Gen 8 guest)
        let mut wb = sheetcore::Workbook::new_blank();
        wb.sheet_mut(0).name = "财务明细".into();
        let def_patch = sheetcore::tx::DefinedNamesPatch::prepare(
            &wb,
            &sheetcore::tx::DefinedNameIntent::Define {
                name: "TaxRate".into(),
                scope: None,
                formula: "0.13".into(),
            },
        )
        .expect("prepare TaxRate");
        let _ = def_patch.apply(&mut wb, true);
        let init_u16 = vec![0xD800u16, b'I' as u16, b'N' as u16];
        wb.sheet_mut(0).set(
            1,
            1,
            sheetcore::Cell {
                value: sheetcore::Value::Text(sheetcore::model::CellText::from_utf16(
                    init_u16.clone(),
                )),
                formula: None,
            },
        );
        for r in 2..36u32 {
            wb.sheet_mut(0).set(
                r,
                0,
                sheetcore::Cell {
                    value: sheetcore::Value::text(format!("interop-seed-cell-payload-{r:03}")),
                    formula: None,
                },
            );
        }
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
        host.broadcast_merge(0, (0, 0, 0, 2), true);
        host.broadcast_merge(0, (0, 3, 0, 5), true);
        wb.sheet_mut(0).merges.push((0, 0, 0, 2));
        wb.sheet_mut(0).merges.push((0, 3, 0, 5));
        if let Some(sh) = &host.shift_host {
            let (overlay_rev, save_gen, overlay_tag) = {
                let w = lock_unpoison(host.host_watermark.as_ref().unwrap());
                (w.overlay_rev, w.save_gen, w.current_overlay_tag())
            };
            sh.store_seeded_overlay_with_wb(
                overlay_rev,
                save_gen,
                overlay_tag,
                CellShiftOverlay::capture(&wb),
                &wb,
            );
        }

        // 1. Connect Gen 7 compact raw peer and inspect snapshot + overlay frames.
        let mut g7 = RawCompactPeer::connect(
            port,
            2,
            "Gen7Guest",
            "interop-doc",
            "pw-interop",
            sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
            sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
            true,
            true,
            true,
            true,
        );
        let mut g7_overlay_hex_bytes: Vec<u8> = Vec::new();
        let mut g7_saw_init_u16 = false;
        let mut g7_merges = 0usize;
        loop {
            let (flags, tag, msg) = g7.read_frame();
            assert_eq!(
                flags.unwrap_or(0) & sheetcore::wire::V3_FLAG_LZ4,
                0,
                "Gen 7 snapshot must never set V3_FLAG_LZ4"
            );
            assert!(
                !matches!(
                    tag,
                    Some(
                        sheetcore::sync::COMPACT_TAG_OVERLAY_PART
                            | sheetcore::sync::COMPACT_TAG_STYLE_PALETTE_DEF
                            | sheetcore::sync::COMPACT_TAG_STYLE_PALETTE_REFS
                            | sheetcore::sync::COMPACT_TAG_MERGE_SNAPSHOT
                            | sheetcore::sync::COMPACT_TAG_MERGE_OP
                    )
                ),
                "Gen 7 snapshot must never receive Gen 8 tags: {tag:?}"
            );
            match msg {
                Msg::CellShiftOverlayPart { data, raw_data, .. } => {
                    assert!(raw_data.is_empty(), "Gen 7 overlay must use legacy hex data, not raw_data");
                    assert!(!data.is_empty(), "Gen 7 overlay hex data must be non-empty");
                    g7_overlay_hex_bytes.extend(
                        hex::decode(&data).expect("valid Gen 7 overlay hex"),
                    );
                }
                Msg::MergeOp { .. } => g7_merges += 1,
                Msg::SnapshotChunk { ops, last } => {
                    for o in ops {
                        if o.row == 1
                            && o.col == 1
                            && matches!(o.value, ValueWire::Text(ref t) if t.unpaired_units() == Some(init_u16.as_slice()))
                        {
                            g7_saw_init_u16 = true;
                        }
                    }
                    if last {
                        break;
                    }
                }
                Msg::Snapshot { ops } => {
                    for o in ops {
                        if o.row == 1
                            && o.col == 1
                            && matches!(o.value, ValueWire::Text(ref t) if t.unpaired_units() == Some(init_u16.as_slice()))
                        {
                            g7_saw_init_u16 = true;
                        }
                    }
                    break;
                }
                _ => {}
            }
        }
        assert!(g7_saw_init_u16, "Gen 7 guest must receive exact unpaired UTF-16 cell");
        assert_eq!(g7_merges, 2, "Gen 7 guest must receive both merges");
        let g7_overlay: CellShiftOverlay =
            serde_json::from_slice(&g7_overlay_hex_bytes).expect("Gen 7 overlay must decode");
        assert!(g7_overlay.wire_valid(), "Gen 7 overlay must be valid");
        assert!(
            wait_event(&host, 4000, |e| matches!(
                e,
                NetEvent::ProtocolUpgradeNotice {
                    negotiation: sheetcore::sync::ProtocolNegotiation::UpgradeRecommended {
                        local_gen: sheetcore::sync::PROTOCOL_GEN_CURRENT,
                        peer_gen: sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
                        ..
                    },
                    ..
                }
            ))
            .is_some(),
            "host must surface UpgradeRecommended for Gen 7 guest"
        );

        // 2. Connect Gen 8 compact raw probe + real Gen 8 guest; verify binary 0x0A overlay.
        let mut g8_probe = RawCompactPeer::connect(
            port,
            3,
            "Gen8Probe",
            "interop-doc",
            "pw-interop",
            sheetcore::sync::PROTOCOL_GEN_CURRENT,
            sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
            true,
            true,
            true,
            true,
        );
        let mut g8_saw_bin_overlay_tag = false;
        let mut g8_overlay_raw_bytes: Vec<u8> = Vec::new();
        loop {
            let (_, tag, msg) = g8_probe.read_frame();
            if tag == Some(sheetcore::sync::COMPACT_TAG_OVERLAY_PART) {
                g8_saw_bin_overlay_tag = true;
            }
            match msg {
                Msg::CellShiftOverlayPart { data, raw_data, .. } => {
                    assert!(data.is_empty(), "Gen 8 overlay must use raw_data instead of hex");
                    assert!(!raw_data.is_empty());
                    g8_overlay_raw_bytes.extend(raw_data);
                }
                Msg::Snapshot { .. } | Msg::SnapshotChunk { last: true, .. } => break,
                _ => {}
            }
        }
        assert!(g8_saw_bin_overlay_tag, "Gen 8 probe must receive 0x0A binary overlay part");
        assert_eq!(g8_overlay_raw_bytes, g7_overlay_hex_bytes, "Gen 8 binary and Gen 7 hex overlays must be byte-identical");

        let g8_real = join(4, "Gen8Real".into(), "interop-doc".into(), &addr, "pw-interop".into()).unwrap();
        let mut g8_real_got_overlay = false;
        let mut g8_real_got_u16 = false;
        let mut g8_real_done = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline && !g8_real_done {
            match g8_real
                .events
                .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
            {
                Ok(NetEvent::CellShiftOverlay { overlay, .. }) => {
                    assert!(overlay.wire_valid());
                    g8_real_got_overlay = true;
                }
                Ok(NetEvent::Ops(ops)) => {
                    if ops.iter().any(|o| {
                        o.row == 1
                            && o.col == 1
                            && matches!(o.value, ValueWire::Text(ref t) if t.unpaired_units() == Some(init_u16.as_slice()))
                    }) {
                        g8_real_got_u16 = true;
                    }
                }
                Ok(NetEvent::SnapshotDone) => g8_real_done = true,
                Ok(_) => {}
                Err(_) => break,
            }
        }
        assert!(g8_real_done && g8_real_got_overlay && g8_real_got_u16);
        assert!(wait_event(&host, 4000, |e| matches!(e, NetEvent::PeerJoined(4, ..))).is_some());

        // 3. Live Host -> both Gen 7 & Gen 8: UTF-16 batch + live MergeOp.
        let host_live_u16 = vec![0xDC00u16, b'H' as u16];
        let mut host_batch: Vec<Op> = (0..12u32)
            .map(|i| Op {
                sheet: 0,
                row: 40 + i,
                col: 0,
                value: ValueWire::Text(format!("host-live-batch-item-{i:02}").into()),
                formula: None,
                ts: 200 + u64::from(i),
                site: 1,
            })
            .collect();
        host_batch.push(Op {
            sheet: 0,
            row: 2,
            col: 2,
            value: ValueWire::Text(sheetcore::model::CellText::from_utf16(
                host_live_u16.clone(),
            )),
            formula: None,
            ts: 220,
            site: 1,
        });
        host.broadcast_ops(host_batch);
        host.broadcast_merge(0, (10, 0, 10, 2), true);

        let mut g7_got_host_u16 = false;
        let mut g7_got_host_merge = false;
        for _ in 0..24 {
            if g7_got_host_u16 && g7_got_host_merge {
                break;
            }
            let (flags, tag, msg) = g7.read_frame();
            assert_eq!(flags.unwrap_or(0) & sheetcore::wire::V3_FLAG_LZ4, 0);
            assert_ne!(tag, Some(sheetcore::sync::COMPACT_TAG_MERGE_OP));
            match msg {
                Msg::Op(o) if o.row == 2 && o.col == 2 => {
                    assert!(matches!(o.value, ValueWire::Text(ref t) if t.unpaired_units() == Some(host_live_u16.as_slice())));
                    g7_got_host_u16 = true;
                }
                Msg::Ops { ops } | Msg::SnapshotChunk { ops, .. } => {
                    if ops.iter().any(|o| {
                        o.row == 2
                            && o.col == 2
                            && matches!(o.value, ValueWire::Text(ref t) if t.unpaired_units() == Some(host_live_u16.as_slice()))
                    }) {
                        g7_got_host_u16 = true;
                    }
                }
                Msg::MergeOp {
                    r1: 10,
                    c1: 0,
                    r2: 10,
                    c2: 2,
                    on: true,
                    ..
                } => g7_got_host_merge = true,
                _ => {}
            }
        }
        assert!(g7_got_host_u16 && g7_got_host_merge);

        let mut g8_probe_got_compact_ops_u16 = false;
        let mut g8_probe_got_0e_merge = false;
        for _ in 0..24 {
            if g8_probe_got_compact_ops_u16 && g8_probe_got_0e_merge {
                break;
            }
            let (_, tag, msg) = g8_probe.read_frame();
            match msg {
                Msg::Ops { ops } | Msg::SnapshotChunk { ops, .. }
                    if ops.iter().any(|o| {
                        o.row == 2
                            && o.col == 2
                            && matches!(o.value, ValueWire::Text(ref t) if t.unpaired_units() == Some(host_live_u16.as_slice()))
                    }) =>
                {
                    assert!(
                        matches!(
                            tag,
                            Some(
                                sheetcore::sync::COMPACT_TAG_OPS
                                    | sheetcore::sync::COMPACT_TAG_SNAPSHOT_CHUNK
                            )
                        ),
                        "Gen 8 batch with unpaired UTF-16 must stay compact (value_tag=6), not downgrade to JSON; got tag={tag:?}"
                    );
                    g8_probe_got_compact_ops_u16 = true;
                }
                Msg::MergeOp {
                    r1: 10,
                    c1: 0,
                    r2: 10,
                    c2: 2,
                    on: true,
                    ..
                } => {
                    assert_eq!(
                        tag,
                        Some(sheetcore::sync::COMPACT_TAG_MERGE_OP),
                        "Gen 8 live MergeOp must encode via 0x0E"
                    );
                    g8_probe_got_0e_merge = true;
                }
                _ => {}
            }
        }
        assert!(g8_probe_got_compact_ops_u16 && g8_probe_got_0e_merge);

        // 4. Live Gen 7 guest -> Host & Gen 8 real guest (Op + MergeOp).
        g7.send_msg(&Msg::Op(Op {
            sheet: 0,
            row: 3,
            col: 3,
            value: ValueWire::Number(707.0),
            formula: None,
            ts: 300,
            site: 2,
        }));
        g7.send_msg(&Msg::MergeOp {
            site: 2,
            sheet: 0,
            ts: 301,
            r1: 11,
            c1: 0,
            r2: 11,
            c2: 2,
            on: true,
        });
        assert!(wait_event(&host, 4000, |e| matches!(
            e,
            NetEvent::Ops(ops) if ops.iter().any(|o| o.row == 3 && o.col == 3 && o.value == ValueWire::Number(707.0))
        ))
        .is_some());
        assert!(wait_event(&host, 4000, |e| matches!(
            e,
            NetEvent::Merge { rect: (11, 0, 11, 2), on: true, .. }
        ))
        .is_some());
        assert!(wait_event(&g8_real, 4000, |e| matches!(
            e,
            NetEvent::Merge { rect: (11, 0, 11, 2), on: true, .. }
        ))
        .is_some());

        // 5. Live Gen 8 real guest -> Host & Gen 7 guest (UTF-16 Op + MergeOp).
        let g8_live_u16 = vec![0xD83Du16, b'G' as u16];
        g8_real.broadcast_ops(vec![Op {
            sheet: 0,
            row: 4,
            col: 4,
            value: ValueWire::Text(sheetcore::model::CellText::from_utf16(
                g8_live_u16.clone(),
            )),
            formula: None,
            ts: 400,
            site: 4,
        }]);
        g8_real.broadcast_merge(0, (12, 0, 12, 3), true);
        assert!(wait_event(&host, 4000, |e| matches!(
            e,
            NetEvent::Ops(ops) if ops.iter().any(|o| o.row == 4 && o.col == 4 && matches!(o.value, ValueWire::Text(ref t) if t.unpaired_units() == Some(g8_live_u16.as_slice())))
        ))
        .is_some());
        let mut g7_got_g8_u16 = false;
        let mut g7_got_g8_merge = false;
        for _ in 0..24 {
            if g7_got_g8_u16 && g7_got_g8_merge {
                break;
            }
            let (flags, tag, msg) = g7.read_frame();
            assert_eq!(flags.unwrap_or(0) & sheetcore::wire::V3_FLAG_LZ4, 0);
            assert_ne!(tag, Some(sheetcore::sync::COMPACT_TAG_MERGE_OP));
            match msg {
                Msg::Op(o) if o.row == 4 && o.col == 4 => {
                    assert!(matches!(o.value, ValueWire::Text(ref t) if t.unpaired_units() == Some(g8_live_u16.as_slice())));
                    g7_got_g8_u16 = true;
                }
                Msg::Ops { ops } | Msg::SnapshotChunk { ops, .. } => {
                    if ops.iter().any(|o| {
                        o.row == 4
                            && o.col == 4
                            && matches!(o.value, ValueWire::Text(ref t) if t.unpaired_units() == Some(g8_live_u16.as_slice()))
                    }) {
                        g7_got_g8_u16 = true;
                    }
                }
                Msg::MergeOp {
                    r1: 12,
                    c1: 0,
                    r2: 12,
                    c2: 3,
                    on: true,
                    ..
                } => g7_got_g8_merge = true,
                _ => {}
            }
        }
        assert!(g7_got_g8_u16 && g7_got_g8_merge);

        g8_real.shutdown();
        drop((g7, g8_probe));
        host.shutdown();

        // Part B: Mock Gen 7 compact TCP Host <-> Real Gen 8 join() Guest.
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let mock_port = listener.local_addr().unwrap().port();
        let expected_u16_b = vec![0xD801u16, b'B' as u16];
        let expected_u16_b_srv = expected_u16_b.clone();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut w = BufWriter::new(stream.try_clone().unwrap());
            let mut r = BufReader::new(stream);
            let salt = [11u8; 16];
            let room_salt = [13u8; 16];
            let rk = sheetcore::wire::RoomKey::derive("pw-g7-host", &room_salt);
            let challenge = Msg::ChallengeSalt {
                nonce: 777,
                salt: sheetcore::wire::b64_encode(&salt),
                room_salt: sheetcore::wire::b64_encode(&room_salt),
                protocol_gen: sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
                min_protocol_gen: sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
            };
            write_line(&mut w, &serde_json::to_string(&challenge).unwrap()).unwrap();
            let mut sess = sheetcore::wire::Session::host_side(&rk, &salt);
            let hello_line = read_line_bounded(&mut r, MAX_PREAUTH_LINE)
                .unwrap()
                .expect("Hello");
            let hello: Msg = serde_json::from_str(&sess.open(&hello_line).unwrap()).unwrap();
            assert!(matches!(
                hello,
                Msg::Hello {
                    protocol_gen: sheetcore::sync::PROTOCOL_GEN_CURRENT,
                    min_protocol_gen: sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
                    binary_v3: true,
                    compact_v3: true,
                    ..
                }
            ));
            let welcome = Msg::Welcome {
                site: 9,
                doc: "g7-doc".into(),
                peers: vec![(1, "Gen7Host".into(), 1)],
                protocol_gen: sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
                min_protocol_gen: sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
                delta_sync: false,
                clock: 1,
                batch_ops: true,
                cell_shifts: true,
                room_tx: true,
                full_tx_overlay: true,
                conditional_paste: true,
                reorder_tx: true,
                table_image_sync: true,
                pivot_sync: true,
                validation_sync: true,
                table_filter_sync: true,
                sort_permutation: true,
                structural_ack: true,
                thread_changes: true,
                palette_styles: true,
                room_id: "g7-room".into(),
                watermark: 1,
                structure_revision: 0,
                binary_v3: true,
                compact_v3: true,
                acked_op_ts: 0,
            };
            write_line(&mut w, &sess.seal(&serde_json::to_string(&welcome).unwrap())).unwrap();
            let snap_raw = sheetcore::sync::encode_snapshot_ref_compact(&[]);
            let mut scratch = Vec::new();
            sess.seal_compact_binary_with_codec_into(
                &snap_raw,
                sheetcore::wire::WireCompression::Deflate,
                &mut scratch,
            );
            write_binary_frame(&mut w, &scratch).unwrap();

            let mut saw_u16 = false;
            let mut saw_merge = false;
            for _ in 0..32 {
                if saw_u16 && saw_merge {
                    break;
                }
                let frame = read_wire_frame(&mut r, MAX_LINE, true)
                    .unwrap()
                    .expect("guest frame");
                let WireFrame::Binary(body) = frame else {
                    panic!("Gen 8 guest talking to Gen 7 compact host must use binary v3");
                };
                let flags = body[0];
                assert_eq!(
                    flags & sheetcore::wire::V3_FLAG_LZ4,
                    0,
                    "Gen 8 guest must NEVER send V3_FLAG_LZ4 to a Gen 7 host"
                );
                let msg = match sess.open_binary_frame_owned(body).unwrap() {
                    sheetcore::wire::DecodedWireFrame::Text(plain) => {
                        serde_json::from_str::<Msg>(&plain).unwrap()
                    }
                    sheetcore::wire::DecodedWireFrame::Compact(raw) => {
                        let tag = raw[0];
                        assert!(
                            tag <= 0x09,
                            "Gen 8 guest must NEVER send Gen 8 compact tag 0x{tag:02X} to Gen 7 host"
                        );
                        let m = sheetcore::sync::decode_msg_compact(&raw).unwrap();
                        if matches!(m, Msg::Op(ref o) if o.row == 5 && o.col == 5)
                            || matches!(m, Msg::Ops { ref ops } if ops.iter().any(|o| o.row == 5 && o.col == 5))
                        {
                            assert_eq!(
                                tag,
                                sheetcore::sync::COMPACT_TAG_JSON,
                                "Gen 8 guest must isolate unpaired UTF-16 into JSON fallback for Gen 7 host"
                            );
                        }
                        m
                    }
                };
                match msg {
                    Msg::Op(o) if o.row == 5 && o.col == 5 => {
                        assert!(matches!(o.value, ValueWire::Text(ref t) if t.unpaired_units() == Some(expected_u16_b_srv.as_slice())));
                        saw_u16 = true;
                    }
                    Msg::Ops { ops } => {
                        if ops.iter().any(|o| {
                            o.row == 5
                                && o.col == 5
                                && matches!(o.value, ValueWire::Text(ref t) if t.unpaired_units() == Some(expected_u16_b_srv.as_slice()))
                        }) {
                            saw_u16 = true;
                        }
                    }
                    Msg::MergeOp {
                        r1: 15,
                        c1: 0,
                        r2: 15,
                        c2: 2,
                        on: true,
                        ..
                    } => saw_merge = true,
                    _ => {}
                }
            }
            assert!(saw_u16 && saw_merge, "Gen 7 host must decode Gen 8 guest UTF-16 op and MergeOp");
        });

        let g8_to_g7 = join(
            9,
            "Gen8Guest".into(),
            "g7-doc".into(),
            &format!("127.0.0.1:{mock_port}"),
            "pw-g7-host".into(),
        )
        .unwrap();
        let mut saw_notice = false;
        let mut saw_snap = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline && !(saw_notice && saw_snap) {
            match g8_to_g7
                .events
                .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
            {
                Ok(NetEvent::ProtocolUpgradeNotice { negotiation, .. }) => {
                    assert!(negotiation.is_upgrade_recommended());
                    saw_notice = true;
                }
                Ok(NetEvent::SnapshotDone) => saw_snap = true,
                Ok(_) => {}
                Err(_) => break,
            }
        }
        assert!(saw_notice && saw_snap);

        let mut guest_batch: Vec<Op> = (0..30u32)
            .map(|i| Op {
                sheet: 0,
                row: 100 + i,
                col: 0,
                value: ValueWire::Text(format!("g8-to-g7-compressible-payload-{i:03}").into()),
                formula: None,
                ts: 500 + u64::from(i),
                site: 9,
            })
            .collect();
        guest_batch.push(Op {
            sheet: 0,
            row: 5,
            col: 5,
            value: ValueWire::Text(sheetcore::model::CellText::from_utf16(expected_u16_b)),
            formula: None,
            ts: 550,
            site: 9,
        });
        g8_to_g7.broadcast_ops(guest_batch);
        g8_to_g7.broadcast_merge(0, (15, 0, 15, 2), true);
        server.join().expect("mock Gen 7 host must succeed");
        g8_to_g7.shutdown();
    }

    #[test]
    fn host_lock_release_stays_strictly_fifo_before_lock_ok_under_bulk_traffic() {
        let _env = crate::test_env::TestEnv::new("lock-release-fifo-before-lock-ok");
        let (host, port) = host_for_test(1, "Host", "lock-fifo-doc", "pw-lock-fifo");

        let mut peer_a = RawCompactPeer::connect(
            port,
            2,
            "PeerA",
            "lock-fifo-doc",
            "pw-lock-fifo",
            sheetcore::sync::PROTOCOL_GEN_CURRENT,
            sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
            true,
            true,
            true,
            true,
        );
        loop {
            let (_, _, msg) = peer_a.read_frame();
            if matches!(msg, Msg::Snapshot { .. } | Msg::SnapshotChunk { last: true, .. }) {
                break;
            }
        }
        assert!(wait_event(&host, 4000, |e| matches!(e, NetEvent::PeerJoined(2, ..))).is_some());

        let mut peer_b = RawCompactPeer::connect(
            port,
            3,
            "PeerB",
            "lock-fifo-doc",
            "pw-lock-fifo",
            sheetcore::sync::PROTOCOL_GEN_CURRENT,
            sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
            true,
            true,
            true,
            true,
        );
        loop {
            let (_, _, msg) = peer_b.read_frame();
            if matches!(msg, Msg::Snapshot { .. } | Msg::SnapshotChunk { last: true, .. }) {
                break;
            }
        }
        assert!(wait_event(&host, 4000, |e| matches!(e, NetEvent::PeerJoined(3, ..))).is_some());

        // 1. PeerA acquires initial lock at (0, 1, 1); drain LockOk on both peers.
        peer_a.send_msg(&Msg::LockReq {
            site: 2,
            name: "PeerA".into(),
            sheet: 0,
            row: 1,
            col: 1,
        });
        for p in [&mut peer_a, &mut peer_b] {
            let mut got = false;
            for _ in 0..16 {
                let (_, _, msg) = p.read_frame();
                if matches!(msg, Msg::LockOk { site: 2, sheet: 0, row: 1, col: 1, .. }) {
                    got = true;
                    break;
                }
            }
            assert!(got, "both peers must observe initial LockOk(2, 1, 1)");
        }

        // 2. Flood bulk lane with large cell batches, then move PeerA's lock (1,1) -> (2,2).
        // Evicted LockRelease(2, 1, 1) MUST arrive strictly BEFORE LockOk(2, 2, 2) on BOTH peers.
        for batch_idx in 0..12u32 {
            let ops: Vec<Op> = (0..400u32)
                .map(|i| Op {
                    sheet: 0,
                    row: 100 + batch_idx * 400 + i,
                    col: 0,
                    value: ValueWire::Text(format!("bulk-paste-load-{batch_idx}-{i:04}").into()),
                    formula: None,
                    ts: 1000 + u64::from(batch_idx) * 400 + u64::from(i),
                    site: 1,
                })
                .collect();
            host.broadcast_ops(ops);
        }
        peer_a.send_msg(&Msg::LockReq {
            site: 2,
            name: "PeerA".into(),
            sheet: 0,
            row: 2,
            col: 2,
        });

        #[derive(Debug, PartialEq, Eq)]
        enum LockEvt {
            Release(u32, u32, u32),
            Ok(u32, u32, u32),
        }

        let read_lock_events = |peer: &mut RawCompactPeer, target_count: usize| -> Vec<LockEvt> {
            let mut evts = Vec::new();
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while evts.len() < target_count && std::time::Instant::now() < deadline {
                let (_, _, msg) = peer.read_frame();
                match msg {
                    Msg::LockRelease { site, row, col, .. } => {
                        evts.push(LockEvt::Release(site, row, col));
                    }
                    Msg::LockOk { site, row, col, .. } => {
                        evts.push(LockEvt::Ok(site, row, col));
                    }
                    _ => {}
                }
            }
            evts
        };

        let expected_move = vec![LockEvt::Release(2, 1, 1), LockEvt::Ok(2, 2, 2)];
        assert_eq!(
            read_lock_events(&mut peer_a, 2),
            expected_move,
            "requester PeerA must receive evicted LockRelease strictly before new LockOk"
        );
        assert_eq!(
            read_lock_events(&mut peer_b, 2),
            expected_move,
            "observer PeerB must receive evicted LockRelease strictly before new LockOk"
        );

        // 3. Host acquires (5,5), floods bulk ops, moves to (6,6), releases (6,6), and PeerA
        // immediately acquires (6,6). Observer PeerB must see exact FIFO transitions without inversion.
        host.request_lock(0, 5, 5, "Host");
        assert_eq!(
            read_lock_events(&mut peer_b, 1),
            vec![LockEvt::Ok(1, 5, 5)]
        );
        for batch_idx in 0..8u32 {
            let ops: Vec<Op> = (0..400u32)
                .map(|i| Op {
                    sheet: 0,
                    row: 6000 + batch_idx * 400 + i,
                    col: 0,
                    value: ValueWire::Text(format!("bulk-paste-load2-{batch_idx}-{i:04}").into()),
                    formula: None,
                    ts: 10_000 + u64::from(batch_idx) * 400 + u64::from(i),
                    site: 1,
                })
                .collect();
            host.broadcast_ops(ops);
        }
        host.request_lock(0, 6, 6, "Host");
        host.release_lock(0, 6, 6);
        peer_a.send_msg(&Msg::LockReq {
            site: 2,
            name: "PeerA".into(),
            sheet: 0,
            row: 6,
            col: 6,
        });
        assert_eq!(
            read_lock_events(&mut peer_b, 5),
            vec![
                LockEvt::Release(1, 5, 5),
                LockEvt::Ok(1, 6, 6),
                LockEvt::Release(1, 6, 6),
                LockEvt::Release(2, 2, 2),
                LockEvt::Ok(2, 6, 6),
            ],
            "host move + release + peer re-acquire must remain strictly FIFO under bulk traffic"
        );

        drop((peer_a, peer_b));
        host.shutdown();
    }

    #[test]
    fn host_periodic_lease_loop_evicts_expired_snapshot_cache_entries() {
        let _env = crate::test_env::TestEnv::new("host-snap-cache-periodic-evict");
        let (host, port) = host_for_test(1, "Host", "cache-evict-doc", "pw-evict");
        let addr = format!("127.0.0.1:{port}");

        let mut wb = sheetcore::Workbook::new_blank();
        for r in 0..120u32 {
            wb.sheet_mut(0).set(
                r,
                0,
                sheetcore::Cell {
                    value: sheetcore::Value::text(format!("cached-chunk-row-{r:04}")),
                    formula: None,
                },
            );
        }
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

        // 1) First Gen 8 guest populates HostSnapshotCache (with ZERO edit locks held).
        let g1 = join(2, "G1".into(), "cache-evict-doc".into(), &addr, "pw-evict".into()).unwrap();
        g1.enable_fast_snapshot_handoff();
        let Some(NetEvent::PreparedSnapshotDone(snap1)) =
            wait_event(&g1, 6000, |e| matches!(e, NetEvent::PreparedSnapshotDone(_)))
        else {
            panic!("first guest must receive PreparedSnapshotDone");
        };
        assert_eq!(snap1.sheets[0].len(), 120);
        let cache = host.host_snapshot_cache.as_ref().expect("host snapshot cache");
        assert!(
            cache.cached_bytes() > 0,
            "HostSnapshotCache must hold cached snapshot chunks after guest join"
        );
        assert!(
            lock_unpoison(host.host_locks.as_ref().unwrap()).is_empty(),
            "test verifies periodic cache eviction runs even when no edit locks are held"
        );
        g1.shutdown();

        // 2) Configure short TTL + short periodic lease sweep interval; the background 5s lease
        //    loop must invoke `evict_expired()` and reclaim cached snapshot bytes to 0.
        cache.set_ttl_for_test(Duration::from_millis(40));
        host.set_lease_sweep_interval_for_test(Duration::from_millis(15));
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while cache.cached_bytes() > 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            cache.cached_bytes(),
            0,
            "host periodic lease loop must call HostSnapshotCache::evict_expired() and reclaim expired entries"
        );

        // 3) A subsequent guest still joins cleanly and rebuilds fresh cached chunks.
        cache.set_ttl_for_test(Duration::from_secs(120));
        let g2 = join(3, "G2".into(), "cache-evict-doc".into(), &addr, "pw-evict".into()).unwrap();
        g2.enable_fast_snapshot_handoff();
        let Some(NetEvent::PreparedSnapshotDone(snap2)) =
            wait_event(&g2, 6000, |e| matches!(e, NetEvent::PreparedSnapshotDone(_)))
        else {
            panic!("second guest after cache eviction must receive PreparedSnapshotDone");
        };
        assert_eq!(snap2.sheets[0].len(), 120);
        assert!(cache.cached_bytes() > 0);

        g2.shutdown();
        host.shutdown();
    }
}

#[cfg(test)]
pub(crate) fn bench_collab_hotpaths(wm_entries: u32, peers: usize) -> (f64, f64, usize) {
    let mut wm = HostWatermark::default();
    for i in 0..wm_entries {
        wm.seq += 1;
        let key = (0, i, 0);
        wm.op_seqs.insert_cow(key, wm.seq);
        wm.op_log.push(wm.seq, key);
        wm.style_seqs.insert_cow(key, wm.seq);
        wm.style_log.push(wm.seq, key);
    }
    let t_wm = std::time::Instant::now();
    let cloned = wm.clone();
    let wm_clone_ms = t_wm.elapsed().as_secs_f64() * 1000.0;
    std::hint::black_box(cloned.seq);

    let key = sheetcore::wire::RoomKey::derive_with_iters("bench", b"salt", 1);
    let mut sessions: Vec<_> = (0..peers)
        .map(|i| sheetcore::wire::Session::host_side(&key, &i.to_le_bytes()))
        .collect();
    let mut payload = String::with_capacity(65_536);
    payload.push_str(r#"{"Op":{"ops":["#);
    for i in 0..800 {
        if i > 0 {
            payload.push(',');
        }
        payload.push_str(&format!(
            r#"{{"s":0,"r":{i},"c":1,"v":{{"N":{i}.5}},"ts":{i},"site":1}}"#
        ));
    }
    payload.push_str("]}}");

    let t_seal = std::time::Instant::now();
    let mut total_bytes = 0usize;
    let prepared = sheetcore::wire::prepare_payload(&payload, true);
    let mut scratch = Vec::with_capacity(prepared.payload_len() + 64);
    for s in &mut sessions {
        s.seal_prepared_binary_into(&prepared, &mut scratch);
        std::hint::black_box(scratch.as_slice());
        total_bytes += scratch.len();
    }
    let seal_ms = t_seal.elapsed().as_secs_f64() * 1000.0;
    (wm_clone_ms, seal_ms, total_bytes)
}
