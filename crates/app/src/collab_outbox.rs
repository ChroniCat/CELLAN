//! 文档/会话级协作发件箱（`CollabOutbox`）与统一主动退出状态类型（M5.4）。
//!
//! 本模块与顶层 UI 宿主完全解耦（零反向耦合）：
//! - 所有可协作本地变更在**提交点**立即签发单调递增 Lamport 时间戳与不可变载荷，再按严格 FIFO 压入队列；
//! - 帧排空（每帧上限 [`COLLAB_OUTBOX_FRAME_BUDGET`] = 8,192 条）仅消费已定序的不可变分片，
//!   绝不在后续帧重新读取活表或补签时间戳，从而从结构上保证 **提交序 ≡ CRDT 序 ≡ 发送序**；
//! - 每条分片显式绑定 `(doc_uid, session_id)`，在切标签、停靠、断开或重连时拦截并丢弃失配分片，
//!   杜绝跨文档/跨会话串扰。

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use sheetcore::style::CellStyle;
use sheetcore::transform::CoordTransform;
use sheetcore::sync::{LIVE_OP_BATCH, Op, STYLE_PALETTE_CHUNK_ITEMS, SheetMetaKind};

/// 单帧协作发件箱最大发送预算（16 × `LIVE_OP_BATCH` = 8,192 条操作，供 M5.5 阈值边界回归直接引用）。
pub(crate) const COLLAB_OUTBOX_FRAME_BUDGET: usize = 16 * LIVE_OP_BATCH;

/// Per-frame wall-clock slice for the frame-loop outbox drain (F06). Commit-time drains
/// in the same window are charged against it; the first chunk is always sent.
pub(crate) const COLLAB_OUTBOX_FRAME_TIME_BUDGET: Duration = Duration::from_millis(3);

#[cfg(test)]
thread_local! {
    static FRAME_TIME_BUDGET_OVERRIDE: std::cell::Cell<Option<Duration>> =
        const { std::cell::Cell::new(None) };
}

/// The frame drain time slice. Unit tests keep the count-only budget (wall-clock limits
/// are not deterministic in debug builds) unless they opt in with
/// [`set_frame_time_budget_for_test`].
pub(crate) fn outbox_frame_time_budget() -> Option<Duration> {
    #[cfg(test)]
    {
        FRAME_TIME_BUDGET_OVERRIDE.with(|c| c.get())
    }
    #[cfg(not(test))]
    {
        Some(COLLAB_OUTBOX_FRAME_TIME_BUDGET)
    }
}

#[cfg(test)]
pub(crate) fn set_frame_time_budget_for_test(budget: Option<Duration>) {
    FRAME_TIME_BUDGET_OVERRIDE.with(|c| c.set(budget));
}

/// Soft pending-op threshold at which `CollabOutbox` and offline rejoin queues
/// run coordinate-preserving in-order coalescing (F32).
pub(crate) const COLLAB_OUTBOX_COMPACT_OPS: usize = 250_000;
/// Hard pending-op cap after coalescing. Exceeding this cap NEVER silently drops
/// chunks; instead the document transitions explicitly to offline local mode (F32).
pub(crate) const COLLAB_OUTBOX_MAX_OPS: usize = 2_000_000;

#[cfg(test)]
thread_local! {
    static OUTBOX_CAPACITY_LIMITS_OVERRIDE: std::cell::Cell<Option<(usize, usize)>> =
        const { std::cell::Cell::new(None) };
}

pub(crate) fn outbox_capacity_limits() -> (usize, usize) {
    #[cfg(test)]
    {
        OUTBOX_CAPACITY_LIMITS_OVERRIDE
            .with(|c| c.get())
            .unwrap_or((COLLAB_OUTBOX_COMPACT_OPS, COLLAB_OUTBOX_MAX_OPS))
    }
    #[cfg(not(test))]
    {
        (COLLAB_OUTBOX_COMPACT_OPS, COLLAB_OUTBOX_MAX_OPS)
    }
}

#[cfg(test)]
pub(crate) fn set_outbox_capacity_limits_for_test(limits: Option<(usize, usize)>) {
    OUTBOX_CAPACITY_LIMITS_OVERRIDE.with(|c| c.set(limits));
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OutboxCapacityOutcome {
    Ok,
    Compacted { removed_ops: usize },
    Overflowed { pending_ops: usize, max_ops: usize },
}

/// 五类主动退出路径共用的每会话有界排空超时上限（网络发送队列 + 访客等待宿主确认）。
pub(crate) const DEFAULT_EXIT_FLUSH_TIMEOUT: Duration = Duration::from_secs(2);

/// 五类主动退出协作会话路径。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SessionExitReason {
    /// 关闭当前活动标签页。
    CloseActiveTab,
    /// 关闭后台停靠标签页。
    CloseBackgroundTab,
    /// 用户主动离开协作房间 / 取消共享。
    LeaveRoom,
    /// 关闭主应用窗口或更新重启。
    CloseWindow,
    /// 返回主页、新建文档或打开新文件替换当前会话。
    NavigateOrSwitchDoc,
}

/// 主动退出协作会话时的结构化交付结果（绝不静默伪装成功）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DeliveryFlushOutcome {
    /// 当前文档未连接协作会话。
    NoSession,
    /// 发件箱及网络写队列已刷出。访客另等单元格水位和样式回执。
    /// 合并和普通元数据没有单独的宿主回执，仅保证本机写出，不表示对端已应用或保存。
    Delivered,
    /// 在有界超时窗口内未能完成网络排空或宿主确认。
    TimedOut { remaining_ops: usize },
    /// 连接已断开或在排空/等待确认期间发生断线。
    Disconnected,
    /// 排空或等待确认期间写入被宿主仲裁/租约冲突拒绝。
    Rejected,
}

/// 单次主动退出状态机的结构化诊断报告。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SessionExitReport {
    pub(crate) doc_uid: u64,
    pub(crate) reason: SessionExitReason,
    pub(crate) outcome: DeliveryFlushOutcome,
    pub(crate) drained_outbox_ops: usize,
    pub(crate) remaining_outbox_ops: usize,
    pub(crate) elapsed: Duration,
}

/// 已在提交点捕获、不可变的协作发送载荷。
#[derive(Clone, Debug)]
pub(crate) enum OutboxPayload {
    /// 提交点已签发单调 Lamport 时间戳与 `authored_input` 快照的 CRDT 单元格操作分片。
    Cells(Vec<Arc<Op>>),
    /// 提交点已解析的样式表分片。
    Styles {
        sheet: usize,
        items: Vec<(u32, u32, CellStyle)>,
    },
    /// 提交点已捕获的工作表元数据同步载荷。
    SheetMeta {
        sheet: usize,
        kind: SheetMetaKind,
    },
    /// 提交点已捕获的合并区域同步载荷。
    Merge {
        sheet: usize,
        rect: (u32, u32, u32, u32),
        on: bool,
    },
}

impl OutboxPayload {
    /// 该载荷包含的逻辑操作条数（用于帧预算计量与超时残余统计）。
    pub(crate) fn op_count(&self) -> usize {
        match self {
            Self::Cells(ops) => ops.len(),
            Self::Styles { items, .. } => items.len().max(1),
            Self::SheetMeta { .. } | Self::Merge { .. } => 1,
        }
    }

    pub(crate) fn cell_op_count(&self) -> usize {
        match self {
            Self::Cells(ops) => ops.len(),
            Self::Styles { .. } | Self::SheetMeta { .. } | Self::Merge { .. } => 0,
        }
    }
}

fn shifted_cell(cell: &Op, names: &[String], shift: &CoordTransform) -> bool {
    let sheet = shift.target_sheet();
    (cell.sheet == sheet && shift.map_cell(cell.row, cell.col) != Some((cell.row, cell.col)))
        || cell.formula.as_ref().is_some_and(|f| {
            names.get(sheet).zip(names.get(cell.sheet)).is_some_and(|(target, own)|
                shift.rewrite_formula(f, target, own) != f.as_ref())
        })
}

pub(crate) type MovedFlag = ((u32, u32), Option<(u32, u32)>, bool);

fn shifted_meta_point(kind: &SheetMetaKind, shift: &CoordTransform) -> bool {
    use SheetMetaKind::*;
    match kind {
        Note { row, col, .. } | Hyperlink { row, col, .. } | Thread { row, col, .. }
        | ThreadChange { row, col, .. } | ThreadReply { row, col, .. }
        | ThreadResolve { row, col, .. } => shift.map_cell(*row, *col) != Some((*row, *col)),
        _ => false,
    }
}

/// Rebase queued metadata with the same axis and bounds as the workbook.
/// Thread compare-and-set snapshots also carry their own cell coordinates.
/// 单元格批注、超链接、讨论和忽略错误跟随所在单元格。返回 `None` 表示该元数据不挂在单元格上。
fn shift_cell_meta(
    kind: &mut SheetMetaKind,
    map: impl Fn(u32, u32) -> Option<(u32, u32)>,
) -> Option<bool> {
    use SheetMetaKind::*;
    let follow = |row: &mut u32, col: &mut u32| {
        map(*row, *col).map(|next| (*row, *col) = next).is_some()
    };
    Some(match kind {
        Note { row, col, .. } | Hyperlink { row, col, .. }
        | ThreadReply { row, col, .. } | ThreadResolve { row, col, .. } => follow(row, col),
        Thread { row, col, thread } => {
            if !follow(row, col) { return Some(false); }
            if let Some(t) = thread { (t.r, t.c) = (*row, *col); }
            true
        }
        ThreadChange { row, col, before, after, before_note, legacy_note } => {
            if !follow(row, col) { return Some(false); }
            for t in [before, after].into_iter().flatten() { (t.r, t.c) = (*row, *col); }
            for n in [before_note, legacy_note].into_iter().flatten() { (n.r, n.c) = (*row, *col); }
            true
        }
        IgnoredErrors(items) => {
            items.retain_mut(|(row, col, _)| follow(row, col));
            !items.is_empty()
        }
        _ => return None,
    })
}

