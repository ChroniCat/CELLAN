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
use sheetcore::sync::{LIVE_OP_BATCH, Op, STYLE_PALETTE_CHUNK_ITEMS, SheetMetaKind};

/// 单帧协作发件箱最大发送预算（16 × `LIVE_OP_BATCH` = 8,192 条操作，供 M5.5 阈值边界回归直接引用）。
pub(crate) const COLLAB_OUTBOX_FRAME_BUDGET: usize = 16 * LIVE_OP_BATCH;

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
    /// 全部发件箱分片已排空、网络发送队列已刷出，且访客已获得宿主确认（ACK/watermark）。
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

/// 绑定到具体 `(doc_uid, session_id)` 与提交序号 `commit_seq` 的队列分片。
///
/// 所有字段对 `collab_outbox.rs` 外严格私有，外部模块在编译期无法伪造、篡改或绕开定序入队。
#[derive(Clone, Debug)]
pub(crate) struct OutboxChunk {
    doc_uid: u64,
    session_id: String,
    commit_seq: u64,
    payload: OutboxPayload,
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
}

/// 单文档协作发件箱：严格 FIFO 缓冲提交点已定序的不可变载荷，并按 `(doc_uid, session_id)` 隔离。
#[derive(Default)]
pub(crate) struct CollabOutbox {
    chunks: VecDeque<OutboxChunk>,
    next_commit_seq: u64,
    deny_baseline: Option<u64>,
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

    pub(crate) fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }

    #[allow(dead_code)]
    pub(crate) fn pending_chunks(&self) -> usize {
        self.chunks.len()
    }

    /// 队列中尚未发往传输层的全部逻辑操作总数。
    pub(crate) fn pending_ops(&self) -> usize {
        self.chunks.iter().map(|c| c.payload.op_count()).sum()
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
        let commit_seq = self.alloc_commit_seq();
        let mut iter = ops.into_iter();
        loop {
            let batch: Vec<Arc<Op>> = iter.by_ref().take(LIVE_OP_BATCH).collect();
            if batch.is_empty() {
                break;
            }
            self.chunks.push_back(OutboxChunk {
                doc_uid,
                session_id: session_id.to_owned(),
                commit_seq,
                payload: OutboxPayload::Cells(batch),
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
            self.chunks.push_back(OutboxChunk {
                doc_uid,
                session_id: session_id.to_owned(),
                commit_seq,
                payload: OutboxPayload::Styles {
                    sheet,
                    items: batch,
                },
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
        self.chunks.push_back(OutboxChunk {
            doc_uid,
            session_id: session_id.to_owned(),
            commit_seq,
            payload: OutboxPayload::SheetMeta { sheet, kind },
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
        self.chunks.push_back(OutboxChunk {
            doc_uid,
            session_id: session_id.to_owned(),
            commit_seq,
            payload: OutboxPayload::Merge { sheet, rect, on },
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
        mut send: impl FnMut(OutboxPayload) -> Result<(), OutboxPayload>,
    ) -> DrainStepReport {
        let mut report = DrainStepReport::default();

        while let Some(front) = self.chunks.front() {
            if front.doc_uid != doc_uid || front.session_id != session_id {
                let dropped = self.chunks.pop_front().unwrap();
                report.dropped_mismatched_chunks += 1;
                report.dropped_mismatched_ops += dropped.payload.op_count();
                continue;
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
            match send(chunk.payload) {
                Ok(()) => {
                    report.dispatched_chunks += 1;
                    report.dispatched_ops += count;
                }
                Err(unsent) => {
                    #[cfg(test)]
                    self.dispatched_cell_log.truncate(log_len_before);
                    self.chunks.push_front(OutboxChunk {
                        doc_uid: chunk.doc_uid,
                        session_id: chunk.session_id,
                        commit_seq,
                        payload: unsent,
                    });
                    report.stopped_by_transport = true;
                    break;
                }
            }
        }

        report.remaining_ops = self.pending_ops();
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
        if self.chunks.is_empty() {
            self.deny_baseline = None;
        }
        dropped
    }

    /// 清空全部队列分片，返回被清理的逻辑操作条数。
    pub(crate) fn clear(&mut self) -> usize {
        let dropped = self.pending_ops();
        self.chunks.clear();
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
}