fn shift_meta(kind: &mut SheetMetaKind, shift: &CoordTransform) -> bool {
    use SheetMetaKind::*;
    let rows = shift.axis() == sheetcore::refs::Axis::Row;
    let map = |v: &mut u32| {
        let Some(next) = shift.map_index(*v) else { return false };
        *v = next;
        true
    };
    let map_cell = |r, c| {
        if rows { Some((shift.map_index(r)?, c)) } else { Some((r, shift.map_index(c)?)) }
    };
    if let Some(kept) = shift_cell_meta(kind, map_cell) {
        return kept;
    }
    match kind {
        ColWidths(items) | RowHeights(items) => {
            items.retain_mut(|(index, _)| map(index));
            !items.is_empty()
        }
        RowHeightsAuto(items) => {
            items.retain_mut(|(index, _, _)| map(index));
            !items.is_empty()
        }
        HiddenRows(items) | HiddenCols(items) => {
            items.retain_mut(|(index, _)| map(index));
            !items.is_empty()
        }
        Freeze(Some((r, c))) => {
            let boundary = if rows { r } else { c };
            let remove = |b: u32, at, n| if b > at { b.saturating_sub(n).max(at) } else { b };
            let insert = |b: u32, at, n| if b > at { b.saturating_add(n).min(shift.axis_limit() - 1) } else { b };
            *boundary = match *shift {
                CoordTransform::AxisShift { at, n, delete: true, .. } => remove(*boundary, at, n),
                CoordTransform::AxisShift { at, n, .. } => insert(*boundary, at, n),
                CoordTransform::AxisPermute { from, n, at, .. } => insert(remove(*boundary, from, n), at, n),
                CoordTransform::MultiInsert { .. } => return false,
            };
            true
        }
        AutoFilter { range: Some((r, c, bottom, right)) } => {
            if rows && shift.map_index(*r).is_none() { return false; }
            let (a, b) = if rows { (r, bottom) } else { (c, right) };
            let Some(range) = shift.map_range(*a, *b) else { return false };
            (*a, *b) = range;
            true
        }
        // Table/worksheet filters and Gen 6 CAS/non-coordinate peer-equality metadata
        // are host-arbitrated or worksheet-level and do not shift by local coordinates.
        TableFilter { .. }
        | SheetFilter { .. }
        | SheetTab(_)
        | Freeze(None)
        | AutoFilter { range: None }
        | PageSetup { .. }
        | Outline { .. }
        | Sparklines { .. }
        | TabColor { .. }
        | Scenarios { .. }
        | SheetView { .. }
        | SheetProtection { .. }
        | WorkbookProtection { .. }
        | ClearOpenPassword { .. }
        | CalcSettings { .. }
        | ExternalLinks { .. }
        | ExternalSources { .. }
        | LegacyArrays { .. }
        // Cell-anchored metadata was handled by `shift_cell_meta`.
        | Note { .. }
        | Hyperlink { .. }
        | Thread { .. }
        | ThreadChange { .. }
        | ThreadReply { .. }
        | ThreadResolve { .. }
        | IgnoredErrors(_) => true,
    }
}

/// 已提交的坐标变化如何改写排队中的编辑。
struct Rebase<'a> {
    sheet: usize,
    map_cell: &'a dyn Fn(u32, u32) -> Option<(u32, u32)>,
    /// `(公式, 所在工作表名)`，不受影响时返回 `None`。
    rewrite: &'a dyn Fn(&str, &str) -> Option<String>,
    map_merge: &'a dyn Fn((u32, u32, u32, u32)) -> Option<(u32, u32, u32, u32)>,
    shift_meta: &'a dyn Fn(&mut SheetMetaKind) -> bool,
}

/// 绑定到具体 `(doc_uid, session_id)` 与提交序号 `commit_seq` 的队列分片。
///
/// 所有字段对 `collab_outbox.rs` 外严格私有，外部模块在编译期无法伪造、篡改或绕开定序入队。
#[derive(Clone, Debug)]
pub(crate) struct OutboxChunk {
    doc_uid: u64,
    session_id: String,
    commit_seq: u64,
    payload: OutboxPayload,
    before_styles: Vec<Option<CellStyle>>,
}

#[cfg(test)]
impl OutboxChunk {
    pub(crate) fn commit_seq(&self) -> u64 {
        self.commit_seq
    }
}

/// 单次排空步骤的计量报告。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct DrainStepReport {
    pub(crate) dispatched_chunks: usize,
    pub(crate) dispatched_ops: usize,
    pub(crate) dropped_mismatched_chunks: usize,
    pub(crate) dropped_mismatched_ops: usize,
    pub(crate) remaining_ops: usize,
    pub(crate) stopped_by_transport: bool,
    /// The per-frame time slice ran out. Unlike `stopped_by_transport` the transport is
    /// healthy and the untouched tail simply waits for the next frame.
    pub(crate) stopped_by_deadline: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingDelegatedCoverage {
    doc_uid: u64,
    session_id: String,
    generation: u64,
    cell_ack_clock: Option<u64>,
}

/// 单文档协作发件箱：严格 FIFO 缓冲提交点已定序的不可变载荷，并按 `(doc_uid, session_id)` 隔离。
#[derive(Default)]
pub(crate) struct CollabOutbox {
    chunks: VecDeque<OutboxChunk>,
    next_commit_seq: u64,
    /// Last delegated cell batch that must have reached the host before Saved.
    required_batch_ack: u64,
    /// Newest timestamp among the cells queued or sent so far.
    newest_cell_ts: u64,
    /// Multi-frame delegated coverage waiting for queued chunks of `(doc_uid, session_id)` to drain.
    pending_delegated_coverage: Option<PendingDelegatedCoverage>,
    /// `(doc_uid, doc_gen)` up to which everything the room lacks waits here to be sent again
    /// after a reconnect.
    offline_coverage: Option<(u64, u64)>,
    deny_baseline: Option<u64>,
    /// O(1) mirror of `chunks.iter().map(op_count).sum()` (F32).
    pending_ops: usize,
    /// Last soft limit and queue size for the next opportunistic compaction.
    /// The hard limit always forces a fresh compaction before refusing more work.
    compact_at: Option<(usize, usize)>,
    /// Active UI frame's pre-phase2 drain allowance `(ops_used, time_used)` (F06).
    /// Set by `begin_frame_window()` at the start of `run_frame` and consumed by
    /// `drain_collab_outbox_frame()`, so commits in phase 1 or pre-drain phase 2
    /// share the single per-frame op & time budget instead of double-draining.
    frame_window_budget: Option<(usize, Duration)>,
    guest_session: Option<String>,
    rejoin_meta: Vec<(u64, crate::cell_shift::OutboxCoord, usize, SheetMetaKind)>,
    #[cfg(test)]
    dispatched_cell_log: Vec<(u64, usize, u32, u32, u64)>,
}

impl CollabOutbox {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    fn alloc_commit_seq(&mut self) -> u64 {
        self.next_commit_seq = self.next_commit_seq.saturating_add(1);
        self.next_commit_seq
    }

    pub(crate) fn require_batch_ack(&mut self, ts: u64) {
        self.required_batch_ack = self.required_batch_ack.max(ts);
    }

    pub(crate) fn batch_ack_satisfied(&self, acked: u64) -> bool {
        acked >= self.required_batch_ack
    }

    pub(crate) fn required_batch_ack(&self) -> u64 {
        self.required_batch_ack
    }

    pub(crate) fn note_cells_sent(&mut self, ts: u64) {
        self.newest_cell_ts = self.newest_cell_ts.max(ts);
    }

    pub(crate) fn newest_cell_ts(&self) -> u64 {
        self.newest_cell_ts
    }

    pub(crate) fn confirm_saved_batches(&mut self) {
        self.required_batch_ack = 0;
    }

    /// True while `self` holds queued chunks for a covered delegated edit at `(doc_uid, doc_gen, session_id)`.
    pub(crate) fn has_pending_delegated_coverage(
        &self,
        doc_uid: u64,
        doc_gen: u64,
        session_id: &str,
    ) -> bool {
        !self.chunks.is_empty()
            && self.pending_delegated_coverage.as_ref().is_some_and(|p| {
                p.doc_uid == doc_uid && p.generation == doc_gen && p.session_id == session_id
            })
    }

    /// Stage delegated receipt coverage for chunks currently queued in `self`, preserving the
    /// highest required `cell_ack_clock` across chained multi-frame commits in the same session.
    pub(crate) fn stage_delegated_coverage(
        &mut self,
        doc_uid: u64,
        session_id: &str,
        doc_gen: u64,
        cell_ack_clock: Option<u64>,
    ) {
        if self.chunks.is_empty() {
            return;
        }
        let merged_clock = match self.pending_delegated_coverage.as_ref() {
            Some(prev) if prev.doc_uid == doc_uid && prev.session_id == session_id => {
                match (prev.cell_ack_clock, cell_ack_clock) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                }
            }
            _ => cell_ack_clock,
        };
        self.pending_delegated_coverage = Some(PendingDelegatedCoverage {
            doc_uid,
            session_id: session_id.to_owned(),
            generation: doc_gen,
            cell_ack_clock: merged_clock,
        });
    }

    /// Keep staged outbox coverage aligned across non-edit `doc_gen` bumps (e.g. theme/recalc).
    pub(crate) fn advance_pending_delegated_coverage_gen(
        &mut self,
        doc_uid: u64,
        prev_gen: u64,
        next_gen: u64,
    ) {
        if let Some(pending) = self.pending_delegated_coverage.as_mut()
            && pending.doc_uid == doc_uid
            && pending.generation == prev_gen
        {
            pending.generation = next_gen;
        }
        if self.offline_coverage == Some((doc_uid, prev_gen)) {
            self.offline_coverage = Some((doc_uid, next_gen));
        }
    }

    pub(crate) fn stage_offline_coverage(&mut self, doc_uid: u64, doc_gen: u64) {
        self.offline_coverage = Some((doc_uid, doc_gen));
    }

    pub(crate) fn has_offline_coverage(&self, doc_uid: u64, doc_gen: u64) -> bool {
        self.offline_coverage == Some((doc_uid, doc_gen))
    }

    /// Covered edits still queued for any session of this document.
    pub(crate) fn has_staged_coverage(&self, doc_uid: u64, doc_gen: u64) -> bool {
        self.pending_delegated_coverage
            .as_ref()
            .is_some_and(|p| p.doc_uid == doc_uid && p.generation == doc_gen)
    }

    pub(crate) fn clear_pending_delegated_coverage(&mut self) {
        self.pending_delegated_coverage = None;
        self.offline_coverage = None;
    }

    /// Consume staged delegated coverage once all queued chunks for `(doc_uid, session_id)` have
    /// been handed to the live transport without error.
    pub(crate) fn take_completed_delegated_coverage(
        &mut self,
        doc_uid: u64,
        session_id: &str,
    ) -> Option<(u64, Option<u64>)> {
        if !self.chunks.is_empty() {
            return None;
        }
        let matches = self
            .pending_delegated_coverage
            .as_ref()
            .is_some_and(|p| p.doc_uid == doc_uid && p.session_id == session_id);
        if matches {
            let p = self.pending_delegated_coverage.take()?;
            Some((p.generation, p.cell_ack_clock))
        } else {
            self.pending_delegated_coverage = None;
            None
        }
    }

    /// Includes transactions already dispatched during this UI turn.
    pub(crate) fn latest_commit_seq(&self) -> u64 {
        self.next_commit_seq
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }

    /// The first matching style chunk must fit whole, including after stale chunks
    /// are discarded. Cell chunks can be split by drain_matching.
    pub(crate) fn first_frame_cost(&self, doc_uid: u64, session_id: &str) -> usize {
        let first = self.chunks.iter().find(|c| c.doc_uid == doc_uid && c.session_id == session_id);
        match first.map(|c| &c.payload) {
            Some(OutboxPayload::Styles { items, .. }) => items.len().max(1),
            _ => 1,
        }
    }

    #[allow(dead_code)]
    pub(crate) fn pending_chunks(&self) -> usize {
        self.chunks.len()
    }

    /// 队列中尚未发往传输层的全部逻辑操作总数（O(1) 增量计数，F32）。
    pub(crate) fn pending_ops(&self) -> usize {
        debug_assert_eq!(
            self.pending_ops,
            self.chunks.iter().map(|c| c.payload.op_count()).sum::<usize>(),
            "CollabOutbox::pending_ops counter drifted from its chunks"
        );
        self.pending_ops
    }

    /// Recount after bulk rewrites that may drop or shrink chunks (already O(chunks)).
    fn recount_pending_ops(&mut self) {
        self.pending_ops = self.chunks.iter().map(|c| c.payload.op_count()).sum();
    }

    /// Coalesces repeated edits to the same coordinates inside contiguous runs of the
    /// same `(doc_uid, session_id)` and payload family without ever crossing a `SheetMeta`
    /// or `Merge` barrier or reordering surviving ops (F32).
    ///
    /// - Contiguous `Cells` runs keep only the latest `Op` per `(sheet, row, col)` at its
    ///   original latest position, preserving strict monotonic Lamport `ts`, `commit_seq`
    ///   order, and CRDT LWW convergence.
    /// - Contiguous `Styles` runs on the same sheet keep the earliest pre-edit baseline
    ///   (`before_styles`) paired with the latest style at its latest position so rejoin
    ///   CAS checks stay exact.
    /// - Strictly consecutive `Merge` chunks for the identical `(sheet, rect)` keep the
    ///   latest `on` state.
    pub(crate) fn compact_in_order(&mut self) -> usize {
        #[cfg(test)]
        m5p2b_history::SCANS.with(|v| v.set(v.get() + 1));
        use std::collections::HashMap;
        if self.chunks.len() <= 1 && self.pending_ops <= 1 {
            return 0;
        }
        let before_ops = self.pending_ops;
        let len = self.chunks.len();
        let mut i = 0usize;
        while i < len {
            let doc_uid = self.chunks[i].doc_uid;
            let session_id = self.chunks[i].session_id.clone();
            match &self.chunks[i].payload {
                OutboxPayload::Cells(_) => {
                    let mut j = i + 1;
                    while j < len
                        && self.chunks[j].doc_uid == doc_uid
                        && self.chunks[j].session_id == session_id
                        && matches!(self.chunks[j].payload, OutboxPayload::Cells(_))
                    {
                        j += 1;
                    }
                    let mut last_pos: HashMap<(usize, u32, u32), (usize, usize)> = HashMap::new();
                    let mut total = 0usize;
                    for ci in i..j {
                        if let OutboxPayload::Cells(ops) = &self.chunks[ci].payload {
                            total += ops.len();
                            for (oi, op) in ops.iter().enumerate() {
                                last_pos.insert((op.sheet, op.row, op.col), (ci, oi));
                            }
                        }
                    }
                    if last_pos.len() < total {
                        for ci in i..j {
                            if let OutboxPayload::Cells(ops) = &mut self.chunks[ci].payload {
                                let mut oi = 0usize;
                                ops.retain(|op| {
                                    let keep =
                                        last_pos.get(&(op.sheet, op.row, op.col)) == Some(&(ci, oi));
                                    oi += 1;
                                    keep
                                });
                            }
                        }
                    }
                    i = j;
                }
                OutboxPayload::Styles { sheet, .. } => {
                    let sheet = *sheet;
                    let mut j = i + 1;
                    while j < len
                        && self.chunks[j].doc_uid == doc_uid
                        && self.chunks[j].session_id == session_id
                        && matches!(self.chunks[j].payload, OutboxPayload::Styles { sheet: s, .. } if s == sheet)
                    {
                        j += 1;
                    }
                    let mut latest: HashMap<(u32, u32), (Option<CellStyle>, (usize, usize))> =
                        HashMap::new();
                    let mut total = 0usize;
                    for ci in i..j {
                        if let OutboxPayload::Styles { items, .. } = &self.chunks[ci].payload {
                            let befores = &self.chunks[ci].before_styles;
                            total += items.len();
                            for (ii, &(r, c, _)) in items.iter().enumerate() {
                                let before = befores.get(ii).cloned().flatten();
                                latest
                                    .entry((r, c))
                                    .and_modify(|e| e.1 = (ci, ii))
                                    .or_insert((before, (ci, ii)));
                            }
                        }
                    }
                    if latest.len() < total {
                        for ci in i..j {
                            let chunk = &mut self.chunks[ci];
                            if let OutboxPayload::Styles { items, .. } = &mut chunk.payload {
                                let old_items = std::mem::take(items);
                                let old_before = std::mem::take(&mut chunk.before_styles);
                                let mut old_before_iter = old_before.into_iter();
                                let mut next_items = Vec::with_capacity(old_items.len());
                                let mut next_before = Vec::with_capacity(old_items.len());
                                for (ii, (r, c, after)) in old_items.into_iter().enumerate() {
                                    let _ = old_before_iter.next();
                                    if let Some((first_before, pos)) = latest.get_mut(&(r, c))
                                        && *pos == (ci, ii)
                                    {
                                        next_items.push((r, c, after));
                                        next_before.push(first_before.take());
                                    }
                                }
                                *items = next_items;
                                chunk.before_styles = next_before;
                            }
                        }
                    }
                    i = j;
                }
                OutboxPayload::Merge { .. } | OutboxPayload::SheetMeta { .. } => {
                    i += 1;
                }
            }
        }
        // Coalesce strictly consecutive identical-rect Merge chunks for the same session.
        let mut compacted: VecDeque<OutboxChunk> = VecDeque::with_capacity(self.chunks.len());
        for chunk in std::mem::take(&mut self.chunks) {
            let empty = match &chunk.payload {
                OutboxPayload::Cells(ops) => ops.is_empty(),
                OutboxPayload::Styles { items, .. } => items.is_empty(),
                OutboxPayload::Merge { .. } | OutboxPayload::SheetMeta { .. } => false,
            };
            if empty {
                continue;
            }
            if let OutboxPayload::Merge { sheet, rect, .. } = chunk.payload
                && let Some(prev) = compacted.back()
                && prev.doc_uid == chunk.doc_uid
                && prev.session_id == chunk.session_id
                && matches!(
                    prev.payload,
                    OutboxPayload::Merge { sheet: ps, rect: pr, .. } if ps == sheet && pr == rect
                )
            {
                compacted.pop_back();
            }
            compacted.push_back(chunk);
        }
        self.chunks = compacted;
        self.recount_pending_ops();
        before_ops.saturating_sub(self.pending_ops)
    }

    /// Checks pending-op count against `(compact_threshold, max_ops)` in O(1) on the
    /// common path, runs coordinate-preserving compaction when needed, and reports
    /// `Overflowed` (never silently dropping chunks) if still over `max_ops` (F32).
    pub(crate) fn enforce_capacity(
        &mut self,
        compact_threshold: usize,
        max_ops: usize,
    ) -> OutboxCapacityOutcome {
        if self.pending_ops <= max_ops {
            if self.pending_ops <= compact_threshold {
                self.compact_at = None;
                return OutboxCapacityOutcome::Ok;
            }
            if self.compact_at.is_some_and(|(threshold, next)| {
                compact_threshold == threshold && self.pending_ops < next
            }) {
                return OutboxCapacityOutcome::Ok;
            }
        }
        let removed_ops = self.compact_in_order();
        // Distinct edits are common. Require proportional growth before
        // re-indexing the queue again after a low-yield scan.
        self.compact_at = (self.pending_ops > compact_threshold).then(|| {
            let step = (self.pending_ops / 8).max(1);
            (compact_threshold, self.pending_ops.saturating_add(step))
        });
        if self.pending_ops > max_ops {
            OutboxCapacityOutcome::Overflowed {
                pending_ops: self.pending_ops,
                max_ops,
            }
        } else {
            OutboxCapacityOutcome::Compacted { removed_ops }
        }
    }

    fn push_back_chunk(&mut self, chunk: OutboxChunk) {
        if self.compact_at.is_some_and(|(threshold, _)| {
            self.pending_ops <= threshold || self.chunks.back().is_none_or(|last| {
                last.doc_uid != chunk.doc_uid || last.session_id != chunk.session_id
            })
        }) {
            self.compact_at = None;
        }
        self.pending_ops += chunk.payload.op_count();
        self.chunks.push_back(chunk);
    }

    /// Starts a UI frame budget window so commits during phase 1 / early phase 2
    /// share one op + time allowance with the phase-2 `drain_collab_outbox_frame` (F06).
    pub(crate) fn begin_frame_window(&mut self) {
        self.frame_window_budget = Some((0, Duration::ZERO));
    }

    /// Peeks `(ops_used, time_used)` within the active pre-drain frame window, if any.
    pub(crate) fn peek_frame_window(&self) -> Option<(usize, Duration)> {
        self.frame_window_budget
    }

    /// Consumes and closes the active pre-drain frame window at the phase-2 frame drain.
    pub(crate) fn take_frame_window(&mut self) -> Option<(usize, Duration)> {
        self.frame_window_budget.take()
    }

    /// Records ops & time spent by a commit-time drain in the active pre-drain frame window (F06).
    pub(crate) fn note_immediate_drain(&mut self, ops: usize, spent: Duration) {
        if let Some((used_ops, used_time)) = self.frame_window_budget.as_mut() {
            *used_ops = used_ops.saturating_add(ops);
            *used_time = used_time.saturating_add(spent);
        }
    }

    /// 队列中尚未发往传输层的单元格操作总数。
    #[allow(dead_code)]
    pub(crate) fn pending_cell_ops(&self) -> usize {
        self.chunks.iter().map(|c| c.payload.cell_op_count()).sum()
    }

    /// 队列中归属指定 `(doc_uid, session_id)` 的待发送操作数。
    #[allow(dead_code)]
    pub(crate) fn pending_ops_for(&self, doc_uid: u64, session_id: &str) -> usize {
        self.chunks
            .iter()
            .filter(|c| c.doc_uid == doc_uid && c.session_id == session_id)
            .map(|c| c.payload.op_count())
            .sum()
    }

    /// 压入已在提交点通过 `Peer::local_set*` 签发好单调 Lamport `ts` 的不可变单元格操作批次。
    ///
    /// 返回本次提交分配的单调递增 `commit_seq`（空批次返回 `0`）。
    pub(crate) fn enqueue_cells(
        &mut self,
        doc_uid: u64,
        session_id: &str,
        ops: Vec<Arc<Op>>,
    ) -> u64 {
        if ops.is_empty() {
            return 0;
        }
        debug_assert!(
            ops.windows(2).all(|w| w[0].ts < w[1].ts || w[0].ts == u64::MAX),
            "CollabOutbox::enqueue_cells requires commit-time monotonically increasing Lamport timestamps"
        );
        self.note_cells_sent(ops.last().map_or(0, |op| op.ts));
        let commit_seq = self.alloc_commit_seq();
        let mut iter = ops.into_iter();
        loop {
            let batch: Vec<Arc<Op>> = iter.by_ref().take(LIVE_OP_BATCH).collect();
            if batch.is_empty() {
                break;
            }
            self.push_back_chunk(OutboxChunk {
                doc_uid,
                session_id: session_id.to_owned(),
                commit_seq,
                payload: OutboxPayload::Cells(batch),
                before_styles: Vec::new(),
            });
        }
        commit_seq
    }

    /// 压入已在提交点解析完毕的样式更新批次。
    pub(crate) fn enqueue_styles(
        &mut self,
        doc_uid: u64,
        session_id: &str,
        sheet: usize,
        items: Vec<(u32, u32, CellStyle)>,
    ) -> u64 {
        if items.is_empty() {
            return 0;
        }
        let commit_seq = self.alloc_commit_seq();
        let mut iter = items.into_iter();
        loop {
            let batch: Vec<(u32, u32, CellStyle)> =
                iter.by_ref().take(STYLE_PALETTE_CHUNK_ITEMS).collect();
            if batch.is_empty() {
                break;
            }
            let before_styles = vec![None; batch.len()];
            self.push_back_chunk(OutboxChunk {
                doc_uid,
                session_id: session_id.to_owned(),
                commit_seq,
                payload: OutboxPayload::Styles {
                    sheet,
                    items: batch,
                },
                before_styles,
            });
        }
        commit_seq
    }

    /// 压入携带改前样式基线的样式更新批次（断线回收至离线补发队列时可精确执行 CAS 冲突检测）。
    pub(crate) fn enqueue_styles_with_before(
        &mut self,
        doc_uid: u64,
        session_id: &str,
        sheet: usize,
        items: Vec<(u32, u32, CellStyle, CellStyle)>,
    ) -> u64 {
        if items.is_empty() {
            return 0;
        }
        let commit_seq = self.alloc_commit_seq();
        let mut iter = items.into_iter();
        loop {
            let mut batch: Vec<(u32, u32, CellStyle)> = Vec::new();
            let mut before: Vec<Option<CellStyle>> = Vec::new();
            for (r, c, b, a) in iter.by_ref().take(STYLE_PALETTE_CHUNK_ITEMS) {
                batch.push((r, c, a));
                before.push(Some(b));
            }
            if batch.is_empty() {
                break;
            }
            self.push_back_chunk(OutboxChunk {
                doc_uid,
                session_id: session_id.to_owned(),
                commit_seq,
                payload: OutboxPayload::Styles {
                    sheet,
                    items: batch,
                },
                before_styles: before,
            });
        }
        commit_seq
    }

    /// 压入已在提交点捕获的元数据更新。
    pub(crate) fn enqueue_sheet_meta(
        &mut self,
        doc_uid: u64,
        session_id: &str,
        sheet: usize,
        kind: SheetMetaKind,
    ) -> u64 {
        let commit_seq = self.alloc_commit_seq();
        self.push_back_chunk(OutboxChunk {
            doc_uid,
            session_id: session_id.to_owned(),
            commit_seq,
            payload: OutboxPayload::SheetMeta { sheet, kind },
            before_styles: Vec::new(),
        });
        commit_seq
    }

    /// 压入已在提交点捕获的合并区域变更。
    pub(crate) fn enqueue_merge(
        &mut self,
        doc_uid: u64,
        session_id: &str,
        sheet: usize,
        rect: (u32, u32, u32, u32),
        on: bool,
    ) -> u64 {
        let commit_seq = self.alloc_commit_seq();
        self.push_back_chunk(OutboxChunk {
            doc_uid,
            session_id: session_id.to_owned(),
            commit_seq,
            payload: OutboxPayload::Merge { sheet, rect, on },
            before_styles: Vec::new(),
        });
        commit_seq
    }

    /// 按严格 FIFO 排空匹配 `(doc_uid, session_id)` 的分片：
    /// - 遇到不匹配当前 `(doc_uid, session_id)` 的残留分片时直接丢弃（绝不向错误文档/会话发送）；
    /// - `budget = Some(COLLAB_OUTBOX_FRAME_BUDGET)` 用于帧循环按预算分帧发送；
    /// - `budget = None` 用于停靠标签或主动退出时全量排空；
    /// - 若 `send` 返回 `Err(unsent)`（传输不可用或中断），将该分片无损放回队首并立即中止。
    pub(crate) fn drain_matching(
        &mut self,
        doc_uid: u64,
        session_id: &str,
        budget: Option<usize>,
        send: impl FnMut(OutboxPayload) -> Result<(), OutboxPayload>,
    ) -> DrainStepReport {
        self.drain_matching_until(doc_uid, session_id, budget, None, send)
    }

    /// [`Self::drain_matching`] with a soft per-frame time slice (F06). The first
    /// matching chunk is always offered so every frame makes progress; once
    /// `soft_deadline` passes, the rest stays queued in FIFO order and the report sets
    /// `stopped_by_deadline` (never `stopped_by_transport`).
    pub(crate) fn drain_matching_until(
        &mut self,
        doc_uid: u64,
        session_id: &str,
        budget: Option<usize>,
        soft_deadline: Option<std::time::Instant>,
        mut send: impl FnMut(OutboxPayload) -> Result<(), OutboxPayload>,
    ) -> DrainStepReport {
        let mut report = DrainStepReport::default();

        while let Some(front) = self.chunks.front() {
            if front.doc_uid != doc_uid || front.session_id != session_id {
                let dropped = self.chunks.pop_front().unwrap();
                self.pending_ops -= dropped.payload.op_count();
                report.dropped_mismatched_chunks += 1;
                report.dropped_mismatched_ops += dropped.payload.op_count();
                continue;
            }
            if report.dispatched_chunks > 0
                && soft_deadline.is_some_and(|end| std::time::Instant::now() >= end)
            {
                report.stopped_by_deadline = true;
                break;
            }

            if let Some(limit) = budget {
                let remaining_budget = limit.saturating_sub(report.dispatched_ops);
                if remaining_budget == 0 {
                    break;
                }
                let front_ops = front.payload.op_count();
                if front_ops > remaining_budget {
                    if matches!(front.payload, OutboxPayload::Cells(_)) {
                        let front_mut = self.chunks.front_mut().unwrap();
                        let commit_seq = front_mut.commit_seq;
                        let head_ops = match &mut front_mut.payload {
                            OutboxPayload::Cells(ops) => {
                                let tail = ops.split_off(remaining_budget);
                                std::mem::replace(ops, tail)
                            }
                            _ => unreachable!(),
                        };
                        let head_len = head_ops.len();
                        #[cfg(test)]
                        let log_len_before = self.dispatched_cell_log.len();
                        #[cfg(test)]
                        for op in &head_ops {
                            self.dispatched_cell_log
                                .push((commit_seq, op.sheet, op.row, op.col, op.ts));
                        }
                        match send(OutboxPayload::Cells(head_ops)) {
                            Ok(()) => {
                                self.pending_ops -= head_len;
                                report.dispatched_chunks += 1;
                                report.dispatched_ops += head_len;
                                break;
                            }
                            Err(unsent) => {
                                #[cfg(test)]
                                self.dispatched_cell_log.truncate(log_len_before);
                                self.chunks.push_front(OutboxChunk {
                                    doc_uid,
                                    session_id: session_id.to_owned(),
                                    commit_seq,
                                    payload: unsent,
                                    before_styles: Vec::new(),
                                });
                                report.stopped_by_transport = true;
                                break;
                            }
                        }
                    } else if report.dispatched_ops > 0 {
                        // 非单元格载荷超出本帧剩余预算且本帧已有进展，留待下一帧发送以维持严格 FIFO。
                        break;
                    }
                }
            }

            let chunk = self.chunks.pop_front().unwrap();
            let count = chunk.payload.op_count();
            self.pending_ops -= count;
            let commit_seq = chunk.commit_seq;
            #[cfg(test)]
            let log_len_before = self.dispatched_cell_log.len();
            #[cfg(test)]
            if let OutboxPayload::Cells(ops) = &chunk.payload {
                for op in ops {
                    self.dispatched_cell_log
                        .push((commit_seq, op.sheet, op.row, op.col, op.ts));
                }
            }
            let before_styles = chunk.before_styles;
            match send(chunk.payload) {
                Ok(()) => {
                    report.dispatched_chunks += 1;
                    report.dispatched_ops += count;
                }
                Err(unsent) => {
                    #[cfg(test)]
                    self.dispatched_cell_log.truncate(log_len_before);
                    self.pending_ops += unsent.op_count();
                    self.chunks.push_front(OutboxChunk {
                        doc_uid: chunk.doc_uid,
                        session_id: chunk.session_id,
                        commit_seq,
                        payload: unsent,
                        before_styles,
                    });
                    report.stopped_by_transport = true;
                    break;
                }
            }
        }

        report.remaining_ops = self.pending_ops();
        if report.dropped_mismatched_chunks > 0 {
            self.pending_delegated_coverage = None;
        }
        report
    }

    /// 记录本轮提交前传输层已观测到的拒写计数基线，供主动退出时准确区分本次提交的拒写。
    pub(crate) fn record_deny_baseline_if_unset(&mut self, deny_count: u64) {
        if self.deny_baseline.is_none() {
            self.deny_baseline = Some(deny_count);
        }
    }

    /// 消费并取出提交基线（供退出状态机在三阶段排空前快照）。
    pub(crate) fn take_deny_baseline(&mut self) -> Option<u64> {
        self.deny_baseline.take()
    }

    /// UI 侧已通过 `poll_net` 消费完拒写回滚事件且发件箱为空时，推进拒写基线避免历史拒写误报。
    pub(crate) fn acknowledge_deny_count(&mut self, deny_count: u64) {
        if self.chunks.is_empty() {
            self.deny_baseline = Some(deny_count);
        }
    }

    /// A remote structural commit has moved the wire coordinates. Only the
    /// unsubmitted tail needs rebasing. Keep each original timestamp and FIFO
    /// position, including formulas on other sheets referencing this sheet.
    pub(crate) fn shift_structural(
        &mut self, doc_uid: u64, session: &str, names: &[String], sheet: usize,
        op: &sheetcore::structural::Structural, biff8: bool,
    ) {
        self.rebase_coordinates_for_source(
            doc_uid, session, names, &CoordTransform::from_structural(sheet, op), biff8,
        );
    }

    /// Rebase queued unsubmitted cell/style/merge/meta chunks across a committed
    /// multi-interval discontiguous row deletion (applied bottom-to-top so indices
    /// match exact `RowDeleteMap` / reverse-order structural semantics).
    pub(crate) fn shift_delete_row_intervals(
        &mut self,
        doc_uid: u64,
        session: &str,
        names: &[String],
        sheet: usize,
        intervals: &[(u32, u32)],
        biff8: bool,
    ) {
        if self.chunks.is_empty() || intervals.is_empty() {
            return;
        }
        for &(lo, hi) in intervals.iter().rev() {
            let op = sheetcore::structural::Structural::DeleteRows {
                at: lo,
                n: hi - lo + 1,
            };
            self.shift_structural(doc_uid, session, names, sheet, &op, biff8);
        }
    }

    /// Rebase queued unsubmitted cell/style/merge/meta chunks across an ordered
    /// sequence of structural steps (used by reversible Gen 6 `AxisStructural` and `Subtotal`).
    pub(crate) fn shift_structural_steps(
        &mut self,
        doc_uid: u64,
        session: &str,
        names: &[String],
        sheet: usize,
        steps: &[sheetcore::structural::Structural],
        biff8: bool,
    ) {
        if self.chunks.is_empty() || steps.is_empty() {
            return;
        }
        for op in steps {
            self.shift_structural(doc_uid, session, names, sheet, op, biff8);
        }
    }

    pub(crate) fn rebase_coordinates(
        &mut self, doc_uid: u64, session: &str, names: &[String], shift: &CoordTransform,
    ) {
        self.rebase_coordinates_for_source(doc_uid, session, names, shift, false);
    }

    /// Rebase queued unsubmitted cell/style/merge/meta chunks across a committed
    /// collaborative `SheetTabPatch` (insert/rename/delete/move/duplicate/visibility).
    pub(crate) fn remap_sheet_tab(
        &mut self,
        doc_uid: u64,
        session: &str,
        pre_sheets: &[String],
        patch: &sheetcore::tx::SheetTabPatch,
        forward: bool,
    ) {
        use sheetcore::tx::SheetTabOp;
        if self.chunks.is_empty() {
            return;
        }
        let mut names: Vec<String> = pre_sheets.to_vec();
        let shift_insert = |chunks: &mut VecDeque<OutboxChunk>, at: usize| {
            for chunk in chunks.iter_mut() {
                if chunk.doc_uid != doc_uid || chunk.session_id != session {
                    continue;
                }
                match &mut chunk.payload {
                    OutboxPayload::Cells(ops) => {
                        for cell in ops.iter_mut() {
                            if cell.sheet >= at {
                                Arc::make_mut(cell).sheet += 1;
                            }
                        }
                    }
                    OutboxPayload::Styles { sheet, .. } | OutboxPayload::Merge { sheet, .. } => {
                        if *sheet >= at {
                            *sheet += 1;
                        }
                    }
                    OutboxPayload::SheetMeta { sheet, kind } => {
                        if !kind.is_workbook_level() && *sheet >= at {
                            *sheet += 1;
                        }
                    }
                }
            }
        };
        let shift_delete =
            |chunks: &mut VecDeque<OutboxChunk>, at: usize, old_name: &str, pre_order: &[String]| {
                chunks.retain_mut(|chunk| {
                    if chunk.doc_uid != doc_uid || chunk.session_id != session {
                        return true;
                    }
                    match &mut chunk.payload {
                        OutboxPayload::Cells(ops) => {
                            ops.retain_mut(|cell| {
                                if cell.sheet == at {
                                    return false;
                                }
                                if cell.sheet > at {
                                    Arc::make_mut(cell).sheet -= 1;
                                }
                                if !old_name.is_empty()
                                    && let Some(formula) =
                                        cell.sheet_deleted_formula(old_name, pre_order)
                                {
                                    Arc::make_mut(cell).formula = Some(Arc::from(formula));
                                }
                                true
                            });
                            !ops.is_empty()
                        }
                        OutboxPayload::Styles { sheet, .. } | OutboxPayload::Merge { sheet, .. } => {
                            if *sheet == at {
                                false
                            } else {
                                if *sheet > at {
                                    *sheet -= 1;
                                }
                                true
                            }
                        }
                        OutboxPayload::SheetMeta { sheet, kind } => {
                            if kind.is_workbook_level() {
                                true
                            } else if *sheet == at {
                                false
                            } else {
                                if *sheet > at {
                                    *sheet -= 1;
                                }
                                true
                            }
                        }
                    }
                });
            };
        let shift_rename = |chunks: &mut VecDeque<OutboxChunk>, old_name: &str, new_name: &str| {
            for chunk in chunks.iter_mut() {
                if chunk.doc_uid != doc_uid || chunk.session_id != session {
                    continue;
                }
                if let OutboxPayload::Cells(ops) = &mut chunk.payload {
                    for cell in ops.iter_mut() {
                        if let Some(formula) = cell.sheet_renamed_formula(old_name, new_name) {
                            Arc::make_mut(cell).formula = Some(Arc::from(formula));
                        }
                    }
                }
            }
        };
        let shift_reorder = |chunks: &mut VecDeque<OutboxChunk>, from: usize, to: usize| {
            let map = |s: usize| sheetcore::sync::remap_sheet_index_reorder(s, from, to);
            for chunk in chunks.iter_mut() {
                if chunk.doc_uid != doc_uid || chunk.session_id != session {
                    continue;
                }
                match &mut chunk.payload {
                    OutboxPayload::Cells(ops) => {
                        for cell in ops.iter_mut() {
                            let ns = map(cell.sheet);
                            if ns != cell.sheet {
                                Arc::make_mut(cell).sheet = ns;
                            }
                        }
                    }
                    OutboxPayload::Styles { sheet, .. } | OutboxPayload::Merge { sheet, .. } => {
                        *sheet = map(*sheet);
                    }
                    OutboxPayload::SheetMeta { sheet, kind } => {
                        if !kind.is_workbook_level() {
                            *sheet = map(*sheet);
                        }
                    }
                }
            }
        };

        if forward {
            for op in &patch.ops {
                match op {
                    SheetTabOp::Insert { index, sheet } => {
                        let pos = (*index).min(names.len());
                        names.insert(pos, sheet.name.clone());
                        shift_insert(&mut self.chunks, *index);
                    }
                    SheetTabOp::Delete { index, .. } => {
                        let pre_order = names.clone();
                        let old_name = if *index < names.len() {
                            names.remove(*index)
                        } else {
                            String::new()
                        };
                        shift_delete(&mut self.chunks, *index, &old_name, &pre_order);
                    }
                    SheetTabOp::Rename {
                        index,
                        old_name,
                        new_name,
                    } => {
                        if let Some(slot) = names.get_mut(*index) {
                            *slot = new_name.clone();
                        }
                        shift_rename(&mut self.chunks, old_name, new_name);
                    }
                    SheetTabOp::Move { from, to } => {
                        if *from < names.len() && *to < names.len() {
                            let item = names.remove(*from);
                            names.insert(*to, item);
                        }
                        shift_reorder(&mut self.chunks, *from, *to);
                    }
                    SheetTabOp::Duplicate { to, new_name, .. } => {
                        let pos = (*to).min(names.len());
                        names.insert(pos, new_name.clone());
                        shift_insert(&mut self.chunks, *to);
                    }
                    SheetTabOp::Visibility { .. } => {}
                }
            }
        } else {
            for op in patch.ops.iter().rev() {
                match op {
                    SheetTabOp::Insert { index, .. } => {
                        let pre_order = names.clone();
                        let old_name = if *index < names.len() {
                            names.remove(*index)
                        } else {
                            String::new()
                        };
                        shift_delete(&mut self.chunks, *index, &old_name, &pre_order);
                    }
                    SheetTabOp::Rename {
                        index,
                        old_name,
                        new_name,
                    } => {
                        if let Some(slot) = names.get_mut(*index) {
                            *slot = old_name.clone();
                        }
                        shift_rename(&mut self.chunks, new_name, old_name);
                    }
                    SheetTabOp::Move { from, to } => {
                        if *to < names.len() && *from < names.len() {
                            let item = names.remove(*to);
                            names.insert(*from, item);
                        }
                        shift_reorder(&mut self.chunks, *to, *from);
                    }
                    SheetTabOp::Visibility { .. }
                    | SheetTabOp::Delete { .. }
                    | SheetTabOp::Duplicate { .. } => {}
                }
            }
        }
        self.recount_pending_ops();
    }

    fn rebase_coordinates_for_source(
        &mut self, doc_uid: u64, session: &str, names: &[String], shift: &CoordTransform, biff8: bool,
    ) {
        let sheet = shift.target_sheet();
        let Some(target) = names.get(sheet) else { return };
        let rebase = Rebase {
            sheet,
            map_cell: &|r, c| shift.map_cell(r, c),
            rewrite: &|f, own| {
                let next = shift.rewrite_formula_for_source(f, target, own, biff8);
                (next != f).then_some(next)
            },
            map_merge: &|rect| match *shift {
                CoordTransform::AxisPermute { axis, from, n, at, .. } =>
                    sheetcore::sync::permute_axis_merge_rect(rect, axis, from, n, at),
                _ => shift.map_rect(rect).filter(|&(r, c, b, d)| r != b || c != d),
            },
            shift_meta: &|kind| {
                use SheetMetaKind::*;
                match (&*kind, shift.axis()) {
                    (ColWidths(_) | HiddenCols(_), sheetcore::refs::Axis::Row)
                    | (RowHeights(_) | RowHeightsAuto(_) | HiddenRows(_), sheetcore::refs::Axis::Col) => true,
                    _ => shift_meta(kind, shift),
                }
            },
        };
        self.rebase_chunks(doc_uid, session, names, &rebase);
    }

    /// Rebase queued unsubmitted chunks across a committed multi-block cell deletion (or its
    /// undo). Cells, styles and merges take one pass however many intervals were deleted.
    pub(crate) fn shift_band_rows(
        &mut self,
        doc_uid: u64,
        session: &str,
        names: &[String],
        patch: &sheetcore::room_tx::DeleteBandRowsPatch,
        forward: bool,
        biff8: bool,
    ) {
        let sheet = patch.target_sheet();
        let Some(target) = names.get(sheet).filter(|_| !self.chunks.is_empty()) else { return };
        let batch = patch.structural_batch(forward);
        let rebase = Rebase {
            sheet,
            map_cell: &|r, c| batch.map_coord(r, c),
            rewrite: &|f, own| batch.rewrite_formula(f, own, target, biff8),
            map_merge: &|rect| batch.map_merge_rect(rect),
            // 行高、隐藏行和冻结线属于整行，列带位移不改变它们。
            shift_meta: &|kind| match kind {
                SheetMetaKind::AutoFilter { range: Some(range) } => {
                    batch.map_merge_rect(*range).map(|next| *range = next).is_some()
                }
                _ => shift_cell_meta(kind, |r, c| batch.map_coord(r, c)).unwrap_or(true),
            },
        };
        self.rebase_chunks(doc_uid, session, names, &rebase);
    }

    fn rebase_chunks(&mut self, doc_uid: u64, session: &str, names: &[String], rebase: &Rebase<'_>) {
        let sheet = rebase.sheet;
        self.chunks.retain_mut(|chunk| {
            if chunk.doc_uid != doc_uid || chunk.session_id != session { return true; }
            match &mut chunk.payload {
                OutboxPayload::Cells(ops) => {
                    ops.retain_mut(|cell| {
                        if cell.sheet == sheet {
                            let Some(pos) = (rebase.map_cell)(cell.row, cell.col) else { return false };
                            if pos != (cell.row, cell.col) {
                                let cell = Arc::make_mut(cell);
                                (cell.row, cell.col) = pos;
                            }
                        }
                        if let Some(f) = &cell.formula && let Some(own) = names.get(cell.sheet)
                            && let Some(next) = (rebase.rewrite)(f, own)
                        {
                            Arc::make_mut(cell).formula = Some(next.into());
                        }
                        true
                    });
                    !ops.is_empty()
                }
                OutboxPayload::Styles { sheet: si, items } if *si == sheet => {
                    let mut next_items = Vec::with_capacity(items.len());
                    let mut next_before = Vec::with_capacity(chunk.before_styles.len());
                    let old_items = std::mem::take(items);
                    let mut old_before = std::mem::take(&mut chunk.before_styles).into_iter();
                    for (r, c, st) in old_items {
                        let b = old_before.next().unwrap_or(None);
                        if let Some((nr, nc)) = (rebase.map_cell)(r, c) {
                            next_items.push((nr, nc, st));
                            next_before.push(b);
                        }
                    }
                    *items = next_items;
                    chunk.before_styles = next_before;
                    !items.is_empty()
                }
                OutboxPayload::Merge { sheet: si, rect, .. } if *si == sheet => {
                    let Some(next) = (rebase.map_merge)(*rect) else { return false };
                    *rect = next;
                    true
                }
                OutboxPayload::SheetMeta { sheet: si, kind } if *si == sheet => (rebase.shift_meta)(kind),
                _ => true,
            }
        });
        self.recount_pending_ops();
    }

    pub(crate) fn intersects_shift(
        &self, doc_uid: u64, session: &str, names: &[String], shift: &CoordTransform,
    ) -> bool {
        self.chunks.iter().filter(|c| c.doc_uid == doc_uid && c.session_id == session)
            .any(|chunk| match &chunk.payload {
                OutboxPayload::Cells(ops) => ops.iter().any(|cell| shifted_cell(cell, names, shift)),
                OutboxPayload::Styles { sheet, items, .. } => *sheet == shift.target_sheet()
                    && items.iter().any(|&(r, c, _)| shift.map_cell(r, c) != Some((r, c))),
                OutboxPayload::Merge { sheet, rect, .. } => *sheet == shift.target_sheet() && shift.rect_changes(*rect),
                OutboxPayload::SheetMeta { sheet, kind } => *sheet == shift.target_sheet() && shifted_meta_point(kind, shift),
            })
    }

    /// Error flags still queued here that `shift` moves or removes: old cell, new cell, value.
    pub(crate) fn moved_error_flags(
        &self, doc_uid: u64, session: &str, shift: &CoordTransform,
    ) -> Vec<MovedFlag> {
        self.chunks
            .iter()
            .filter(|c| c.doc_uid == doc_uid && c.session_id == session)
            .filter_map(|c| match &c.payload {
                OutboxPayload::SheetMeta { sheet, kind: SheetMetaKind::IgnoredErrors(items) }
                    if *sheet == shift.target_sheet() => Some(items),
                _ => None,
            })
            .flatten()
            .map(|&(r, c, on)| ((r, c), shift.map_cell(r, c), on))
            .filter(|&(old, new, _)| new != Some(old))
            .collect()
    }

    /// Partial shifts are authoritative sparse patches. Unlike a whole-axis
    /// move, their target may already contain a different winner. Isolate just
    /// the intersecting edits for conflict recovery and keep the rest in FIFO.
    pub(crate) fn take_shift_conflicts(
        &mut self, doc_uid: u64, session: &str, names: &[String], shift: &CoordTransform,
    ) -> Vec<(OutboxPayload, Vec<Option<CellStyle>>)> {
        let sheet = shift.target_sheet();
        let touches = |r, c| shift.map_cell(r, c) != Some((r, c));
        let mut conflicts = Vec::new();
        self.chunks.retain_mut(|chunk| {
            if chunk.doc_uid != doc_uid || chunk.session_id != session { return true; }
            match &mut chunk.payload {
                OutboxPayload::Cells(ops) => {
                    let mut moved = Vec::new();
                    ops.retain(|cell| {
                        let affected = shifted_cell(cell, names, shift);
                        if affected { moved.push(cell.clone()); }
                        !affected
                    });
                    if !moved.is_empty() { conflicts.push((OutboxPayload::Cells(moved), Vec::new())); }
                    !ops.is_empty()
                }
                OutboxPayload::Styles { sheet: si, items } if *si == sheet => {
                    let mut keep_items = Vec::with_capacity(items.len());
                    let mut keep_before = Vec::with_capacity(chunk.before_styles.len());
                    let mut moved_items = Vec::new();
                    let mut moved_before = Vec::new();
                    let old_items = std::mem::take(items);
                    let mut old_before = std::mem::take(&mut chunk.before_styles).into_iter();
                    for (r, c, st) in old_items {
                        let b = old_before.next().unwrap_or(None);
                        if touches(r, c) {
                            moved_items.push((r, c, st));
                            moved_before.push(b);
                        } else {
                            keep_items.push((r, c, st));
                            keep_before.push(b);
                        }
                    }
                    *items = keep_items;
                    chunk.before_styles = keep_before;
                    if !moved_items.is_empty() {
                        conflicts.push((
                            OutboxPayload::Styles {
                                sheet,
                                items: moved_items,
                            },
                            moved_before,
                        ));
                    }
                    !items.is_empty()
                }
                OutboxPayload::Merge { sheet: si, rect, .. } if *si == sheet && shift.rect_changes(*rect) => {
                    conflicts.push((chunk.payload.clone(), Vec::new()));
                    false
                }
                // Each flag belongs to one cell and never competes with another winner.
                OutboxPayload::SheetMeta { sheet: si, kind: kind @ SheetMetaKind::IgnoredErrors(_) }
                    if *si == sheet =>
                {
                    shift_cell_meta(kind, |r, c| shift.map_cell(r, c)).unwrap_or(true)
                }
                OutboxPayload::SheetMeta { sheet: si, kind } if *si == sheet => {
                    let affected = shifted_meta_point(kind, shift);
                    if affected { conflicts.push((chunk.payload.clone(), Vec::new())); }
                    !affected
                }
                _ => true,
            }
        });
        self.recount_pending_ops();
        if !conflicts.is_empty() {
            self.pending_delegated_coverage = None;
        }
        conflicts
    }

    pub(crate) fn queued_guest_timestamps(&self, doc_uid: u64) -> std::collections::HashSet<u64> {
        let mut stamps = std::collections::HashSet::new();
        for chunk in &self.chunks {
            if chunk.doc_uid == doc_uid && self.guest_session.as_ref() == Some(&chunk.session_id)
                && let OutboxPayload::Cells(ops) = &chunk.payload
            {
                stamps.extend(ops.iter().map(|op| op.ts));
            }
        }
        stamps
    }

    /// A newly authenticated socket may become live before the UI consumes Welcome.
    /// The old queue still belongs to the previous coordinate epoch until then.
    pub(crate) fn waiting_for_welcome(&self, session_id: &str) -> bool {
        self.guest_session.as_deref().is_some_and(|old| old != session_id)
    }

    /// Preserve only unsent non-cell edits of the previously authenticated guest.
    /// Cells are recovered once, by the existing peer/ACK reconciliation.
    pub(crate) fn begin_guest_session(
        &mut self, doc_uid: u64, session_id: &str, coord: &crate::cell_shift::OutboxCoord,
    ) -> Vec<(OutboxPayload, Vec<Option<CellStyle>>)> {
        let mut unsent = Vec::new();
        if let Some(old) = self.guest_session.replace(session_id.to_owned())
            && old != session_id
        {
            self.pending_ops = 0;
            for chunk in std::mem::take(&mut self.chunks) {
                if chunk.doc_uid != doc_uid {
                    continue;
                }
                if chunk.session_id == session_id {
                    self.push_back_chunk(chunk);
                } else if chunk.session_id == old && !coord.room_id.is_empty() {
                    match chunk.payload {
                        OutboxPayload::Cells(_) => {}
                        OutboxPayload::SheetMeta { sheet, kind } => {
                            self.rejoin_meta.push((doc_uid, coord.clone(), sheet, kind));
                        }
                        payload => unsent.push((payload, chunk.before_styles)),
                    }
                }
            }
        }
        self.discard_mismatched(doc_uid, session_id);
        if self
            .pending_delegated_coverage
            .as_ref()
            .is_some_and(|p| p.doc_uid != doc_uid || p.session_id != session_id)
        {
            self.pending_delegated_coverage = None;
        }
        unsent
    }

    pub(crate) fn take_rejoin_meta(&mut self) -> Vec<(u64, crate::cell_shift::OutboxCoord, usize, SheetMetaKind)> {
        std::mem::take(&mut self.rejoin_meta)
    }

    pub(crate) fn queue_rejoin_meta(
        &mut self, doc_uid: u64, coord: crate::cell_shift::OutboxCoord, sheet: usize, kind: SheetMetaKind,
    ) {
        self.rejoin_meta.push((doc_uid, coord, sheet, kind));
    }

    /// 丢弃所有不属于 `(doc_uid, session_id)` 的残留分片，返回丢弃的逻辑操作条数。
    pub(crate) fn discard_mismatched(&mut self, doc_uid: u64, session_id: &str) -> usize {
        let mut dropped = 0usize;
        self.chunks.retain(|chunk| {
            let keep = chunk.doc_uid == doc_uid && chunk.session_id == session_id;
            if !keep {
                dropped += chunk.payload.op_count();
            }
            keep
        });
        self.pending_ops -= dropped;
        if dropped > 0 {
            self.pending_delegated_coverage = None;
        }
        if self.chunks.is_empty() {
            self.deny_baseline = None;
        }
        dropped
    }

    /// 清空全部队列分片，返回被清理的逻辑操作条数。
    pub(crate) fn clear(&mut self) -> usize {
        let dropped = self.pending_ops();
        self.chunks.clear();
        self.pending_ops = 0;
        self.compact_at = None;
        self.frame_window_budget = None;
        self.guest_session = None;
        self.required_batch_ack = 0;
        self.pending_delegated_coverage = None;
        self.offline_coverage = None;
        self.rejoin_meta.clear();
        self.deny_baseline = None;
        dropped
    }

    #[cfg(test)]
    pub(crate) fn chunks(&self) -> &VecDeque<OutboxChunk> {
        &self.chunks
    }

    #[cfg(test)]
    pub(crate) fn dispatched_cell_log(&self) -> &[(u64, usize, u32, u32, u64)] {
        &self.dispatched_cell_log
    }

    #[cfg(test)]
    pub(crate) fn clear_dispatched_log(&mut self) {
        self.dispatched_cell_log.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sheetcore::sync::{Peer, ValueWire};
    use sheetcore::{Cell, Value};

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

    #[test]
    fn m5_audit_remote_delete_drops_removed_cells_and_rewrites_cross_sheet_references() {
        let mut peer = Peer::new(1);
        let mut outbox = CollabOutbox::new();
        let removed = peer.local_set_shared(0, 1, 0, &text_cell("deleted"));
        let moved = peer.local_set_shared(0, 2, 0, &text_cell("moved"));
        let formula = peer.local_set_shared(1, 2, 0, &Cell {
            formula: Some("=Data!A3".into()), value: Value::Empty,
        });
        outbox.enqueue_cells(3, "active", vec![removed, moved.clone(), formula.clone()]);
        outbox.shift_structural(
            3, "active", &["Data".to_owned(), "Report".to_owned()], 0,
            &sheetcore::structural::Structural::DeleteRows { at: 1, n: 1 },
            false,
        );
        let report = outbox.drain_matching(3, "active", None, |payload| {
            let OutboxPayload::Cells(ops) = payload else { panic!("expected cells") };
            assert_eq!(ops.len(), 2);
            assert_eq!((ops[0].row, ops[0].ts), (1, moved.ts));
            assert_eq!((ops[1].row, ops[1].ts), (2, formula.ts));
            assert_eq!(ops[1].formula.as_deref(), Some("=Data!A2"));
            Ok(())
        });
        assert_eq!(report.dispatched_ops, 2);
        assert_eq!(moved.row, 2);
        assert_eq!(formula.formula.as_deref(), Some("=Data!A3"));
    }

    #[test]
    fn collab_outbox_frame_budget_t_minus_1_t_and_t_plus_1_boundaries() {
        for count in [
            COLLAB_OUTBOX_FRAME_BUDGET - 1,
            COLLAB_OUTBOX_FRAME_BUDGET,
            COLLAB_OUTBOX_FRAME_BUDGET + 1,
        ] {
            let mut peer = Peer::new(1);
            let ops: Vec<Arc<Op>> = (0..count as u32)
                .map(|r| peer.local_set_shared(0, r, 0, &num_cell(f64::from(r))))
                .collect();
            let mut outbox = CollabOutbox::new();
            let seq = outbox.enqueue_cells(10, "host:1:sess-a", ops);
            assert_eq!(seq, 1);
            assert_eq!(outbox.pending_ops(), count);

            let mut wire_ts = Vec::new();
            let r1 = outbox.drain_matching(
                10,
                "host:1:sess-a",
                Some(COLLAB_OUTBOX_FRAME_BUDGET),
                |payload| {
                    if let OutboxPayload::Cells(batch) = payload {
                        wire_ts.extend(batch.iter().map(|o| o.ts));
                    }
                    Ok(())
                },
            );
            assert_eq!(r1.dispatched_ops, count.min(COLLAB_OUTBOX_FRAME_BUDGET));
            assert_eq!(
                r1.remaining_ops,
                count.saturating_sub(COLLAB_OUTBOX_FRAME_BUDGET)
            );
            assert!(!r1.stopped_by_transport);

            if count <= COLLAB_OUTBOX_FRAME_BUDGET {
                assert!(outbox.is_empty());
            } else {
                assert_eq!(outbox.pending_ops(), 1);
                let r2 = outbox.drain_matching(
                    10,
                    "host:1:sess-a",
                    Some(COLLAB_OUTBOX_FRAME_BUDGET),
                    |payload| {
                        if let OutboxPayload::Cells(batch) = payload {
                            wire_ts.extend(batch.iter().map(|o| o.ts));
                        }
                        Ok(())
                    },
                );
                assert_eq!(r2.dispatched_ops, 1);
                assert!(outbox.is_empty());
            }

            assert_eq!(wire_ts.len(), count);
            assert!(
                wire_ts.windows(2).all(|w| w[0] < w[1]),
                "wire order must strictly match monotonic commit Lamport ts"
            );
        }
    }

    #[test]
    fn collab_outbox_preserves_commit_order_ts_and_fifo_across_overlapping_commits() {
        let mut peer = Peer::new(1);
        let mut outbox = CollabOutbox::new();

        // Commit #1: 9,000 cells (> 8,192 frame budget), overlapping target row 8,500
        let commit1_ops: Vec<Arc<Op>> = (0..9_000u32)
            .map(|r| peer.local_set_shared(0, r, 2, &text_cell("after-replace")))
            .collect();
        let c1_max_ts = commit1_ops.last().unwrap().ts;
        let seq1 = outbox.enqueue_cells(7, "host:1:room-1", commit1_ops);

        // Drain Frame 1 (exact 8,192 ops) -> 808 ops remain pending (including row 8,500)
        let mut sent: Vec<Arc<Op>> = Vec::new();
        let f1 = outbox.drain_matching(
            7,
            "host:1:room-1",
            Some(COLLAB_OUTBOX_FRAME_BUDGET),
            |p| {
                if let OutboxPayload::Cells(ops) = p {
                    sent.extend(ops);
                }
                Ok(())
            },
        );
        assert_eq!(f1.dispatched_ops, COLLAB_OUTBOX_FRAME_BUDGET);
        assert_eq!(outbox.pending_ops(), 808);

        // Commit #2 on overlapping row 8,500 BEFORE Frame 2 drains!
        let c2_op = peer.local_set_shared(0, 8_500, 2, &text_cell("commit2-wins"));
        assert!(c2_op.ts > c1_max_ts);
        let seq2 = outbox.enqueue_cells(7, "host:1:room-1", vec![c2_op.clone()]);
        assert!(seq2 > seq1);

        // Drain Frame 2: remaining 808 ops of Commit #1 sent BEFORE Commit #2!
        let f2 = outbox.drain_matching(
            7,
            "host:1:room-1",
            Some(COLLAB_OUTBOX_FRAME_BUDGET),
            |p| {
                if let OutboxPayload::Cells(ops) = p {
                    sent.extend(ops);
                }
                Ok(())
            },
        );
        assert_eq!(f2.dispatched_ops, 809);
        assert!(outbox.is_empty());

        // Verify strict monotonic Lamport ts & FIFO wire order
        assert_eq!(sent.len(), 9_001);
        assert!(sent.windows(2).all(|w| w[0].ts < w[1].ts));
        let last = sent.last().unwrap();
        assert_eq!((last.row, last.col, last.ts), (8_500, 2, c2_op.ts));
        assert_eq!(last.value, ValueWire::Text("commit2-wins".into()));

        // Replaying on a remote peer in wire order converges to Commit #2
        let mut remote = Peer::new(2);
        for op in sent {
            remote.apply_shared(op);
        }
        assert_eq!(
            remote.cells.get(&(0, 8_500, 2)).unwrap().value,
            ValueWire::Text("commit2-wins".into())
        );
    }

    #[test]
    fn collab_outbox_drops_mismatched_doc_or_session_and_preserves_unsent_on_transport_fail() {
        let mut peer = Peer::new(1);
        let mut outbox = CollabOutbox::new();
        let stale_doc_op = peer.local_set_shared(0, 0, 0, &text_cell("doc-a"));
        let stale_sess_op = peer.local_set_shared(0, 1, 0, &text_cell("old-sess"));
        let valid_op = peer.local_set_shared(0, 2, 0, &text_cell("doc-b-live"));

        outbox.enqueue_cells(1, "host:1:s1", vec![stale_doc_op]);
        outbox.enqueue_cells(2, "host:1:s1", vec![stale_sess_op]);
        outbox.enqueue_cells(2, "host:2:s2", vec![valid_op.clone()]);

        // First attempt: transport fails on valid_op -> stale chunks are discarded, valid_op kept!
        let fail = outbox.drain_matching(2, "host:2:s2", None, |p| Err(p));
        assert_eq!(fail.dropped_mismatched_chunks, 2);
        assert_eq!(fail.dropped_mismatched_ops, 2);
        assert_eq!(fail.dispatched_ops, 0);
        assert!(fail.stopped_by_transport);
        assert_eq!(fail.remaining_ops, 1);

        // Second attempt: transport succeeds -> only valid_op is delivered
        let mut delivered = Vec::new();
        let ok = outbox.drain_matching(2, "host:2:s2", None, |p| {
            if let OutboxPayload::Cells(ops) = p {
                delivered.extend(ops);
            }
            Ok(())
        });
        assert_eq!(ok.dispatched_ops, 1);
        assert!(!ok.stopped_by_transport);
        assert!(outbox.is_empty());
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0].row, valid_op.row);
        assert_eq!(delivered[0].ts, valid_op.ts);
    }

    #[test]
    fn f06_soft_deadline_defers_tail_in_fifo_without_transport_error() {
        let mut peer = Peer::new(1);
        let mut outbox = CollabOutbox::new();
        let ops: Vec<_> = (0..(LIVE_OP_BATCH * 4) as u32)
            .map(|r| peer.local_set_shared(0, r, 0, &text_cell(&format!("v{r}"))))
            .collect();
        outbox.enqueue_cells(9, "host:1:f06", ops);
        assert_eq!(outbox.pending_ops(), LIVE_OP_BATCH * 4);

        // An already-expired soft_deadline still dispatches the first matching chunk so
        // every frame makes progress, marks `stopped_by_deadline` (NOT `stopped_by_transport`),
        // and keeps the remaining chunks in strict FIFO order.
        let mut sent = Vec::new();
        let past = std::time::Instant::now() - Duration::from_millis(1);
        let r1 = outbox.drain_matching_until(
            9,
            "host:1:f06",
            Some(COLLAB_OUTBOX_FRAME_BUDGET),
            Some(past),
            |p| {
                if let OutboxPayload::Cells(batch) = p {
                    sent.extend(batch);
                }
                Ok(())
            },
        );
        assert_eq!(r1.dispatched_chunks, 1);
        assert_eq!(r1.dispatched_ops, LIVE_OP_BATCH);
        assert!(r1.stopped_by_deadline);
        assert!(!r1.stopped_by_transport);
        assert_eq!(r1.remaining_ops, LIVE_OP_BATCH * 3);
        assert_eq!(outbox.pending_ops(), LIVE_OP_BATCH * 3);

        // Next frame without expiry drains the rest in strict monotonic Lamport order.
        let r2 = outbox.drain_matching_until(
            9,
            "host:1:f06",
            Some(COLLAB_OUTBOX_FRAME_BUDGET),
            None,
            |p| {
                if let OutboxPayload::Cells(batch) = p {
                    sent.extend(batch);
                }
                Ok(())
            },
        );
        assert_eq!(r2.dispatched_ops, LIVE_OP_BATCH * 3);
        assert!(!r2.stopped_by_deadline);
        assert!(!r2.stopped_by_transport);
        assert!(outbox.is_empty());
        assert_eq!(sent.len(), LIVE_OP_BATCH * 4);
        assert!(sent.windows(2).all(|w| w[0].ts < w[1].ts));
    }

    #[test]
    fn f32_compact_in_order_coalesces_duplicate_cells_and_styles_preserving_fifo_ts_and_baselines() {
        let mut peer = Peer::new(1);
        let mut outbox = CollabOutbox::new();
        // Repeated edits to (0,0) and (1,0) across multiple commits, separated from a later
        // commit by a SheetMeta barrier that compaction MUST NOT cross.
        let op_a1 = peer.local_set_shared(0, 0, 0, &text_cell("a1"));
        let op_b1 = peer.local_set_shared(0, 1, 0, &text_cell("b1"));
        let op_a2 = peer.local_set_shared(0, 0, 0, &text_cell("a2"));
        let op_a3 = peer.local_set_shared(0, 0, 0, &text_cell("a3"));
        outbox.enqueue_cells(5, "s1", vec![op_a1, op_b1.clone()]);
        outbox.enqueue_cells(5, "s1", vec![op_a2]);
        outbox.enqueue_cells(5, "s1", vec![op_a3.clone()]);

        // Styles with pre-edit baselines: s0 -> s1 -> s2 must keep earliest baseline s0 and latest s2!
        let s0 = CellStyle::default();
        let mut s1 = CellStyle::default();
        s1.bold = true;
        let mut s2 = CellStyle::default();
        s2.italic = true;
        outbox.enqueue_styles_with_before(5, "s1", 0, vec![(0, 0, s0.clone(), s1.clone())]);
        outbox.enqueue_styles_with_before(5, "s1", 0, vec![(0, 0, s1.clone(), s2.clone())]);

        // Consecutive identical-rect merges coalesce; SheetMeta barrier separates later cells.
        outbox.enqueue_merge(5, "s1", 0, (0, 0, 1, 1), true);
        outbox.enqueue_merge(5, "s1", 0, (0, 0, 1, 1), false);
        outbox.enqueue_sheet_meta(5, "s1", 0, SheetMetaKind::AutoFilter { range: None });
        let op_after_barrier = peer.local_set_shared(0, 0, 0, &text_cell("post-barrier"));
        outbox.enqueue_cells(5, "s1", vec![op_after_barrier.clone()]);

        assert_eq!(outbox.pending_ops(), 10);
        let outcome = outbox.enforce_capacity(4, 10);
        assert_eq!(outcome, OutboxCapacityOutcome::Compacted { removed_ops: 4 });
        assert_eq!(outbox.pending_ops(), 6);

        // Verify style chunk preserved earliest baseline s0 and latest style s2.
        let style_chunk = outbox
            .chunks()
            .iter()
            .find(|c| matches!(c.payload, OutboxPayload::Styles { .. }))
            .expect("coalesced style chunk");
        assert_eq!(style_chunk.before_styles, vec![Some(s0)]);
        if let OutboxPayload::Styles { items, .. } = &style_chunk.payload {
            assert_eq!(items, &vec![(0, 0, s2)]);
        }

        // Drain all and verify strict FIFO order and monotonic ts (op_b1 < op_a3 < op_after_barrier).
        let mut drained_cells = Vec::new();
        let mut drained_merges = Vec::new();
        let mut saw_meta = false;
        outbox.drain_matching(5, "s1", None, |p| {
            match p {
                OutboxPayload::Cells(ops) => drained_cells.extend(ops),
                OutboxPayload::Merge { on, .. } => drained_merges.push(on),
                OutboxPayload::SheetMeta { .. } => saw_meta = true,
                OutboxPayload::Styles { .. } => {}
            }
            Ok(())
        });
        assert!(saw_meta);
        assert_eq!(drained_merges, vec![false]);
        assert_eq!(drained_cells.len(), 3);
        assert_eq!(drained_cells[0].ts, op_b1.ts);
        assert_eq!(drained_cells[1].ts, op_a3.ts);
        assert_eq!(drained_cells[2].ts, op_after_barrier.ts);
        assert!(drained_cells.windows(2).all(|w| w[0].ts < w[1].ts));
    }

    #[test]
    fn f32_enforce_capacity_reports_overflow_without_silently_dropping_distinct_ops() {
        let mut peer = Peer::new(1);
        let mut outbox = CollabOutbox::new();
        let ops: Vec<_> = (0..12u32)
            .map(|r| peer.local_set_shared(0, r, 0, &text_cell(&format!("u{r}"))))
            .collect();
        outbox.enqueue_cells(3, "s3", ops);
        assert_eq!(
            outbox.enforce_capacity(8, 10),
            OutboxCapacityOutcome::Overflowed {
                pending_ops: 12,
                max_ops: 10
            }
        );
        // Distinct ops MUST NOT be silently dropped!
        assert_eq!(outbox.pending_ops(), 12);
    }
}

#[cfg(test)]
mod m5p2b_history;
