//! Collaboration session ownership, discovery, locks and heartbeat.

use crate::*;
pub(crate) use crate::collab_outbox::{
    COLLAB_OUTBOX_FRAME_BUDGET, DEFAULT_EXIT_FLUSH_TIMEOUT, DeliveryFlushOutcome,
    DrainStepReport, OutboxPayload, SessionExitReason, SessionExitReport,
};
use crate::doc_session::{
    ElectedGuard, ForeignHostBlockReason, HostStartKind, HostStartPreflightOutcome,
    PendingHostStart, ReadyHostStart,
};
use crate::document_tasks::{JoinStep, MemberJoin};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

struct HostStartPreflightRequest {
    path: Option<PathBuf>,
    kind: HostStartKind,
    my_host_session: Option<String>,
    takeover_from: Option<String>,
    auto_share_forced: bool,
    my_name: String,
    /// 自动恢复主持时，赢得选主后还要核对的磁盘摘要
    verify_digest: Option<String>,
}

pub(crate) enum HostDemotion<'a> {
    Conflict(&'a session_lock::LockInfo),
    LeaseLost(&'a str),
}

/// 主持的房间里是否还有访客（人数含主持人自己）。
fn room_has_guests(net: Option<&net::Net>, peers: &[(u32, String, u8)]) -> bool {
    net.filter(|n| n.hosting)
        .is_some_and(|n| n.host_peer_count().unwrap_or(peers.len() as u32) > 1)
}

pub(crate) fn run_file_election_preflight(
    path: &std::path::Path,
    my_host_session: Option<&str>,
    takeover_from: Option<&str>,
    host_closed_gracefully: bool,
    mark_auto_join_tried: bool,
    probe_cache: &mut session_lock::ProbeCache,
    cancelled: &AtomicBool,
) -> HostStartPreflightOutcome {
    if cancelled.load(Ordering::Acquire) {
        return HostStartPreflightOutcome::Cancelled;
    }
    let session_id = session_lock::new_session_id();
    let started_ms = session_lock::now_ms();
    let graceful_dead = takeover_from.filter(|s| host_closed_gracefully && !s.is_empty());
    if let Some(info) = session_lock::read_for_coordination(path, probe_cache) {
        if !session_lock::is_owned_by_session(&info, my_host_session) {
            let expected_dead = graceful_dead.is_some_and(|prev| info.session == prev);
            // 任何异主占用卡（即便因跨机时钟偏差 `!is_fresh` 或携带 `expected_dead`）都必须先做并行 TCP + 文件时钟探活，
            // 只要对方 TCP 可达，或非优雅退场且防火墙受阻仍新鲜，一律让位/提示，绝不开出第二个宿主房间。
            match probe_cache.probe_host_for_file(path, &info) {
                session_lock::HostLiveness::Reachable => {
                    return HostStartPreflightOutcome::DeferToHost {
                        info,
                        mark_auto_join_tried,
                    };
                }
                session_lock::HostLiveness::UnreachableButFresh if !expected_dead => {
                    return HostStartPreflightOutcome::FirewalledHost {
                        info,
                        write_hint_sent: false,
                        mark_auto_join_tried,
                    };
                }
                session_lock::HostLiveness::Dead
                | session_lock::HostLiveness::UnreachableButFresh => {}
            }
        }
    }
    if cancelled.load(Ordering::Acquire) {
        return HostStartPreflightOutcome::Cancelled;
    }
    if !session_lock::claim_election_takeover_with_cache(
        path,
        &session_id,
        graceful_dead,
        probe_cache,
    ) {
        if cancelled.load(Ordering::Acquire) {
            return HostStartPreflightOutcome::Cancelled;
        }
        if let Some(info) = session_lock::read_for_coordination(path, probe_cache) {
            let superseded = graceful_dead.map_or(true, |prev| info.session != prev);
            if !session_lock::is_owned_by_session(&info, my_host_session) {
                match probe_cache.probe_host_for_file(path, &info) {
                    session_lock::HostLiveness::Reachable => {
                        return HostStartPreflightOutcome::DeferToHost {
                            info,
                            mark_auto_join_tried,
                        };
                    }
                    session_lock::HostLiveness::UnreachableButFresh if superseded => {
                        if !host_closed_gracefully {
                            return HostStartPreflightOutcome::FirewalledHost {
                                info,
                                write_hint_sent: false,
                                mark_auto_join_tried,
                            };
                        }
                        return HostStartPreflightOutcome::DeferToHost {
                            info,
                            mark_auto_join_tried,
                        };
                    }
                    _ => {}
                }
            }
        }
        return HostStartPreflightOutcome::ElectionBusy {
            mark_auto_join_tried,
        };
    }

    let mut election = ElectedGuard::new(path.to_path_buf(), session_id.clone());
    if cancelled.load(Ordering::Acquire) {
        election.release_now();
        return HostStartPreflightOutcome::Cancelled;
    }
    if let Some(info) = session_lock::read_for_coordination(path, probe_cache) {
        let superseded = graceful_dead.map_or(true, |prev| info.session != prev);
        if !session_lock::is_owned_by_session(&info, my_host_session) {
            match probe_cache.probe_host_for_file(path, &info) {
                session_lock::HostLiveness::Reachable => {
                    election.release_now();
                    return HostStartPreflightOutcome::DeferToHost {
                        info,
                        mark_auto_join_tried,
                    };
                }
                session_lock::HostLiveness::UnreachableButFresh if superseded => {
                    election.release_now();
                    if !host_closed_gracefully {
                        return HostStartPreflightOutcome::FirewalledHost {
                            info,
                            write_hint_sent: false,
                            mark_auto_join_tried,
                        };
                    }
                    return HostStartPreflightOutcome::DeferToHost {
                        info,
                        mark_auto_join_tried,
                    };
                }
                session_lock::HostLiveness::UnreachableButFresh => {
                    // 前任已宣告退场，但占用卡没能撤掉。先替它撤卡；撤不掉就稍后重试，
                    // 否则本机心跳会把这张残留卡当成仍在主持的对手，刚接任就退位。
                    session_lock::remove_for_session(path, &info.session);
                    session_lock::invalidate_read_cache(path);
                    if session_lock::read_for_coordination(path, probe_cache).is_some() {
                        election.release_now();
                        return HostStartPreflightOutcome::ElectionBusy {
                            mark_auto_join_tried,
                        };
                    }
                }
                session_lock::HostLiveness::Dead => {}
            }
        }
    }
    election.legacy_ports = probe_cache.legacy_ports();
    let is_remote_share = session_lock::is_remote_network_share(path);
    let _ = session_lock::local_lan_ips();
    if cancelled.load(Ordering::Acquire) {
        election.release_now();
        return HostStartPreflightOutcome::Cancelled;
    }
    HostStartPreflightOutcome::ReadyToHost {
        session_id,
        started_ms,
        election: Some(election),
        is_remote_share,
        mark_auto_join_tried,
    }
}

fn run_host_start_preflight(
    mut req: HostStartPreflightRequest,
    cancelled: &AtomicBool,
) -> HostStartPreflightOutcome {
    let verify = req.verify_digest.take().zip(req.path.clone());
    let outcome = elect_host(req, cancelled);
    // Checked while holding the election, so nobody can host and save in between.
    if let Some((expected, path)) = verify
        && matches!(outcome, HostStartPreflightOutcome::ReadyToHost { .. })
    {
        let disk = session_lock::file_base_hash(&path);
        if disk != expected {
            outcome.release_election_now();
            return HostStartPreflightOutcome::DiskNotVerified { changed: !disk.is_empty() };
        }
    }
    outcome
}

fn elect_host(
    req: HostStartPreflightRequest,
    cancelled: &AtomicBool,
) -> HostStartPreflightOutcome {
    if cancelled.load(Ordering::Acquire) {
        return HostStartPreflightOutcome::Cancelled;
    }
    // Wait for any previously enqueued async lock withdrawal/write on THIS file's share/volume
    // root to settle on disk before probing `.lock`/`.elect`, preventing close->reopen races
    // without blocking on unrelated stalled shares.
    if let Some(ref p) = req.path {
        let _ = session_lock::flush_io_queue_for_path_timeout(p, Duration::from_secs(2));
    }
    if cancelled.load(Ordering::Acquire) {
        return HostStartPreflightOutcome::Cancelled;
    }
    let mut probe_cache = session_lock::ProbeCache::new();
    match (&req.path, &req.kind) {
        (None, HostStartKind::Promote { old_addr, .. }) => {
            if !old_addr.is_empty() && session_lock::probe_addr(old_addr) {
                return HostStartPreflightOutcome::OldHostStillOnline {
                    old_addr: old_addr.clone(),
                };
            }
            let _ = session_lock::local_lan_ips();
            if cancelled.load(Ordering::Acquire) {
                return HostStartPreflightOutcome::Cancelled;
            }
            HostStartPreflightOutcome::ReadyToHost {
                session_id: session_lock::new_session_id(),
                started_ms: session_lock::now_ms(),
                election: None,
                is_remote_share: false,
                mark_auto_join_tried: false,
            }
        }
        (None, _) => {
            let _ = session_lock::local_lan_ips();
            HostStartPreflightOutcome::ReadyToHost {
                session_id: session_lock::new_session_id(),
                started_ms: session_lock::now_ms(),
                election: None,
                is_remote_share: false,
                mark_auto_join_tried: false,
            }
        }
        (Some(path), HostStartKind::AutoJoin) => {
            // 即使当前路径是本地盘符，只要目录里已有其他用户的在线占用卡（含跨机时钟偏差导致心跳看似过期但 TCP 可达或文件时钟仍新鲜的情况），
            // 始终通过 `probe_host_for_file`（含 `CardIdentity` 房间身份核验与同文件系统时钟）裁定存活，
            // 绝不因墙钟正向偏差跳过房间核验，也不误开第二个宿主。
            if let Some(info) = session_lock::read_for_coordination(path, &mut probe_cache) {
                if !session_lock::is_owned_by_session(&info, req.my_host_session.as_deref()) {
                    match probe_cache.probe_host_for_file(path, &info) {
                        session_lock::HostLiveness::Reachable => {
                            return HostStartPreflightOutcome::DeferToHost {
                                info,
                                mark_auto_join_tried: true,
                            };
                        }
                        session_lock::HostLiveness::UnreachableButFresh => {
                            session_lock::write_join_blocked_hint(path, &req.my_name);
                            return HostStartPreflightOutcome::FirewalledHost {
                                info,
                                write_hint_sent: true,
                                mark_auto_join_tried: true,
                            };
                        }
                        session_lock::HostLiveness::Dead => {}
                    }
                }
            }
            if cancelled.load(Ordering::Acquire) {
                return HostStartPreflightOutcome::Cancelled;
            }
            let can_auto = req.auto_share_forced || session_lock::is_network_path(path);
            if !can_auto {
                return HostStartPreflightOutcome::NoAction;
            }
            // 复用同一个 ProbeCache，避免刚测出 Dead 的旧占用卡在 start_host 阶段被重复探测 2 次！
            run_file_election_preflight(
                path,
                req.my_host_session.as_deref(),
                None,
                false,
                true,
                &mut probe_cache,
                cancelled,
            )
        }
        (
            Some(path),
            HostStartKind::Promote {
                old_addr,
                host_closed_gracefully,
                ..
            },
        ) => {
            let resolved_takeover = req
                .takeover_from
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    session_lock::read(path)
                        .filter(|info| old_addr.is_empty() || info.host == *old_addr)
                        .map(|info| info.session)
                });
            run_file_election_preflight(
                path,
                req.my_host_session.as_deref(),
                resolved_takeover.as_deref(),
                *host_closed_gracefully,
                false,
                &mut probe_cache,
                cancelled,
            )
        }
        (Some(path), HostStartKind::ManualStart | HostStartKind::AutoHost) => {
            run_file_election_preflight(
                path,
                req.my_host_session.as_deref(),
                req.takeover_from.as_deref(),
                false,
                false,
                &mut probe_cache,
                cancelled,
            )
        }
    }
}

fn dispatch_outbox_payload_to_net(
    net: &net::Net,
    payload: OutboxPayload,
) -> Result<(), OutboxPayload> {
    if !net.alive_flag().load(std::sync::atomic::Ordering::Acquire) || !net.is_live() {
        return Err(payload);
    }
    match payload {
        OutboxPayload::Cells(ops) => net.broadcast_shared_ops(ops),
        OutboxPayload::Styles { sheet, items } => net.broadcast_style(sheet, items),
        OutboxPayload::SheetMeta { sheet, kind } => net.dispatch_outbox_meta(sheet, kind),
        OutboxPayload::Merge { sheet, rect, on } => net.broadcast_merge(sheet, rect, on),
    }
    Ok(())
}

/// Another member's move may have reached the room but not this workbook yet. The host's own edit
/// waits for it, or it would land on the old position.
fn dispatch_host_payload_to_net(
    net: &net::Net,
    payload: OutboxPayload,
) -> Result<(), OutboxPayload> {
    match payload {
        // Encoding the formats takes a while and must not hold up the room.
        OutboxPayload::Styles { sheet, items } if net.is_live() => net
            .send_style_chunk(sheet, items, true)
            .map_err(|items| OutboxPayload::Styles { sheet, items }),
        payload => net.send_at_settled_positions(payload, |p| dispatch_outbox_payload_to_net(net, p)),
    }
}

impl crate::doc_session::DocCollabState {
    /// A draft removed during full resync must not make the host save a
    /// timestamp it never received. Any fresh edit advances the logical clock.
    pub(crate) fn required_save_clock(&self) -> Option<u64> {
        let clock = self.peer.as_ref()?.clock;
        Some(match self.shift_intro.rejoin_save_clock {
            Some((local, required)) if clock == local => required,
            _ => clock,
        })
    }

    /// Ask the host to save, and remember what its save has to contain to answer this request.
    pub(crate) fn request_host_save(&mut self, doc_uid: u64, net: &net::Net) -> bool {
        if !net.request_save() {
            return false;
        }
        self.delegated_save_pending = Some((doc_uid, std::time::Instant::now()));
        self.delegated_save_covers = (
            self.required_save_clock().unwrap_or(0),
            net.needed_save_watermark(),
            self.outbox.required_batch_ack(),
        );
        true
    }

    /// A synchronous metadata write can be rejected immediately (for example,
    /// a stale thread or a table filter). Preserve that decision, but never
    /// let it overtake a previously committed, frame-budgeted edit.
    pub(crate) fn send_ordered_sheet_meta(
        &mut self,
        doc_uid: u64,
        net: &net::Net,
        sheet: usize,
        kind: sheetcore::sync::SheetMetaKind,
    ) -> bool {
        if self.room_lost || !net.is_live() || !kind.valid(sheet)
            || (!net.hosting && self.outbox.waiting_for_welcome(&net.outbox_session_id()))
        {
            return false;
        }
        let report = drain_doc_collab_outbox(
            doc_uid, &mut self.outbox, Some(net), self.room_lost, None, None, None,
        );
        // The host holds its own edits while a member's row or sheet move is still unapplied
        // here. The queue moves them along with the sheet.
        if net.hosting && !self.outbox.is_empty() && net.host_shift_pending_ack() {
            // Delayed publication races with a change in the set of supported
            // generations. Timed filters require a synchronous publisher decision.
            if kind.needs_filter_time() { return false; }
            self.outbox.enqueue_sheet_meta(doc_uid, &net.outbox_session_id(), sheet, kind);
            return true;
        }
        !report.stopped_by_transport && report.remaining_ops == 0 && net.broadcast_sheet_meta(sheet, kind)
    }
}

fn promote_drained_delegated_coverage(
    doc_uid: u64,
    doc_gen: u64,
    net: Option<&net::Net>,
    room_lost: bool,
    outbox: &mut collab_outbox::CollabOutbox,
    shared_cell_generation: &mut Option<(u64, u64)>,
    report: &DrainStepReport,
) {
    if report.stopped_by_transport || !outbox.is_empty() || room_lost {
        return;
    }
    let Some(net) = net.filter(|n| !n.hosting && n.is_live()) else {
        return;
    };
    let session_id = net.outbox_session_id();
    if let Some((covered_gen, ack_clock)) =
        outbox.take_completed_delegated_coverage(doc_uid, &session_id)
        && covered_gen == doc_gen
    {
        if let Some(clock) = ack_clock {
            outbox.require_batch_ack(clock);
        }
        *shared_cell_generation = Some((doc_uid, doc_gen));
    }
}

fn drain_doc_collab_outbox(
    doc_uid: u64,
    outbox: &mut collab_outbox::CollabOutbox,
    net: Option<&net::Net>,
    room_lost: bool,
    frame: Option<(usize, usize)>,
    deadline: Option<std::time::Instant>,
    soft_deadline: Option<std::time::Instant>,
) -> DrainStepReport {
    if outbox.is_empty() {
        return DrainStepReport::default();
    }
    let Some(net) = net else {
        let dropped = outbox.clear();
        return DrainStepReport {
            dropped_mismatched_ops: dropped,
            ..DrainStepReport::default()
        };
    };
    if room_lost || !net.is_live() || !net.alive_flag().load(std::sync::atomic::Ordering::Acquire) {
        return DrainStepReport {
            remaining_ops: outbox.pending_ops(),
            stopped_by_transport: true,
            ..DrainStepReport::default()
        };
    }
    let session_id = net.outbox_session_id();
    if !net.hosting && outbox.waiting_for_welcome(&session_id) {
        return DrainStepReport {
            remaining_ops: outbox.pending_ops(),
            stopped_by_transport: true,
            ..DrainStepReport::default()
        };
    }
    // drain_matching may send one whole style head over the room's share,
    // but only if it still fits the window. Preserve its rejoin baseline.
    let budget = frame.map(|(share, remaining)| {
        if outbox.first_frame_cost(doc_uid, &session_id) > remaining { 0 } else { share }
    });
    // `deadline` (exit flush) stops like a transport failure; `soft_deadline` (frame
    // slice, F06) only defers the healthy tail to the next frame.
    outbox.drain_matching_until(doc_uid, &session_id, budget, soft_deadline, |payload| {
        if deadline.is_some_and(|end| std::time::Instant::now() >= end) {
            return Err(payload);
        }
        // Leaving the room cannot wait for a move.
        if net.hosting && deadline.is_none() {
            return dispatch_host_payload_to_net(net, payload);
        }
        dispatch_outbox_payload_to_net(net, payload)
    })
}

/// 五类主动退出协作路径唯一共享的有界超时排空状态机（G6 词法守卫唯一允许外部调用
/// `Net::shutdown_after_flush_with_timeout` 的生产出口）：
/// - 阶段 ①：排空当前 `(doc_uid, session_id)` 全部 `CollabOutbox` 未发送分片到 `Net`；
/// - 阶段 ②：排空 `Net` 发送队列（dispatcher + per-peer socket writers）；
/// - 阶段 ③：访客等待单元格水位和样式回执，三个阶段共享每会话有界超时 `timeout`。
///
/// 超时、断线或宿主拒写均如实返回结构化 [`DeliveryFlushOutcome`]，绝不静默伪装成功。
fn flush_and_shutdown_session_net(
    doc_uid: u64,
    outbox: &mut collab_outbox::CollabOutbox,
    net: Option<net::Net>,
    room_lost: bool,
    withdraw_source: Option<&std::path::Path>,
    reason: SessionExitReason,
    timeout: Duration,
    async_lock_io: bool,
) -> (Option<String>, SessionExitReport) {
    let started = std::time::Instant::now();
    let Some(net) = net else {
        let _ = outbox.clear();
        return (
            None,
            SessionExitReport {
                doc_uid,
                reason,
                outcome: DeliveryFlushOutcome::NoSession,
                drained_outbox_ops: 0,
                remaining_outbox_ops: 0,
                elapsed: started.elapsed(),
            },
        );
    };

    let host_session = net.hosting.then(|| net.session_id.clone());
    let baseline_deny = outbox
        .take_deny_baseline()
        .unwrap_or_else(|| net.write_deny_count());

    let drain_report = drain_doc_collab_outbox(
        doc_uid, outbox, Some(&net), room_lost, None, started.checked_add(timeout), None,
    );
    let unsent_ops = outbox.clear();
    let remaining = timeout.saturating_sub(started.elapsed());

    let withdraw_target = host_session
        .as_ref()
        .zip(withdraw_source)
        .map(|(sess, path)| (path.to_path_buf(), sess.clone()));

    let outcome = if room_lost || (drain_report.stopped_by_transport && unsent_ops > 0) {
        let rejected = net.write_deny_count() > baseline_deny;
        let expired = !room_lost && net.is_live() && remaining.is_zero();
        if let Some((path, sess)) = withdraw_target {
            session_lock::enqueue_withdraw_host_session(path.clone(), sess);
            if !async_lock_io {
                session_lock::flush_io_queue_bounded_for_path(&path);
            }
        }
        net.shutdown();
        if rejected {
            DeliveryFlushOutcome::Rejected
        } else if expired {
            DeliveryFlushOutcome::TimedOut { remaining_ops: unsent_ops }
        } else {
            DeliveryFlushOutcome::Disconnected
        }
    } else {
        // 严格顺序：排空业务编辑 -> 串行撤除本会话 `.elect`/`.lock` -> 广播并 flush `HostClosing` -> `shutdown()`
        net.shutdown_after_flush_with_host_withdraw(
            remaining,
            baseline_deny,
            drain_report.dispatched_ops.max(unsent_ops),
            withdraw_target,
            async_lock_io,
        )
    };

    (
        host_session,
        SessionExitReport {
            doc_uid,
            reason,
            outcome,
            drained_outbox_ops: drain_report.dispatched_ops,
            remaining_outbox_ops: unsent_ops,
            elapsed: started.elapsed(),
        },
    )
}

#[cfg(windows)]
fn firewall_status_script(rule: &str) -> String {
    format!(
        "try {{
            $child = Start-Process netsh -ArgumentList '{rule}' -Verb RunAs -WindowStyle Hidden -Wait -PassThru -ErrorAction Stop
            if ($null -eq $child.ExitCode) {{ exit 1 }}
            exit $child.ExitCode
        }} catch {{
            if ($_.Exception.NativeErrorCode -eq 1223) {{ exit 1223 }}
            exit 1
        }}"
    )
}

/// 授权和配置都结束后才有结果，只能在后台线程调用。
fn add_firewall_rule() -> std::io::Result<bool> {
    #[cfg(windows)]
    {
        let rule = "advfirewall firewall add rule name=\"CELLAN 协作\" dir=in action=allow protocol=TCP localport=7878-7898";
        hidden_console_cmd("powershell")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                &firewall_status_script(rule),
            ])
            .status()
            .and_then(|s| match s.code() {
                Some(0) => Ok(true),
                Some(1223) => Ok(false),
                Some(code) => Err(std::io::Error::other(format!("配置程序未成功完成，退出码 {code}"))),
                None => Err(std::io::Error::other("配置程序未返回退出状态")),
            })
    }
    #[cfg(not(windows))]
    Err(std::io::Error::other("仅 Windows"))
}

impl SheetApp {
    fn show_leave_delivery(&mut self, outcome: &DeliveryFlushOutcome) {
        let message: String = match outcome {
            DeliveryFlushOutcome::Delivered | DeliveryFlushOutcome::NoSession => {
                "已退出局域网协作会话".into()
            }
            DeliveryFlushOutcome::TimedOut { remaining_ops } => format!(
                "已退出局域网协作会话（仍有 {remaining_ops} 项改动同步超时未确认）"
            ),
            DeliveryFlushOutcome::Disconnected => {
                "已退出局域网协作会话（退出前连接已断开，部分改动未确认同步）".into()
            }
            DeliveryFlushOutcome::Rejected => {
                "已退出局域网协作会话（部分冲突改动已被主持人拒绝）".into()
            }
        };
        if matches!(outcome, DeliveryFlushOutcome::Delivered | DeliveryFlushOutcome::NoSession) {
            self.set_status_info(message);
        } else {
            self.set_status_warn(message);
        }
    }

    pub(crate) fn active_net_port(&self) -> u16 {
        self.net
            .as_ref()
            .filter(|n| n.port > 0)
            .map(|n| n.port)
            .unwrap_or_else(net::port)
    }

    pub(crate) fn my_host_session(&self) -> Option<&str> {
        self.net
            .as_ref()
            .filter(|n| n.hosting)
            .map(|n| n.session_id.as_str())
    }

    pub(crate) fn is_foreign_lock(&self, info: &session_lock::LockInfo) -> bool {
        !session_lock::is_owned_by_session(info, self.my_host_session())
    }

    /// 入房用的密钥：自己设了房间口令（或工作簿有打开密码）就用它；
    /// 否则用文件旁占用卡里宿主写下的随机房间密钥。
    pub(crate) fn join_secret_for(&self, lock: &session_lock::LockInfo) -> (String, bool) {
        let password = self.doc.collab.room_password.trim();
        if !password.is_empty() {
            return (password.to_string(), true);
        }
        let file_secret = self.workbook_open_password_secret();
        if !file_secret.is_empty() {
            // 原文件的打开凭据只用于此次握手，不能进入可转发邀请。
            return (file_secret, false);
        }
        (lock.secret.trim().to_string(), true)
    }

    pub(crate) fn workbook_open_password_secret(&self) -> String {
        // Office 默认密码人人都知道，不能拿来派生房间密钥。
        let secret = self.wb.encryption.as_ref().or(self.wb.source_encryption.as_ref());
        if let Some(enc) = secret.filter(|e| !e.is_default()) {
            use sha2::{Digest, Sha256};
            let mut h = Sha256::new();
            h.update(b"cellan-wb-open-pw-v1:");
            h.update(enc.password.as_bytes());
            return hex::encode(h.finalize());
        }
        String::new()
    }

    pub(crate) fn stop_host_heartbeat(&mut self) {
        if let Some(mut hb) = self.doc.collab.host_heartbeat.take() {
            hb.stop();
        }
        self.doc.collab.clear_fw_blocked_state();
        self.doc.collab.office_editor = None;
        self.clear_notice_tag("collab_lock_publish_err");
    }

    /// 占用卡轮询约每 2 秒重复上报同一主持人。每个文件的同一主持人只提示一次，
    /// 不重弹用户已关闭的提示，也不反复改写状态栏和加入地址。
    fn announce_blocked_host(&mut self, tag: &'static str, host: &str) -> bool {
        let path = self.wb.path.as_deref().map(|p| p.to_string_lossy()).unwrap_or_default();
        self.doc.load.announce_once(tag, format!("{path}|{host}"))
    }

    fn set_collab_join_blocked_dirty_notice(&mut self, info: &session_lock::LockInfo) {
        let who = if info.user.is_empty() {
            info.machine.as_str()
        } else {
            info.user.as_str()
        };
        self.doc.collab.remote_editor = Some(who.to_string());
        if let Some(path) = self.wb.path.clone() {
            self.doc.collab.set_foreign_host_block(
                path,
                info.host.clone(),
                who.to_string(),
                info.session.clone(),
                ForeignHostBlockReason::DirtyAutoJoinBlocked,
            );
        }
        if self.dialogs.collab_chart_app.join_addr.trim().is_empty() {
            self.dialogs.collab_chart_app.join_addr = info.host.clone();
        }
        if !self.announce_blocked_host(
            "collab_join_blocked_dirty",
            &format!("{}|{}", info.host, info.session),
        ) {
            return;
        }
        self.dialogs.collab_chart_app.join_addr = info.host.clone();
        self.set_notice(NoticeBanner {
            level: NoticeLevel::Warn,
            title: format!("{who} 正在主持此共享文件，因本机已有未保存改动未能自动加入"),
            detail: format!(
                "检测到 {who}（{}）正在实时编辑此文件。为保护您的本地修改，软件未自动覆盖当前内容；直接覆盖原文件将被阻止，请先「另存为」保留副本，或重新打开原文件以加入实时协作。",
                info.host
            ),
            actions: vec![
                ("另存为".into(), NoticeAction::SaveAs),
                ("打开协作面板".into(), NoticeAction::ReconnectCollab),
            ],
            tag: Some("collab_join_blocked_dirty"),
            target_doc_uid: Some(self.doc_uid),
        });
    }

    fn announce_firewalled_host(&mut self, who: &str, disp: &str, session: &str) -> bool {
        if !self.announce_blocked_host(
            "collab_fw_blocked", &format!("{disp:?}|{session:?}|{who:?}"),
        ) {
            return false;
        }
        let title = if who.is_empty() {
            "无法连接共享主持人，当前处于离线单机状态".into()
        } else {
            format!("无法连接共享主持人（{who}），当前处于离线单机状态")
        };
        let detail = if who.is_empty() {
            format!(
                "检测到其他用户（{disp}）正在编辑此共享文件，但防火墙拦截了协作端口（已在对方顶部提示一键放行）。请提醒对方点击「放行防火墙」后重试加入；在此期间的本地编辑无法直接覆盖原文件，也可先「另存为」保留副本。"
            )
        } else {
            format!(
                "检测到 {who}（{disp}）正在编辑此共享文件，但防火墙拦截了协作端口（已在对方顶部提示一键放行）。请提醒 {who} 点击「放行防火墙」后重试加入；在此期间的本地编辑无法直接覆盖原文件，也可先「另存为」保留副本。"
            )
        };
        self.set_notice(NoticeBanner {
            level: NoticeLevel::Warn,
            title,
            detail,
            actions: vec![
                ("打开协作面板".into(), NoticeAction::ReconnectCollab),
                ("另存为".into(), NoticeAction::SaveAs),
            ],
            tag: Some("collab_fw_blocked"),
            target_doc_uid: Some(self.doc_uid),
        });
        true
    }

    pub(crate) fn set_collab_join_denied_notice(&mut self, reason: &str) {
        if self.net.is_none()
            && let Some(path) = self.wb.path.clone()
        {
            let existing = self.doc.collab.foreign_host_for_path(Some(&path));
            let host = {
                let addr = self.dialogs.collab_chart_app.join_addr.trim();
                if !addr.is_empty() {
                    addr.to_string()
                } else {
                    existing.map(|b| b.host.clone()).unwrap_or_default()
                }
            };
            let user = existing
                .map(|b| b.user.clone())
                .filter(|u| !u.is_empty())
                .or_else(|| self.doc.collab.remote_editor.clone())
                .unwrap_or_default();
            let session = existing.map(|b| b.session.clone()).unwrap_or_default();
            if !host.is_empty() || !user.is_empty() {
                self.doc.collab.set_foreign_host_block(
                    path,
                    host,
                    user,
                    session,
                    ForeignHostBlockReason::JoinDenied,
                );
            }
        }
        self.set_notice(NoticeBanner {
            level: NoticeLevel::Warn,
            title: "无法加入实时协作，当前处于离线单机状态".into(),
            detail: format!(
                "{reason}。在此期间的本地修改已保留，无法直接覆盖共享原文件，请打开协作面板核对口令或重新加入，也可以「另存为」保留副本。"
            ),
            actions: vec![
                ("打开协作面板".into(), NoticeAction::ReconnectCollab),
                ("另存为".into(), NoticeAction::SaveAs),
            ],
            tag: Some("collab_join_denied"),
            target_doc_uid: Some(self.doc_uid),
        });
    }

    /// 远端主持人离开或已失效时，清理因异主阻塞而挂起的拦截态、自动保存暂停与过期提示横幅。
    fn clear_foreign_host_gone_state(&mut self) {
        if self.net.is_some() {
            return;
        }
        self.doc.collab.remote_editor = None;
        self.doc.collab.clear_foreign_host_block();
        self.tasks.clear_foreign_host_autosave_pause();
        self.clear_notice_tag("collab_fw_blocked");
        self.clear_notice_tag("collab_join_blocked_dirty");
        self.clear_notice_tag("collab_join_denied");
        self.clear_notice_tag("collab_conflict");
        let save_err_is_foreign = self
            .doc
            .load
            .notice
            .as_ref()
            .filter(|b| b.tag == Some("save_err"))
            .is_some_and(|b| {
                crate::document_tasks::is_foreign_host_save_error(&b.detail)
                    || crate::document_tasks::is_foreign_host_save_error(&b.title)
            })
            || self.doc.load.notice_queue.iter().any(|b| {
                b.tag == Some("save_err")
                    && (crate::document_tasks::is_foreign_host_save_error(&b.detail)
                        || crate::document_tasks::is_foreign_host_save_error(&b.title))
            });
        if save_err_is_foreign {
            self.clear_notice_tag("save_err");
        }
    }

    // Immediate delivery belongs only to the committing document. Do not give
    // unrelated parked tabs another full pass on every foreground keystroke.
    pub(crate) fn drain_committed_outbox(&mut self) {
        let started = std::time::Instant::now();
        let (already_ops, already_time) = self
            .doc
            .collab
            .outbox
            .peek_frame_window()
            .unwrap_or((0, Duration::ZERO));
        let ops_budget = COLLAB_OUTBOX_FRAME_BUDGET.saturating_sub(already_ops);
        let time_slice = crate::collab_outbox::outbox_frame_time_budget();
        if ops_budget == 0
            || (already_ops > 0 && time_slice.is_some_and(|slice| already_time >= slice))
        {
            return;
        }
        let soft_deadline =
            time_slice.map(|slice| started + slice.saturating_sub(already_time));
        let report = self.drain_current_outbox(ops_budget, ops_budget, soft_deadline);
        if report.dispatched_chunks > 0 {
            // F06: commits in phase 1 / early phase 2 share this frame's op and time
            // budget with the phase-2 frame drain instead of doubling it to 16,384 ops.
            self.doc
                .collab
                .outbox
                .note_immediate_drain(report.dispatched_ops, started.elapsed());
        }
    }

    fn drain_current_outbox(
        &mut self,
        share: usize,
        window_remaining: usize,
        soft_deadline: Option<std::time::Instant>,
    ) -> DrainStepReport {
        let report = drain_doc_collab_outbox(
            self.doc_uid,
            &mut self.doc.collab.outbox,
            self.net.as_ref(),
            self.doc.collab.room_lost,
            Some((share, window_remaining)),
            None,
            soft_deadline,
        );
        promote_drained_delegated_coverage(
            self.doc_uid,
            self.doc_gen,
            self.net.as_ref(),
            self.doc.collab.room_lost,
            &mut self.doc.collab.outbox,
            &mut self.doc.collab.shared_cell_generation,
            &report,
        );
        report
    }

    /// One outbound allowance per window pass. Reserve half for the foreground
    /// under contention and give any unused operations back to the parked rooms.
    /// 仅发送提交点已签发单调 Lamport `ts` 的不可变分片，绝不重新读取工作簿或补签时间戳。
    pub(crate) fn drain_collab_outbox_frame(&mut self) -> DrainStepReport {
        let mut parked = Vec::new();
        for (idx, tab) in self.workspace.tabs.iter_mut().enumerate() {
            let TabSlot::Parked(doc) = tab else { continue };
            let state = &mut doc.state.collab;
            if state.outbox.is_empty() { continue; }
            let Some(net) = doc.core.net.as_ref() else {
                // Same stale-session cleanup as drain_doc_collab_outbox.
                state.outbox.clear();
                continue;
            };
            if !state.room_lost && net.is_live() && net.alive_flag().load(Ordering::Acquire)
                && (net.hosting || !state.outbox.waiting_for_welcome(&net.outbox_session_id()))
            {
                parked.push(idx);
            }
        }
        let (already_ops, already_time) = self
            .doc
            .collab
            .outbox
            .take_frame_window()
            .unwrap_or((0, Duration::ZERO));
        let mut remaining = COLLAB_OUTBOX_FRAME_BUDGET.saturating_sub(already_ops);
        let time_slice = crate::collab_outbox::outbox_frame_time_budget();
        let time_exhausted = already_ops > 0
            && time_slice.is_some_and(|slice| already_time >= slice);
        if remaining == 0 || time_exhausted {
            return DrainStepReport {
                remaining_ops: self.doc.collab.outbox.pending_ops(),
                stopped_by_deadline: time_exhausted,
                ..DrainStepReport::default()
            };
        }
        let soft_deadline =
            time_slice.map(|slice| std::time::Instant::now() + slice.saturating_sub(already_time));
        let active_budget = if parked.is_empty() { remaining } else { remaining / 2 };
        let active_report = self.drain_current_outbox(active_budget, remaining, soft_deadline);
        remaining = remaining.saturating_sub(active_report.dispatched_ops);
        let count = parked.len();
        if count > 1 {
            // The first room can always send a maximum-sized style chunk.
            let start = self.doc.collab.parked_outbox_turn % count;
            parked.rotate_left(start);
            self.doc.collab.parked_outbox_turn = (start + 1) % count;
        }
        for (i, idx) in parked.into_iter().enumerate() {
            if remaining == 0 { break; }
            // The rotating first parked room always gets its first chunk; the rest
            // wait once the frame slice is spent.
            if i > 0 && soft_deadline.is_some_and(|end| std::time::Instant::now() >= end) {
                break;
            }
            let TabSlot::Parked(doc) = &mut self.workspace.tabs[idx] else { continue };
            let share = remaining.div_ceil(count - i);
            let sent = drain_doc_collab_outbox(
                doc.core.doc_uid,
                &mut doc.state.collab.outbox,
                doc.core.net.as_ref(),
                doc.state.collab.room_lost,
                Some((share, remaining)),
                None,
                soft_deadline,
            );
            promote_drained_delegated_coverage(
                doc.core.doc_uid,
                doc.core.doc_gen,
                doc.core.net.as_ref(),
                doc.state.collab.room_lost,
                &mut doc.state.collab.outbox,
                &mut doc.state.collab.shared_cell_generation,
                &sent,
            );
            remaining -= sent.dispatched_ops;
        }
        active_report
    }

    /// 全量排空当前文档 `CollabOutbox` 中匹配当前 `(doc_uid, session_id)` 的分片（用于停放/切标签前排空）。
    pub(crate) fn drain_collab_outbox_all(&mut self) -> DrainStepReport {
        let report = drain_doc_collab_outbox(
            self.doc_uid,
            &mut self.doc.collab.outbox,
            self.net.as_ref(),
            self.doc.collab.room_lost,
            None,
            None,
            None,
        );
        promote_drained_delegated_coverage(
            self.doc_uid,
            self.doc_gen,
            self.net.as_ref(),
            self.doc.collab.room_lost,
            &mut self.doc.collab.outbox,
            &mut self.doc.collab.shared_cell_generation,
            &report,
        );
        report
    }

    pub(crate) fn promote_completed_outbox_delegated_coverage(&mut self) {
        let empty = DrainStepReport::default();
        promote_drained_delegated_coverage(
            self.doc_uid,
            self.doc_gen,
            self.net.as_ref(),
            self.doc.collab.room_lost,
            &mut self.doc.collab.outbox,
            &mut self.doc.collab.shared_cell_generation,
            &empty,
        );
    }

    /// Enforces `CollabOutbox` pending-op limits via coordinate-preserving in-order
    /// coalescing and, if still over the hard cap, explicitly transitions to offline
    /// local editing mode with a user notice (never silently drops chunks, F32).
    pub(crate) fn enforce_collab_outbox_capacity(&mut self) -> bool {
        let (compact_at, max_ops) = crate::collab_outbox::outbox_capacity_limits();
        match self.doc.collab.outbox.enforce_capacity(compact_at, max_ops) {
            crate::collab_outbox::OutboxCapacityOutcome::Overflowed {
                pending_ops,
                max_ops,
            } => {
                self.switch_to_offline_local_on_outbox_overflow(pending_ops, max_ops);
                true
            }
            crate::collab_outbox::OutboxCapacityOutcome::Ok
            | crate::collab_outbox::OutboxCapacityOutcome::Compacted { .. } => false,
        }
    }

    /// Bounds offline `rejoin_style_outbox` / `rejoin_merge_outbox` for the current
    /// document via coordinate-preserving coalescing (keeping earliest baseline and
    /// latest edit), or explicitly transitions to local offline mode on overflow (F32).
    pub(crate) fn enforce_rejoin_outbox_capacity(&mut self) -> bool {
        let (compact_at, max_ops) = crate::collab_outbox::outbox_capacity_limits();
        let uid = self.doc_uid;
        let style_total: usize = self
            .doc
            .collab
            .rejoin_style_outbox
            .iter()
            .filter(|e| e.doc_uid == uid)
            .map(|e| e.items.len())
            .sum();
        let merge_total: usize = self
            .doc
            .collab
            .rejoin_merge_outbox
            .iter()
            .filter(|e| e.doc_uid == uid)
            .count();
        if style_total.saturating_add(merge_total) <= compact_at {
            return false;
        }
        // Coalesce style entries per (coord, sheet, row, col), preserving earliest before_style.
        let mut other_styles = Vec::new();
        let mut grouped: Vec<(
            crate::cell_shift::OutboxCoord,
            usize,
            std::collections::HashMap<
                (u32, u32),
                (sheetcore::style::CellStyle, sheetcore::style::CellStyle),
            >,
        )> = Vec::new();
        for entry in std::mem::take(&mut self.doc.collab.rejoin_style_outbox) {
            if entry.doc_uid != uid {
                other_styles.push(entry);
                continue;
            }
            let pos = grouped
                .iter()
                .position(|(c, sh, _)| *c == entry.coord && *sh == entry.sheet);
            let map = if let Some(idx) = pos {
                &mut grouped[idx].2
            } else {
                grouped.push((entry.coord, entry.sheet, std::collections::HashMap::new()));
                &mut grouped.last_mut().unwrap().2
            };
            for (r, c, before, after) in entry.items {
                map.entry((r, c))
                    .and_modify(|(_, last_after)| *last_after = after.clone())
                    .or_insert((before, after));
            }
        }
        let mut new_style_total = 0usize;
        for (coord, sheet, map) in grouped {
            let mut items: Vec<_> = map
                .into_iter()
                .map(|((r, c), (before, after))| (r, c, before, after))
                .collect();
            items.sort_unstable_by_key(|&(r, c, _, _)| (r, c));
            new_style_total += items.len();
            if !items.is_empty() {
                other_styles.push(crate::cell_shift::RejoinStyleEntry {
                    doc_uid: uid,
                    coord,
                    sheet,
                    items,
                });
            }
        }
        self.doc.collab.rejoin_style_outbox = other_styles;

        // Coalesce consecutive identical-rect merge entries for this document, keeping earliest baseline.
        let mut next_merges: Vec<crate::cell_shift::RejoinMergeEntry> =
            Vec::with_capacity(self.doc.collab.rejoin_merge_outbox.len());
        let mut new_merge_total = 0usize;
        for entry in std::mem::take(&mut self.doc.collab.rejoin_merge_outbox) {
            if entry.doc_uid == uid
                && let Some(prev) = next_merges.last_mut()
                && prev.doc_uid == uid
                && prev.coord == entry.coord
                && prev.sheet == entry.sheet
                && prev.rect == entry.rect
            {
                prev.on = entry.on;
                continue;
            }
            if entry.doc_uid == uid {
                new_merge_total += 1;
            }
            next_merges.push(entry);
        }
        self.doc.collab.rejoin_merge_outbox = next_merges;

        let total_after = new_style_total.saturating_add(new_merge_total);
        if total_after > max_ops {
            self.switch_to_offline_local_on_outbox_overflow(total_after, max_ops);
            true
        } else {
            false
        }
    }

    fn switch_to_offline_local_on_outbox_overflow(&mut self, pending_ops: usize, max_ops: usize) {
        let _ = self.exit_collab_session_with_timeout(SessionExitReason::LeaveRoom, Duration::ZERO);
        self.status = format!(
            "待同步协作修改（{pending_ops} 条）超出队列上限（{max_ops} 条），已切换为本地离线编辑模式，本地修改已完整保留"
        );
    }

    pub(crate) fn stop_parked_doc_session(doc: &mut DocSession) {
        let source = doc.core.wb.path.clone();
        Self::stop_parked_doc_session_at(doc, source.as_deref());
    }

    pub(crate) fn stop_parked_doc_session_at(
        doc: &mut DocSession,
        source: Option<&std::path::Path>,
    ) {
        let reason = doc
            .state
            .collab
            .pending_exit_reason
            .take()
            .unwrap_or(SessionExitReason::CloseBackgroundTab);
        let _ = Self::exit_parked_collab_session(doc, reason, source, DEFAULT_EXIT_FLUSH_TIMEOUT);
    }

    /// 统一关闭后台停放标签的协作会话（`CloseBackgroundTab` / `CloseWindow`），
    /// 走相同的三阶段有界超时排空状态机，并将结果写入 `doc.state.collab.last_exit_report`。
    pub(crate) fn exit_parked_collab_session(
        doc: &mut DocSession,
        reason: SessionExitReason,
        source: Option<&std::path::Path>,
        timeout: Duration,
    ) -> SessionExitReport {
        doc.state.collab.pending_exit_reason = None;
        doc.state.collab.delegated_save_pending = None;
        doc.core.tasks.pending_save_requesters.clear();
        doc.core.tasks.queued_save_requesters.clear();
        if let Some(pending) = doc.state.collab.pending_host_start.take() {
            pending.cancel();
        }
        if let Some(mut hb) = doc.state.collab.host_heartbeat.take() {
            hb.stop();
        }
        doc.state.collab.clear_fw_blocked_state();
        doc.state.collab.office_editor = None;
        let async_lock_io = doc.state.collab.host_start_wake_ctx.is_some()
            && reason != SessionExitReason::CloseWindow;
        if let Some(net) = doc.core.net.as_ref() {
            net.cancel_media(0);
        }
        let (_host_session, report) = flush_and_shutdown_session_net(
            doc.core.doc_uid,
            &mut doc.state.collab.outbox,
            doc.core.net.take(),
            doc.state.collab.room_lost,
            source,
            reason,
            timeout,
            async_lock_io,
        );
        doc.state.collab.media.clear();
        doc.state.collab.peer = None;
        doc.state.collab.remote.clear();
        doc.state.collab.peers_list.clear();
        doc.state.collab.peer_range_grants.clear();
        doc.state.collab.locks = sheetcore::sync::LockTable::default();
        doc.state.collab.room_lost = false;
        doc.state.collab.host_closed_gracefully = false;
        doc.state.collab.closed_host_session = None;
        doc.state.collab.urgent_failover = false;
        doc.state.collab.failover_retry_at = None;
        doc.state.collab.joined_doc = false;
        doc.state.collab.in_snapshot = false;
        doc.state.collab.snapshot_is_delta = false;
        doc.state.collab.media.clear();
        doc.state.collab.auto_share = false;
        doc.state.collab.last_host_saved_hhmm = None;
        doc.state.collab.bump_collab_session_epoch();
        doc.state.collab.last_exit_report = Some(report.clone());
        report
    }

    pub(crate) fn demote_parked_conflicting_host(
        doc: &mut DocSession,
        demotion: HostDemotion<'_>,
    ) {
        if let Some(pending) = doc.state.collab.pending_host_start.take() {
            pending.cancel();
        }
        if let Some(mut hb) = doc.state.collab.host_heartbeat.take() {
            hb.stop();
        }
        doc.state.collab.clear_fw_blocked_state();
        doc.state.collab.office_editor = None;
        let had_guests = room_has_guests(doc.core.net.as_ref(), &doc.state.collab.peers_list);
        let my_session = doc
            .core.net
            .as_ref()
            .filter(|n| n.hosting)
            .map(|n| n.session_id.clone())
            .unwrap_or_default();
        if let Some(n) = doc.core.net.take() {
            n.cancel_media(0);
            n.shutdown();
        }
        if let Some(p) = doc.core.wb.path.as_deref() {
            if !my_session.is_empty() {
                session_lock::enqueue_withdraw_host_session(p.to_path_buf(), my_session);
                if doc.state.collab.host_start_wake_ctx.is_none() {
                    session_lock::flush_io_queue_bounded_for_path(p);
                }
            }
        }
        doc.state.collab.outbox.clear();
        doc.state.collab.peer = None;
        doc.state.collab.remote.clear();
        doc.state.collab.peers_list.clear();
        doc.state.collab.peer_range_grants.clear();
        doc.state.collab.locks = sheetcore::sync::LockTable::default();
        doc.state.collab.pending_edit = None;
        doc.state.collab.delegated_save_pending = None;
        doc.core.tasks.pending_save_requesters.clear();
        doc.core.tasks.queued_save_requesters.clear();
        doc.state.collab.my_lock = None;
        doc.state.collab.requested_lock = None;
        doc.state.collab.last_cursor = None;
        doc.state.collab.room_lost = false;
        doc.state.collab.host_closed_gracefully = false;
        doc.state.collab.closed_host_session = None;
        doc.state.collab.urgent_failover = false;
        doc.state.collab.failover_retry_at = None;
        doc.state.collab.joined_doc = false;
        doc.state.collab.in_snapshot = false;
        doc.state.collab.snapshot_is_delta = false;
        doc.state.collab.media.clear();
        doc.state.collab.clear_fw_blocked_state();
        doc.state.collab.lock_beat = None;
        doc.state.collab.collab_ui_cache = None;
        doc.state.collab.last_host_saved_hhmm = None;
        doc.state.collab.bump_collab_session_epoch();
        match demotion {
            HostDemotion::Conflict(winner) => {
                let who = if winner.user.is_empty() {
                    winner.machine.as_str()
                } else {
                    winner.user.as_str()
                };
                doc.state.collab.remote_editor = Some(who.to_string());
                if let Some(path) = doc.core.wb.path.clone() {
                    doc.state.collab.set_foreign_host_block(
                        path,
                        winner.host.clone(),
                        who.to_string(),
                        winner.session.clone(),
                        ForeignHostBlockReason::HostDemoted,
                    );
                }
                if doc.core.wb.dirty {
                    doc.state.collab.auto_share = false;
                    doc.core.tasks.autosave_after_detach = Some(false);
                    if let Some(reason) = winner
                        .negotiate_protocol()
                        .and_then(|neg| neg.denial_message(sheetcore::sync::ProtocolRole::Guest))
                    {
                        doc.state.load.push_notice(NoticeBanner {
                            level: NoticeLevel::Warn,
                            title: "后台标签页检测到不兼容协议主持人".into(),
                            detail: format!(
                                "{who}（{}）正在主持此工作簿，但{reason}。已停止本标签页重复共享并保留未保存改动。",
                                winner.host
                            ),
                            actions: vec![("检查更新".into(), NoticeAction::CheckUpdate)],
                            tag: Some("collab_protocol_upgrade"),
                            target_doc_uid: Some(doc.core.doc_uid),
                        });
                    } else {
                        doc.state.load.push_notice(NoticeBanner {
                            level: NoticeLevel::Warn,
                            title: "后台标签页检测到双主持人冲突".into(),
                            detail: format!(
                                "{who}（{}）已在主持此工作簿，已自动停止该标签页的重复共享以保护未保存改动；直接覆盖原文件已暂停，请打开协作面板加入或「另存为」保留副本。",
                                winner.host
                            ),
                            actions: vec![
                                ("打开协作面板".into(), NoticeAction::ReconnectCollab),
                                ("另存为".into(), NoticeAction::SaveAs),
                            ],
                            tag: Some("collab_conflict"),
                            target_doc_uid: Some(doc.core.doc_uid),
                        });
                    }
                }
            }
            HostDemotion::LeaseLost(reason) => {
                doc.state.collab.host_resume =
                    doc.core.wb.path.clone().map(crate::doc_session::HostResume::new);
                if had_guests {
                    doc.core.tasks.autosave_after_detach = Some(false);
                }
                doc.state.load.clear_notice_tag("collab_lock_publish_err");
                let mut detail = if reason.trim().is_empty() {
                    "共享盘协作租约长时间未能续期或已被其他主持人接管，已自动停止该后台标签页的共享以防双主持人脑裂。未保存修改已完整保留，共享盘恢复后，若无人接任且原文件未变，会自动重新共享；也可「另存为」保留副本。".to_string()
                } else {
                    format!(
                        "共享盘协作租约已失效（{reason}），已自动停止该后台标签页的共享以防双主持人脑裂。未保存修改已完整保留，共享盘恢复后，若无人接任且原文件未变，会自动重新共享；也可「另存为」保留副本。"
                    )
                };
                if had_guests {
                    detail.push_str("重新协作前不能直接保存原文件，以免覆盖接任者的内容。");
                }
                doc.state.load.push_notice(NoticeBanner {
                    level: NoticeLevel::Warn,
                    title: "后台标签页协作主持租约已失效，已自动停止共享".into(),
                    detail,
                    actions: vec![
                        ("打开协作面板".into(), NoticeAction::ReconnectCollab),
                        ("另存为".into(), NoticeAction::SaveAs),
                    ],
                    tag: Some("collab_lease_lost"),
                    target_doc_uid: Some(doc.core.doc_uid),
                });
            }
        }
    }

    pub(crate) fn demote_parked_lost_lease_host(doc: &mut DocSession, reason: &str) {
        Self::demote_parked_conflicting_host(doc, HostDemotion::LeaseLost(reason));
    }

    /// 五类主动退出协作路径的统一状态机入口（默认 2 秒有界超时）。
    pub(crate) fn exit_collab_session(&mut self, reason: SessionExitReason) -> SessionExitReport {
        self.exit_collab_session_with_timeout(reason, DEFAULT_EXIT_FLUSH_TIMEOUT)
    }

    /// 五类主动退出协作路径的统一状态机入口（支持测试传入确定性短超时以验证 `TimedOut` 分支）。
    pub(crate) fn exit_collab_session_with_timeout(
        &mut self,
        reason: SessionExitReason,
        timeout: Duration,
    ) -> SessionExitReport {
        let source = self.wb.path.clone();
        self.exit_collab_session_at(reason, source.as_deref(), timeout)
    }

    /// Finish committed edits while the original workbook and peer still match.
    /// Parking a tab keeps its network session alive and does not come through here.
    fn disconnect_active_session_with_report(
        &mut self,
        reason: SessionExitReason,
        withdraw_source: Option<&std::path::Path>,
        timeout: Duration,
    ) -> (Option<String>, SessionExitReport) {
        self.release_lock();
        let async_lock_io = self.async_host_start_wake_ctx().is_some()
            && reason != SessionExitReason::CloseWindow;
        let net = self.net.take();
        flush_and_shutdown_session_net(
            self.doc_uid,
            &mut self.doc.collab.outbox,
            net,
            self.doc.collab.room_lost,
            withdraw_source,
            reason,
            timeout,
            async_lock_io,
        )
    }

    fn exit_collab_session_at(
        &mut self,
        reason: SessionExitReason,
        source: Option<&std::path::Path>,
        timeout: Duration,
    ) -> SessionExitReport {
        if let Some(host) = self.net.as_ref().filter(|n| n.hosting) {
            host.stop_host_writes();
            // One batch can have been prefetched for the current frame. The second poll
            // drains the ordered tail still on the channel, without waiting for new input.
            for _ in 0..2 {
                if !self.net.as_ref().is_some_and(|n| n.has_pending_host_writes()) {
                    break;
                }
                self.poll_net();
            }
        }
        discard_pending_join_probe(self.doc_uid);
        self.tasks.member_join.take_if(|j| !matches!(j.step, JoinStep::Saving | JoinStep::Loading));
        self.doc.collab.pending_exit_reason = None;
        self.doc.collab.leave_when_saved = false;
        self.doc.collab.delegated_save_pending = None;
        self.tasks.pending_save_requesters.clear();
        self.tasks.queued_save_requesters.clear();
        if let Some(pending) = self.doc.collab.pending_transfer_move.take() {
            let verb = if pending.copy { "复制" } else { "移动" };
            self.doc.collab.transfer_move_rejected = Some((
                format!(
                    "{verb}工作表「{}」到「{}」",
                    pending.placed_name, pending.dst_title
                ),
                "目标协作会话已退出".into(),
            ));
        }
        self.cancel_pending_host_start();
        if self.net.is_none() && self.doc.collab.host_heartbeat.is_none() {
            let _ = self.doc.collab.outbox.clear();
            let report = SessionExitReport {
                doc_uid: self.doc_uid,
                reason,
                outcome: DeliveryFlushOutcome::NoSession,
                drained_outbox_ops: 0,
                remaining_outbox_ops: 0,
                elapsed: Duration::ZERO,
            };
            if reason == SessionExitReason::LeaveRoom {
                let had_collab_state = self.doc.collab.room_lost
                    || self.doc.collab.joined_doc
                    || self.doc.collab.in_snapshot;
                self.tasks.shared_autosave = None;
                self.doc.collab.auto_share = false;
                self.doc.collab.collab_ui_cache = None;
                if let Some(p) = self.wb.path.as_deref() {
                    session_lock::invalidate_read_cache(p);
                }
                self.clear_doc_rejoin_outboxes();
                self.reset_room_tracking();
                self.reset_struct_history();
                self.discard_room_peer();
                self.doc.collab.remote.clear();
                self.doc.collab.peers_list.clear();
        self.doc.collab.peer_range_grants.clear();
                self.doc.collab.locks = sheetcore::sync::LockTable::default();
                self.doc.collab.pending_edit = None;
                self.doc.collab.my_lock = None;
                self.doc.collab.requested_lock = None;
                self.doc.collab.last_cursor = None;
                self.doc.collab.room_lost = false;
                self.doc.collab.joined_doc = false;
                self.doc.collab.in_snapshot = false;
                self.doc.collab.snapshot_is_delta = false;
                if reason == SessionExitReason::LeaveRoom {
                    self.doc.collab.media.clear_keeping_unhydrated_remote_dispimg();
                } else {
                    self.doc.collab.media.clear();
                }
                self.doc.collab.clear_fw_blocked_state();
                self.doc.collab.lock_beat = None;
                self.doc.collab.last_host_saved_hhmm = None;
                self.doc.calc.deps_pending = false;
                self.status = "已退出局域网协作会话".into();
                if had_collab_state {
                    self.on_collab_session_boundary_changed(
                        "已退出局域网协作会话，当前 AI 会话已重置。",
                    );
                }
            }
            self.doc.collab.last_exit_report = Some(report.clone());
            self.app.last_collab_exit = Some(report.clone());
            return report;
        }

        // 先停并回收后台宿主心跳线程，杜绝 remove_for_session 后心跳线程“复活”旧 `.lock`/`.elect`
        self.stop_host_heartbeat();

        match reason {
            SessionExitReason::CloseActiveTab | SessionExitReason::NavigateOrSwitchDoc => {
                if let Some(net) = &self.net {
                    self.tasks.autosave_after_detach = if net.hosting {
                        (self.doc.collab.peers_list.len() > 1
                            && self.wb.dirty
                            && net.room_autosave().or(self.tasks.shared_autosave).unwrap_or(self.app.autosave))
                        .then_some(true)
                    } else if self.guest_can_save_local_copy() {
                        None
                    } else {
                        Some(false)
                    };
                }
            }
            SessionExitReason::LeaveRoom => {
                self.doc.collab.auto_share = false;
                // 主动离开就不会再重连补发；本地表格里的修改仍在，按普通未保存修改处理
                self.clear_doc_rejoin_outboxes();
                self.reset_room_tracking();
                self.reset_struct_history();
            }
            SessionExitReason::CloseWindow | SessionExitReason::CloseBackgroundTab => {}
        }

        self.tasks.shared_autosave = None;
        self.doc.collab.collab_ui_cache = None;

        if let Some(net) = self.net.as_ref() {
            net.cancel_media(0);
        }
        let (host_session, report) =
            self.disconnect_active_session_with_report(reason, source, timeout);
        if reason == SessionExitReason::LeaveRoom {
            self.doc.collab.media.clear_keeping_unhydrated_remote_dispimg();
        } else {
            self.doc.collab.media.clear();
        }
        if host_session.is_some() && source.is_some() && reason == SessionExitReason::CloseWindow {
            eprintln!("[net] 已撤下占用卡");
        }

        self.discard_room_peer();
        self.doc.collab.remote.clear();
        self.doc.collab.peers_list.clear();
        self.doc.collab.peer_range_grants.clear();
        self.doc.collab.locks = sheetcore::sync::LockTable::default();
        self.doc.collab.pending_edit = None;
        self.doc.collab.my_lock = None;
        self.doc.collab.requested_lock = None;
        self.doc.collab.last_cursor = None;
        self.doc.collab.room_lost = false;
        self.doc.collab.host_closed_gracefully = false;
        self.doc.collab.closed_host_session = None;
        self.doc.collab.urgent_failover = false;
        self.doc.collab.failover_retry_at = None;
        self.doc.collab.joined_doc = false;
        self.doc.collab.in_snapshot = false;
        if reason != SessionExitReason::LeaveRoom {
            self.reset_room_tracking();
        }
        self.doc.collab.snapshot_is_delta = false;
        if reason == SessionExitReason::LeaveRoom {
            self.doc.collab.media.clear_keeping_unhydrated_remote_dispimg();
        } else {
            self.doc.collab.media.clear();
        }
        self.doc.collab.clear_fw_blocked_state();
        self.doc.collab.lock_beat = None;
        self.doc.collab.last_host_saved_hhmm = None;
        if matches!(
            reason,
            SessionExitReason::CloseActiveTab | SessionExitReason::NavigateOrSwitchDoc
        ) {
            self.doc.collab.bg_editor_rx = None;
            self.doc.collab.auto_join_tried = None;
            self.doc.collab.clear_foreign_host_block();
        }
        self.doc.calc.deps_pending = false;

        if reason == SessionExitReason::LeaveRoom {
            self.show_leave_delivery(&report.outcome);
        }

        self.doc.collab.last_exit_report = Some(report.clone());
        self.app.last_collab_exit = Some(report.clone());
        self.on_collab_session_boundary_changed("已退出局域网协作会话，当前 AI 会话已重置。");
        report
    }

    /// 切换标签、关闭标签或打开新工作簿时静默释放当前活动会话，但不关闭后续自动协作开关
    pub(crate) fn detach_session_for_navigation(&mut self) {
        let reason = self
            .doc
            .collab
            .pending_exit_reason
            .take()
            .unwrap_or(SessionExitReason::NavigateOrSwitchDoc);
        let _ = self.exit_collab_session(reason);
    }

    pub(crate) fn demote_conflicting_host(&mut self, demotion: HostDemotion<'_>) {
        // Edits still being written are not in the file yet, and the save may fail.
        let saving = self.tasks.saving.is_some();
        let can_auto_rejoin = self.doc.collab.auto_share && !self.wb.dirty;
        self.doc.collab.leave_when_saved = false;
        self.cancel_pending_host_start();
        self.stop_host_heartbeat();
        self.tasks.shared_autosave = None;
        self.doc.collab.collab_ui_cache = None;
        self.release_lock();
        let had_guests = room_has_guests(self.net.as_ref(), &self.doc.collab.peers_list);
        let my_session = self
            .net
            .as_ref()
            .filter(|n| n.hosting)
            .map(|n| n.session_id.clone())
            .unwrap_or_default();
        if let Some(n) = self.net.take() {
            n.cancel_media(0);
            n.shutdown();
        }
        self.doc.collab.media.clear();
        if let Some(p) = self.wb.path.clone()
            && !my_session.is_empty()
        {
            session_lock::enqueue_withdraw_host_session(p.clone(), my_session);
            if self.async_host_start_wake_ctx().is_none() {
                session_lock::flush_io_queue_bounded_for_path(&p);
            }
        }
        self.doc.collab.outbox.clear();
        self.discard_room_peer();
        self.doc.collab.remote.clear();
        self.doc.collab.peers_list.clear();
        self.doc.collab.peer_range_grants.clear();
        self.doc.collab.locks = sheetcore::sync::LockTable::default();
        self.doc.collab.pending_edit = None;
        self.doc.collab.delegated_save_pending = None;
        self.tasks.pending_save_requesters.clear();
        self.tasks.queued_save_requesters.clear();
        self.doc.collab.my_lock = None;
        self.doc.collab.requested_lock = None;
        self.doc.collab.last_cursor = None;
        self.doc.collab.room_lost = false;
        self.doc.collab.host_closed_gracefully = false;
        self.doc.collab.closed_host_session = None;
        self.doc.collab.urgent_failover = false;
        self.doc.collab.failover_retry_at = None;
        self.doc.collab.joined_doc = false;
        self.doc.collab.in_snapshot = false;
        self.reset_room_tracking();
        self.doc.collab.snapshot_is_delta = false;
        self.doc.collab.media.clear();
        self.doc.collab.clear_fw_blocked_state();
        self.doc.collab.lock_beat = None;
        self.doc.collab.last_host_saved_hhmm = None;
        self.on_collab_session_boundary_changed("协作主持状态已变更，当前 AI 会话已重置。");
        match demotion {
            HostDemotion::Conflict(winner) => {
                self.dialogs.collab_chart_app.join_addr = winner.host.clone();
                let who = if winner.user.is_empty() {
                    winner.machine.as_str()
                } else {
                    winner.user.as_str()
                };
                if can_auto_rejoin {
                    self.join_lock(winner);
                    if self.net.is_some() {
                        return;
                    }
                    if saving
                        || self.editing.is_some()
                        || self.doc.collab.pending_edit.is_some()
                        || self.editor.dv_alert.is_some()
                    {
                        self.doc.collab.remote_editor = Some(who.to_string());
                        if let Some(path) = self.wb.path.clone() {
                            self.doc.collab.set_foreign_host_block(
                                path,
                                winner.host.clone(),
                                who.to_string(),
                                winner.session.clone(),
                                ForeignHostBlockReason::HostDemoted,
                            );
                        }
                        self.status = format!(
                            "检测到 {who}（{}）正在主持此工作簿，已停止本机重复共享；完成当前{}后将自动加入",
                            winner.host,
                            if saving { "保存" } else { "输入" },
                        );
                        eprintln!("[net] {}", self.status);
                        return;
                    }
                }
                self.doc.collab.remote_editor = Some(who.to_string());
                if let Some(path) = self.wb.path.clone() {
                    self.doc.collab.set_foreign_host_block(
                        path,
                        winner.host.clone(),
                        who.to_string(),
                        winner.session.clone(),
                        ForeignHostBlockReason::HostDemoted,
                    );
                }
                if self.wb.dirty {
                    self.tasks.autosave_after_detach = Some(false);
                }
                self.doc.collab.auto_share = false;
                self.dialogs.collab_chart_app.members_open = true;
                if let Some(reason) = winner
                    .negotiate_protocol()
                    .and_then(|neg| neg.denial_message(sheetcore::sync::ProtocolRole::Guest))
                {
                    let err_msg = format!("协作协议版本不兼容：{reason}");
                    self.dialogs.collab_chart_app.members_join_error = Some(err_msg.clone());
                    self.set_notice(NoticeBanner {
                        level: NoticeLevel::Warn,
                        title: "检测到不兼容协议主持人，已保留本地未保存改动".into(),
                        detail: format!(
                            "{who}（{}）已在主持此工作簿，但{reason}。已停止重复共享并保留本地未保存编辑，请检查更新。",
                            winner.host
                        ),
                        actions: vec![
                            ("检查更新".into(), NoticeAction::CheckUpdate),
                            ("打开协作面板".into(), NoticeAction::ReconnectCollab),
                        ],
                        tag: Some("collab_protocol_upgrade"),
                        target_doc_uid: Some(self.doc_uid),
                    });
                    self.status = err_msg;
                } else {
                    let msg = format!(
                        "检测到双主持人冲突：{who}（{}）已在主持此工作簿，已自动停止本机重复共享以保护数据完整性",
                        winner.host
                    );
                    self.set_notice(NoticeBanner {
                        level: NoticeLevel::Warn,
                        title: format!("检测到双主持人冲突，已停止本机共享（{who} 主持中）"),
                        detail: format!(
                            "{who}（{}）已在主持此工作簿，已自动停止本机重复共享以保护本地改动；直接覆盖原文件已暂停，请打开协作面板加入或「另存为」保留副本。",
                            winner.host
                        ),
                        actions: vec![
                            ("打开协作面板".into(), NoticeAction::ReconnectCollab),
                            ("另存为".into(), NoticeAction::SaveAs),
                        ],
                        tag: Some("collab_conflict"),
                        target_doc_uid: Some(self.doc_uid),
                    });
                    self.status = msg;
                }
            }
            HostDemotion::LeaseLost(reason) => {
                self.doc.collab.host_resume =
                    self.wb.path.clone().map(crate::doc_session::HostResume::new);
                if had_guests {
                    // 房间里的同事可能随时接任。此时再写原文件会让接任者保存时撞上外部修改。
                    self.tasks.autosave_after_detach = Some(false);
                }
                let mut detail = if reason.trim().is_empty() {
                    "共享盘协作租约长时间未能续期或已被其他主持人接管，已自动停止当前共享以防双主持人脑裂。本地未保存修改已完整保留，共享盘恢复后，若无人接任且原文件未变，会自动重新共享；也可「另存为」保留副本。".to_string()
                } else {
                    format!(
                        "共享盘协作租约已失效（{reason}），已自动停止当前共享以防双主持人脑裂。本地未保存修改已完整保留，共享盘恢复后，若无人接任且原文件未变，会自动重新共享；也可「另存为」保留副本。"
                    )
                };
                if had_guests {
                    detail.push_str("重新协作前不能直接保存原文件，以免覆盖接任者的内容。");
                }
                self.set_notice(NoticeBanner {
                    level: NoticeLevel::Warn,
                    title: "协作主持租约已失效，已自动停止共享".into(),
                    detail,
                    actions: vec![
                        ("打开协作面板".into(), NoticeAction::ReconnectCollab),
                        ("另存为".into(), NoticeAction::SaveAs),
                    ],
                    tag: Some("collab_lease_lost"),
                    target_doc_uid: Some(self.doc_uid),
                });
            }
        }
        eprintln!("[net] {}", self.status);
    }

    pub(crate) fn demote_lost_lease_host(&mut self, reason: &str) {
        self.demote_conflicting_host(HostDemotion::LeaseLost(reason));
    }

    /// 协作协议代际不兼容时的统一安全降级处理：
    /// - 绝不丢弃当前工作簿未保存编辑与离线暂存队列（`rejoin_*_outbox`）；
    /// - 清理远端租约/光标/断线状态，确保用户立即可继续本地单机编辑；
    /// - 停止 `auto_share` 自动撞拒循环，同时保持内网自动更新通道完全畅通并展示清晰升级引导。
    pub(crate) fn handle_protocol_mismatch_rejection(&mut self, reason: String) {
        self.cancel_pending_host_start();
        if self.doc.collab.joined_doc || self.doc.collab.room_lost {
            self.stash_own_ops_for_rejoin();
        }
        if let Some(n) = self.net.take() {
            n.cancel_media(0);
            n.shutdown();
        }
        self.doc.collab.guest_rejoin = None;
        self.doc.collab.delegated_save_pending = None;
        self.tasks.pending_save_requesters.clear();
        self.tasks.queued_save_requesters.clear();
        self.doc.collab.outbox.clear();
        self.discard_room_peer();
        self.doc.collab.remote.clear();
        self.doc.collab.peers_list.clear();
        self.doc.collab.peer_range_grants.clear();
        self.doc.collab.locks = sheetcore::sync::LockTable::default();
        self.doc.collab.pending_edit = None;
        self.doc.collab.my_lock = None;
        self.doc.collab.requested_lock = None;
        self.doc.collab.last_cursor = None;
        self.doc.collab.room_lost = false;
        self.doc.collab.host_closed_gracefully = false;
        self.doc.collab.closed_host_session = None;
        self.doc.collab.urgent_failover = false;
        self.doc.collab.failover_retry_at = None;
        self.doc.collab.joined_doc = false;
        self.doc.collab.in_snapshot = false;
        self.doc.collab.snapshot_is_delta = false;
        self.doc.collab.collab_ui_cache = None;
        self.reset_struct_history();
        self.doc.collab.shift_intro.baseline_struct_rev = 0;
        self.doc.collab.shift_intro.overlay = None;
        // The session is over, but a referenced DISPIMG may still be missing.
        // Keep the same save guard as a manual room departure.
        self.doc.collab.media.clear_keeping_unhydrated_remote_dispimg();
        self.doc.collab.auto_share = false;
        self.doc.collab.last_host_saved_hhmm = None;
        let err_msg = format!("协作协议版本不兼容：{reason}");
        self.status = err_msg.clone();
        self.dialogs.collab_chart_app.members_join_error = Some(err_msg.clone());
        self.set_notice(NoticeBanner {
            level: NoticeLevel::Warn,
            title: "协作协议版本不兼容，已切换为本地单机编辑".into(),
            detail: format!(
                "{reason}。当前未保存编辑与离线暂存改动已完整保留，可继续本地编辑并通过「检查更新」完成升级。"
            ),
            actions: vec![
                ("检查更新".into(), NoticeAction::CheckUpdate),
                ("打开协作面板".into(), NoticeAction::ReconnectCollab),
            ],
            tag: Some("collab_protocol_upgrade"),
            target_doc_uid: Some(self.doc_uid),
        });
        self.revert_pending_home_join(Some(err_msg));
        self.on_collab_session_boundary_changed("协作协议版本不兼容，当前 AI 会话已重置。");
    }

    /// The user stops sharing or leaves the room. A save of the room's file that is still being
    /// written comes first: the members take over from its receipt, and without one the next host
    /// could never save over that file.
    pub(crate) fn leave_session_when_saved(&mut self) {
        // Asking again does not wait: the save may hang on a slow share.
        if !self.doc.collab.leave_when_saved
            && self.tasks.saving.is_some()
            && room_has_guests(self.net.as_ref(), &self.doc.collab.peers_list)
        {
            self.doc.collab.leave_when_saved = true;
            self.status = "正在完成保存，随后停止共享…".into();
        } else {
            self.leave_session();
        }
    }

    pub(crate) fn leave_session(&mut self) {
        let source = self.wb.path.clone();
        self.leave_session_at(source.as_deref());
    }

    pub(crate) fn leave_session_at(&mut self, source: Option<&std::path::Path>) {
        let _ = self.exit_collab_session_at(
            SessionExitReason::LeaveRoom,
            source,
            DEFAULT_EXIT_FLUSH_TIMEOUT,
        );
    }

    fn async_host_start_wake_ctx(&self) -> Option<egui::Context> {
        if let Some(ctx) = self.doc.collab.host_start_wake_ctx.as_ref() {
            return Some(ctx.clone());
        }
        self.app
            .shared_instance_state
            .as_ref()
            .and_then(|st| st.lock().ok().and_then(|g| g.wake_ctx.clone()))
    }

    pub(crate) fn cancel_pending_host_start(&mut self) {
        if let Some(pending) = self.doc.collab.pending_host_start.take() {
            pending.cancel();
        }
    }

    /// 轮询当前及后台挂起标签页的宿主启动/接任/自动发现预检任务并在 UI 线程无阻塞收口；
    /// 若文档已切换、路径已改变或前置条件失效，自动放弃并释放 `.elect` 选主凭证。
    pub(crate) fn poll_pending_host_start(&mut self, ctx: Option<&egui::Context>) {
        if let Some(pending_ref) = self.doc.collab.pending_host_start.as_ref() {
            if pending_ref.doc_uid != self.doc_uid
                || pending_ref.wb_epoch != self.workspace.wb_epoch
                || pending_ref.path != self.wb.path
            {
                self.cancel_pending_host_start();
            } else {
                match pending_ref.rx.try_recv() {
                    Ok(outcome) => {
                        if let Some(pending) = self.doc.collab.pending_host_start.take() {
                            self.apply_host_start_outcome(
                                pending.doc_uid,
                                pending.wb_epoch,
                                pending.path.clone(),
                                pending.kind.clone(),
                                pending.allow_auto_join,
                                outcome,
                                ctx.cloned(),
                            );
                        }
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => {}
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        self.doc.collab.pending_host_start = None;
                    }
                }
            }
        }

        // 同时轮询所有后台挂起标签页的选主/顺延预检任务
        let tab_count = self.workspace.tabs.len();
        for idx in 0..tab_count {
            if idx == self.workspace.active_tab {
                continue;
            }
            let ready = match &mut self.workspace.tabs[idx] {
                TabSlot::Parked(doc) => {
                    let Some(pending_ref) = doc.state.collab.pending_host_start.as_ref() else {
                        continue;
                    };
                    if pending_ref.doc_uid != doc.core.doc_uid
                        || pending_ref.path != doc.core.wb.path
                    {
                        if let Some(p) = doc.state.collab.pending_host_start.take() {
                            p.cancel();
                        }
                        None
                    } else {
                        match pending_ref.rx.try_recv() {
                            Ok(outcome) => doc
                                .state
                                .collab
                                .pending_host_start
                                .take()
                                .map(|pending| (pending, outcome)),
                            Err(std::sync::mpsc::TryRecvError::Empty) => None,
                            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                                doc.state.collab.pending_host_start = None;
                                None
                            }
                        }
                    }
                }
                TabSlot::Active => None,
            };
            if let Some((pending, outcome)) = ready {
                let cur_epoch = self.workspace.wb_epoch;
                let _ = self.with_parked_doc_shielded(idx, |app| {
                    app.apply_host_start_outcome(
                        pending.doc_uid,
                        cur_epoch,
                        pending.path.clone(),
                        pending.kind.clone(),
                        pending.allow_auto_join,
                        outcome,
                        ctx.cloned(),
                    );
                });
            }
        }
    }

    /// 自动开房前的核对要求：`Ok(None)` 不需核对，`Ok(Some)` 须与磁盘摘要一致，`Err` 本次不开房。
    fn auto_host_check(&self) -> Result<Option<String>, ()> {
        let Some(resume) = self
            .doc
            .collab
            .host_resume
            .as_ref()
            .filter(|r| self.wb.path.as_ref() == Some(&r.path))
        else {
            return Ok(None);
        };
        // A running save changes the file before its receipt updates the known digest.
        if resume.disk_changed
            || self.tasks.saving.is_some()
            || std::time::Instant::now() < resume.next_try
        {
            return Err(());
        }
        match self.wb.try_shared_disk_digest_for_current_path() {
            Some(digest) => Ok(Some(hex::encode(digest))),
            None => Err(()),
        }
    }

    fn delay_host_resume(&mut self) {
        if let Some(resume) = self.doc.collab.host_resume.as_mut() {
            resume.next_try = std::time::Instant::now() + Duration::from_secs(5);
        }
    }

    fn launch_or_run_host_start(
        &mut self,
        kind: HostStartKind,
        takeover_from: Option<String>,
        allow_auto_join: bool,
        explicit_ctx: Option<egui::Context>,
    ) {
        let path = self.wb.path.clone();
        let verify_digest = if matches!(kind, HostStartKind::AutoHost | HostStartKind::AutoJoin) {
            match self.auto_host_check() {
                Ok(digest) => digest,
                Err(()) => return,
            }
        } else {
            None
        };
        let needs_io_preflight = path.is_some()
            || matches!(&kind, HostStartKind::Promote { old_addr, .. } if !old_addr.is_empty());
        let wake_ctx = explicit_ctx.or_else(|| self.async_host_start_wake_ctx());

        let req = HostStartPreflightRequest {
            path: path.clone(),
            kind: kind.clone(),
            my_host_session: self.my_host_session().map(|s| s.to_string()),
            takeover_from,
            auto_share_forced: debug_flags::auto_share_forced(),
            my_name: self.app.my_name.clone(),
            verify_digest,
        };

        if !needs_io_preflight || wake_ctx.is_none() {
            let never_cancelled = AtomicBool::new(false);
            let outcome = run_host_start_preflight(req, &never_cancelled);
            self.apply_host_start_outcome(
                self.doc_uid,
                self.workspace.wb_epoch,
                path,
                kind,
                allow_auto_join,
                outcome,
                wake_ctx,
            );
            return;
        }

        let ctx = wake_ctx.unwrap();
        // 去重与优先级控制：同文档同路径已有进行中的预检时，不重复起线程；
        // 用户显式点击「共享/接任」可抢占后台静默自动预检，反之自动预检绝不打断用户显式请求。
        if let Some(existing) = self.doc.collab.pending_host_start.as_ref() {
            let same_doc = existing.doc_uid == self.doc_uid
                && existing.wb_epoch == self.workspace.wb_epoch
                && existing.path == path;
            if same_doc {
                if !kind.is_explicit_user_intent()
                    || existing.kind == kind
                    || (existing.kind.is_explicit_user_intent()
                        && std::mem::discriminant(&existing.kind) == std::mem::discriminant(&kind))
                {
                    return;
                }
            }
            self.cancel_pending_host_start();
        }

        match &kind {
            HostStartKind::ManualStart => {
                self.status = "正在检测协作会话并开启共享…".into();
            }
            HostStartKind::Promote { .. } => {
                self.status = "正在检测原主持人状态并准备接任…".into();
            }
            HostStartKind::AutoHost | HostStartKind::AutoJoin => {}
        }

        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = cancelled.clone();
        let worker_wake = ctx.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let pending = PendingHostStart {
            doc_uid: self.doc_uid,
            wb_epoch: self.workspace.wb_epoch,
            path: path.clone(),
            kind: kind.clone(),
            allow_auto_join,
            cancelled,
            rx,
        };
        let spawned = std::thread::Builder::new()
            .name("cellan-host-preflight".into())
            .spawn(move || {
                let _heap_guard = crate::recalc_sched::CollectThreadHeapGuard;
                let outcome = run_host_start_preflight(req, &worker_cancelled);
                if let Err(std::sync::mpsc::SendError(unsent)) = tx.send(outcome) {
                    unsent.release_election_now();
                } else {
                    worker_wake.request_repaint();
                }
            });
        match spawned {
            Ok(_) => {
                self.doc.collab.pending_host_start = Some(pending);
            }
            Err(err) => {
                eprintln!("[net] failed to spawn host preflight worker: {err}");
                self.status = format!("开启共享失败：{err}");
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn apply_host_start_outcome(
        &mut self,
        req_doc_uid: u64,
        req_wb_epoch: u64,
        req_path: Option<PathBuf>,
        kind: HostStartKind,
        allow_auto_join: bool,
        outcome: HostStartPreflightOutcome,
        wake_ctx: Option<egui::Context>,
    ) {
        if self.doc_uid != req_doc_uid
            || self.workspace.wb_epoch != req_wb_epoch
            || self.wb.path != req_path
            || self.net.as_ref().is_some_and(|n| n.hosting)
        {
            return;
        }
        if !matches!(outcome, HostStartPreflightOutcome::ElectionBusy { .. }) {
            self.doc.collab.awaiting_initial_discovery = false;
        }
        match &kind {
            HostStartKind::AutoHost => {
                if self.net.is_some() || !self.doc.collab.auto_share {
                    self.doc.collab.awaiting_initial_discovery = false;
                    return;
                }
            }
            HostStartKind::AutoJoin => {
                if self.net.is_some() || !self.doc.collab.auto_share {
                    self.doc.collab.awaiting_initial_discovery = false;
                    return;
                }
                if self.wb.dirty {
                    self.doc.collab.awaiting_initial_discovery = false;
                    match &outcome {
                        HostStartPreflightOutcome::DeferToHost { info, .. } => {
                            self.set_collab_join_blocked_dirty_notice(info);
                        }
                        HostStartPreflightOutcome::FirewalledHost { info, .. } => {
                            self.set_collab_join_blocked_dirty_notice(info);
                            if let Some(path) = self.wb.path.clone() {
                                let who = if info.user.is_empty() {
                                    info.machine.clone()
                                } else {
                                    info.user.clone()
                                };
                                self.doc.collab.set_foreign_host_block(
                                    path,
                                    info.host.clone(),
                                    who,
                                    info.session.clone(),
                                    ForeignHostBlockReason::Firewalled,
                                );
                            }
                        }
                        _ => {}
                    }
                    return;
                }
            }
            HostStartKind::Promote {
                original_room_id, ..
            } => {
                if self.editing.is_some()
                    || self.doc.collab.pending_edit.is_some()
                    || self.editor.dv_alert.is_some()
                {
                    return;
                }
                if self.dialogs.collab_chart_app.join_addr.is_empty() && self.net.is_none() {
                    return;
                }
                // The probe may have lost a race to a reconnect to the very same
                // room. Its election guard must be dropped, not used to split it.
                if matches!(outcome, HostStartPreflightOutcome::ReadyToHost { .. })
                    && (self.doc.collab.in_snapshot || self.net.as_ref().is_some_and(|n| n.is_live()))
                {
                    return;
                }
                if self.net.as_ref().is_some_and(|n| {
                    !n.hosting
                        && !self.doc.collab.room_lost
                        && !n.connected_room_id().is_empty()
                        && n.connected_room_id() != *original_room_id
                }) {
                    return;
                }
            }
            HostStartKind::ManualStart => {}
        }

        let is_promotion = kind.is_promotion();
        match outcome {
            HostStartPreflightOutcome::Cancelled | HostStartPreflightOutcome::NoAction => {}
            HostStartPreflightOutcome::OldHostStillOnline { old_addr } => {
                self.doc.collab.urgent_failover = false;
                self.doc.collab.failover_retry_at = None;
                self.status = format!(
                    "原主持人 {old_addr} 仍在线，无需接任主持人（正在重连或请重新加入）"
                );
            }
            HostStartPreflightOutcome::DeferToHost {
                info,
                mark_auto_join_tried,
            } => {
                self.doc.collab.urgent_failover = false;
                self.doc.collab.failover_retry_at = None;
                if mark_auto_join_tried {
                    self.doc.collab.auto_join_tried = req_path;
                }
                self.defer_to_existing_host(&info, allow_auto_join);
            }
            HostStartPreflightOutcome::FirewalledHost {
                info,
                write_hint_sent,
                mark_auto_join_tried,
            } => {
                self.doc.collab.urgent_failover = false;
                self.doc.collab.failover_retry_at = None;
                let who = if info.user.is_empty() {
                    info.machine.as_str()
                } else {
                    info.user.as_str()
                };
                self.doc.collab.remote_editor = Some(who.to_string());
                self.dialogs.collab_chart_app.join_addr = info.host.clone();
                if let Some(path) = self.wb.path.clone() {
                    let disp_host = if write_hint_sent {
                        let spec = info.join_spec();
                        spec.split(',').next().unwrap_or(&spec).to_string()
                    } else {
                        info.host.clone()
                    };
                    self.doc.collab.set_foreign_host_block(
                        path,
                        disp_host,
                        who.to_string(),
                        info.session.clone(),
                        ForeignHostBlockReason::Firewalled,
                    );
                }
                if !allow_auto_join {
                    self.dialogs.collab_chart_app.members_open = true;
                }
                if write_hint_sent {
                    let spec = info.join_spec();
                    let disp = spec.split(',').next().unwrap_or(&spec).to_string();
                    self.status = format!(
                        "检测到 {who}（{disp}）正在打开此文件，但无法连接（已在对方顶部提示一键放行防火墙）"
                    );
                    self.announce_firewalled_host(who, &disp, &info.session);
                } else {
                    self.status = format!(
                        "检测到 {who}（{}）正在打开此文件（对方防火墙可能未放行协作端口）",
                        info.host
                    );
                    self.announce_firewalled_host(who, &info.host, &info.session);
                }
                if mark_auto_join_tried {
                    self.doc.collab.auto_join_tried = req_path;
                }
            }
            HostStartPreflightOutcome::DiskNotVerified { changed: false } => self.delay_host_resume(),
            HostStartPreflightOutcome::DiskNotVerified { changed: true } => {
                if let Some(resume) = self.doc.collab.host_resume.as_mut() {
                    resume.disk_changed = true;
                }
                self.clear_notice_tag("collab_join_denied");
                self.set_notice(NoticeBanner {
                    level: NoticeLevel::Warn,
                    title: "原文件已被更新，未自动恢复共享".into(),
                    detail: "离线期间原文件已有新的保存。请先「另存为」保留本机修改，再重新打开原文件。".into(),
                    actions: vec![("另存为".into(), NoticeAction::SaveAs)],
                    tag: Some("collab_lease_lost"),
                    target_doc_uid: Some(self.doc_uid),
                });
            }
            HostStartPreflightOutcome::ElectionBusy {
                mark_auto_join_tried,
            } => {
                self.delay_host_resume();
                if mark_auto_join_tried {
                    self.doc.collab.auto_join_tried = req_path;
                }
                if is_promotion || self.doc.collab.room_lost {
                    self.doc.collab.failover_retry_at =
                        Some(std::time::Instant::now() + Duration::from_millis(150));
                }
                if !allow_auto_join {
                    self.status = "另一个窗口正在建立共享会话，稍后将自动连入".into();
                }
            }
            HostStartPreflightOutcome::ReadyToHost {
                session_id,
                started_ms,
                election,
                is_remote_share,
                mark_auto_join_tried,
            } => {
                self.doc.collab.urgent_failover = false;
                self.doc.collab.failover_retry_at = None;
                if mark_auto_join_tried {
                    self.doc.collab.auto_join_tried = req_path;
                }
                self.doc.collab.ready_host_start = Some(ReadyHostStart {
                    session_id,
                    started_ms,
                    election,
                    is_remote_share,
                    is_promotion,
                    wake_ctx,
                });
                self.start_host_with_options(None, allow_auto_join);
            }
        }
    }

    pub(crate) fn poll_pending_dir_share_results(&mut self) {
        if !session_lock::has_pending_dir_share_results() {
            return;
        }
        let active_uid = self.doc_uid;
        let parked_uids: Vec<u64> = self
            .workspace
            .tabs
            .iter()
            .filter_map(|tab| match tab {
                TabSlot::Parked(doc) => Some(doc.core.doc_uid),
                TabSlot::Active => None,
            })
            .collect();
        let results = session_lock::take_dir_share_results_matching(|uid| {
            uid == active_uid || parked_uids.contains(&uid)
        });
        for (doc_uid, path, en, res) in results {
            if doc_uid == self.doc_uid {
                self.doc.collab.collab_ui_cache = None;
                self.doc.collab.collab_ui_probe_rx = None;
                self.doc.collab.collab_ui_probe_path = None;
                if self.wb.path.as_ref() != Some(&path) {
                    continue;
                }
                match res {
                    Ok(()) => {
                        if en {
                            self.doc.collab.auto_share = true;
                            if self.net.is_none() && self.can_auto_share(&path) {
                                self.start_host_auto(&path);
                            }
                        }
                        self.status = if en {
                            "已标记为协作目录，其他用户打开同一文件即可自动进入实时协作".into()
                        } else {
                            "已取消当前目录的协作共享标记".into()
                        };
                    }
                    Err(e) => self.status = format!("设置协作目录失败：{e}"),
                }
            } else {
                for tab in &mut self.workspace.tabs {
                    if let TabSlot::Parked(doc) = tab {
                        if doc.core.doc_uid == doc_uid {
                            doc.state.collab.collab_ui_cache = None;
                            doc.state.collab.collab_ui_probe_rx = None;
                            doc.state.collab.collab_ui_probe_path = None;
                            if res.is_ok() && en && doc.core.wb.path.as_ref() == Some(&path) {
                                doc.state.collab.auto_share = true;
                            }
                            break;
                        }
                    }
                }
            }
        }
    }

    /// 宿主没了：通过原子选主以当前手里的数据接任，多人同时接任时只有一个升任宿主、其余自动转连赢家
    pub(crate) fn promote_to_host(&mut self) {
        let graceful = self.doc.collab.host_closed_gracefully;
        let expected_dead = self.doc.collab.closed_host_session.clone();
        self.promote_to_host_with_takeover(expected_dead, graceful, None);
    }

    fn promote_to_host_with_takeover(
        &mut self,
        expected_dead: Option<String>,
        host_closed_gracefully: bool,
        explicit_ctx: Option<egui::Context>,
    ) {
        if self.editing.is_some()
            || self.doc.collab.pending_edit.is_some()
            || self.editor.dv_alert.is_some()
        {
            self.status = "请完成或取消当前输入后再接任协作主持人".into();
            return;
        }
        if self.dialogs.collab_chart_app.join_addr.is_empty() && self.net.is_none() {
            return;
        }
        if self.net.as_ref().is_some_and(|n| n.hosting) {
            return;
        }
        let old_addr = self
            .net
            .as_ref()
            .map(|n| n.addr.clone())
            .unwrap_or_else(|| self.dialogs.collab_chart_app.join_addr.trim().to_string());
        let original_room_id = self
            .net
            .as_ref()
            .map(|n| n.connected_room_id())
            .unwrap_or_default();
        let prev_session = expected_dead
            .filter(|s| !s.is_empty())
            .or_else(|| self.doc.collab.closed_host_session.clone().filter(|s| !s.is_empty()))
            .or_else(|| (!original_room_id.is_empty()).then(|| original_room_id.clone()));
        // 选主可能转为跟随已接任的宿主。成功取得宿主身份前保留原连接和待确认编辑。
        self.launch_or_run_host_start(
            HostStartKind::Promote {
                old_addr,
                original_room_id,
                host_closed_gracefully,
            },
            prev_session,
            true,
            explicit_ctx,
        );
    }

    pub(crate) fn finish_guest_promotion(&mut self) {
        if self.is_shared_client_source()
            && let Some((_, pending)) = self.doc.collab.pending_ooxml.take()
            && self
                .wb
                .rebase_shared_ooxml_disk_base(pending.saved, Some(pending.previous))
        {
            self.doc.collab.wb_base_hash = hex::encode(pending.saved);
            self.tasks.base_hash_rx = None;
        }
        self.doc.collab.pending_ooxml = None;
        self.stop_host_heartbeat();
        self.clear_doc_rejoin_outboxes();
        self.reset_room_tracking();
        self.reset_struct_history();
        if let Some(n) = self.net.take() {
            n.cancel_media(0);
            n.shutdown();
        }
        self.doc.collab.media.clear();
        self.doc.collab.outbox.clear();
        self.discard_room_peer();
        self.doc.collab.remote.clear();
        self.doc.collab.peers_list.clear();
        self.doc.collab.peer_range_grants.clear();
        self.doc.collab.locks = sheetcore::sync::LockTable::default();
        self.doc.collab.pending_edit = None;
        self.doc.collab.delegated_save_pending = None;
        self.tasks.pending_save_requesters.clear();
        self.tasks.queued_save_requesters.clear();
        self.doc.collab.my_lock = None;
        self.doc.collab.requested_lock = None;
        self.doc.collab.room_lost = false;
        self.doc.collab.host_closed_gracefully = false;
        self.doc.collab.closed_host_session = None;
        self.doc.collab.urgent_failover = false;
        self.doc.collab.failover_retry_at = None;
        self.clear_notice_tag("collab_lost");
        self.doc.collab.joined_doc = false;
        self.doc.collab.in_snapshot = false;
        self.doc.collab.snapshot_is_delta = false;
        self.doc.collab.media.clear();
        self.doc.collab.clear_fw_blocked_state();
        self.doc.collab.lock_beat = None;
        self.doc.collab.clear_foreign_host_block();
        self.doc.collab.last_host_saved_hhmm = None;
        self.tasks.clear_foreign_host_autosave_pause();
        self.doc.calc.deps_pending = false;
        self.realign_audit_after_takeover();
        self.on_collab_session_boundary_changed("协作角色已变更，当前 AI 会话已重置。");
    }

    /// 放行协作端口：弹 UAC 让用户确认，成功后同事才连得进来。
    /// 只在用户点按钮时执行，不改任何安全设置里的其它项。
    /// 授权窗口可能停留很久，因此在后台等待，结果由 [`Self::poll_firewall_job`] 接收。
    pub(crate) fn open_firewall_port(&mut self) {
        if self.app.firewall_job.is_some() {
            self.status = "正在等待管理员授权，请在弹出的 Windows 窗口中确认".into();
            return;
        }
        let port = self.active_net_port();
        if !(7878..=7898).contains(&port) {
            self.set_status_warn(format!("规则只适用于 7878-7898，未覆盖此次协作端口 {port}，未申请更改"));
            return;
        }
        let (tx, result) = std::sync::mpsc::channel();
        let wake = self.caches.ui_ctx.clone();
        crate::bg_gate::spawn_named("cellan-firewall", move || {
            let _ = tx.send(add_firewall_rule());
            if let Some(ctx) = wake {
                ctx.request_repaint();
            }
        });
        self.remember_firewall_job(crate::app_state::FirewallJob {
            doc_uid: self.doc_uid,
            path: self.wb.path.clone(),
            port,
            result,
        });
        self.status = "正在请求管理员授权放行协作端口，请在弹出的 Windows 窗口中确认".into();
    }

    fn remember_firewall_job(&mut self, job: crate::app_state::FirewallJob) {
        self.app.firewall_session_epoch = Some(self.doc.collab.collab_session_epoch);
        self.app.firewall_job = Some(job);
    }

    pub(crate) fn poll_firewall_job(&mut self) {
        let Some(job) = self.app.firewall_job.as_ref() else { return };
        let res = match job.result.try_recv() {
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Ok(res) => res,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                Err(std::io::Error::other("后台任务异常退出"))
            }
        };
        let Some(job) = self.app.firewall_job.take() else { return };
        let session = self.app.firewall_session_epoch.take();
        let covered = (7878..=7898).contains(&job.port);
        let same_session = |net: Option<&net::Net>, epoch: u64| {
            net.map(|n| n.port).filter(|p| *p != 0).unwrap_or_else(net::port) == job.port
                && session.map_or(net.is_none(), |expected| expected == epoch)
        };
        let active = self.doc_uid == job.doc_uid && self.wb.path == job.path
            && same_session(self.net.as_ref(), self.doc.collab.collab_session_epoch);
        let mut cleared = false;
        if matches!(res, Ok(true)) && covered {
            if active {
                self.doc.collab.clear_fw_blocked_state();
                cleared = true;
            }
            for tab in &mut self.workspace.tabs {
                if let TabSlot::Parked(doc) = tab
                    && doc.core.doc_uid == job.doc_uid && doc.core.wb.path == job.path
                    && same_session(doc.core.net.as_ref(), doc.state.collab.collab_session_epoch)
                {
                    doc.state.collab.clear_fw_blocked_state();
                    cleared = true;
                }
            }
            if cleared && let Some(p) = job.path {
                session_lock::enqueue_clear_join_blocked_hint(p);
            }
        }
        self.status = match res {
            Ok(true) if !covered => format!("规则只适用于 7878-7898，未覆盖此次协作端口 {}", job.port),
            Ok(true) if !cleared => "原协作会话或端口已变更，请重新检查连接".into(),
            Ok(true) => format!("已为协作端口段 7878-7898（本次 {}）添加防火墙入站规则", job.port),
            Ok(false) => "未添加防火墙规则（可能已取消管理员授权）".into(),
            Err(e) => format!("打开防火墙设置失败：{e}"),
        };
        eprintln!("[net] {}", self.status);
    }

    pub(crate) fn start_host(&mut self) {
        self.start_host_with_options(None, false);
    }

    pub(crate) fn defer_to_existing_host(&mut self, info: &session_lock::LockInfo, allow_auto_join: bool) {
        if allow_auto_join {
            self.join_lock(info);
            return;
        }
        if let Some(reason) = info
            .negotiate_protocol()
            .and_then(|neg| neg.denial_message(sheetcore::sync::ProtocolRole::Guest))
        {
            self.dialogs.collab_chart_app.join_addr = info.host.clone();
            self.dialogs.collab_chart_app.members_open = true;
            self.handle_protocol_mismatch_rejection(reason);
            return;
        }
        let who = if info.user.is_empty() {
            info.machine.as_str()
        } else {
            info.user.as_str()
        };
        self.doc.collab.remote_editor = Some(who.to_string());
        if let Some(path) = self.wb.path.clone() {
            self.doc.collab.set_foreign_host_block(
                path,
                info.host.clone(),
                who.to_string(),
                info.session.clone(),
                if self.wb.dirty {
                    ForeignHostBlockReason::DirtyAutoJoinBlocked
                } else {
                    ForeignHostBlockReason::SaveIntercepted
                },
            );
        }
        self.dialogs.collab_chart_app.join_addr = info.host.clone();
        self.dialogs.collab_chart_app.members_open = true;
        self.status = format!(
            "检测到 {who}（{}）正在主持此文件的协作，已为你填入地址，请点击「加入」避免双主持人冲突",
            info.host
        );
    }

    fn start_host_with_options_and_ctx(
        &mut self,
        takeover_from: Option<&str>,
        allow_auto_join: bool,
        kind: HostStartKind,
        explicit_ctx: Option<egui::Context>,
    ) {
        if self.net.as_ref().is_some_and(|n| n.hosting) {
            return;
        }
        self.launch_or_run_host_start(
            kind,
            takeover_from.map(|s| s.to_string()),
            allow_auto_join,
            explicit_ctx,
        );
    }

    pub(crate) fn start_host_with_options(&mut self, takeover_from: Option<&str>, allow_auto_join: bool) {
        if self.net.as_ref().is_some_and(|n| n.hosting) {
            self.doc.collab.ready_host_start = None;
            return;
        }
        // Also reached after asynchronous preflight. A save receipt can leave
        // process-only handles live even after the file itself has real slots.
        if !sheetcore::cell_shift_patch::CellShiftOverlay::native_room_ready(&self.wb) {
            self.cancel_pending_host_start();
            self.doc.collab.ready_host_start = None;
            self.doc.collab.awaiting_initial_discovery = false;
            self.delay_host_resume();
            if allow_auto_join {
                self.doc.collab.auto_join_tried = self.wb.path.clone();
            }
            self.status = "请先保存并重新打开工作簿，再共享新导入的单元格图片".into();
            return;
        }
        let Some(ReadyHostStart {
            session_id,
            started_ms,
            mut election,
            is_remote_share,
            is_promotion,
            wake_ctx,
        }) = self.doc.collab.ready_host_start.take()
        else {
            let kind = if allow_auto_join {
                HostStartKind::AutoHost
            } else {
                HostStartKind::ManualStart
            };
            self.start_host_with_options_and_ctx(takeover_from, allow_auto_join, kind, None);
            return;
        };
        let site = rand_site();
        // 优先使用用户显式设置的房间口令；
        // 手动点「共享当前文件」且未设口令时，无论文件是否加密，每次共享均独立生成 12 位随机邀请码（停止共享即失效，且加密文件绝不写入占用卡）；
        // 共享盘自动协作时：加密文件按文件打开密码派生（仅已解锁原文件的用户可自动连入），普通文件生成 256 位随机密钥写入占用卡。
        let user_room_pw = self.doc.collab.room_password.trim().to_string();
        let workbook_encrypted = self.wb.password_protected();
        let (secret, lock_secret) = if !user_room_pw.is_empty() {
            (user_room_pw, String::new())
        } else if !allow_auto_join || (is_promotion && self.wb.path.is_none()) {
            match session_lock::new_invite_code() {
                Ok(code) => {
                    let ls = if self.wb.path.is_some() && !workbook_encrypted {
                        code.clone()
                    } else {
                        String::new()
                    };
                    (code, ls)
                }
                Err(e) => {
                    self.status = format!("开启共享失败：{e}");
                    return;
                }
            }
        } else {
            let auto_open_pw = self.workbook_open_password_secret();
            if !auto_open_pw.is_empty() {
                (auto_open_pw, String::new())
            } else if self.wb.path.is_none() {
                self.status = "尚未保存的工作簿开启共享前，请先在协作面板设置口令".into();
                self.dialogs.collab_chart_app.members_open = true;
                return;
            } else {
                match session_lock::new_room_secret() {
                    Ok(s) => (s.clone(), s),
                    Err(e) => {
                        self.status = format!("开启共享失败：{e}");
                        return;
                    }
                }
            }
        };
        let share_secret_for_net = if allow_auto_join && workbook_encrypted && self.doc.collab.room_password.trim().is_empty() {
            String::new()
        } else {
            secret.clone()
        };
        // A temporarily unavailable backing package is not proof of a lost
        // remote image. Read once, and exclude Excel NULL placeholders up front.
        let parts: std::collections::BTreeSet<_> = self.wb.unloaded_picture_parts()
            .filter(|p| !doc_io::pictures::is_lost_picture(p)).map(str::to_owned).collect();
        let mut missing = std::collections::HashSet::new();
        if !parts.is_empty() {
            let found = self.wb.media_packages().find_pictures(&parts);
            if !found.package_opened() && self.wb.media_package_source().is_some() {
                self.status = "暂时无法读取工作簿中的图片，请恢复源文件后再开启共享。已保留原有图片。".into();
                self.delay_host_resume();
                return;
            }
            missing.extend(parts.into_iter().filter(|p| found.holds(p) != Some(true)));
        }
        // Unconditionally rebase any pending shared disk revision BEFORE
        // `host_auto_avoiding_ports` (`seed_snapshot`, `sync_app_overlay_state`,
        // `set_base_hash`, and `ready.send(())`), even when `net.is_none() && !room_lost`,
        // so no joining peer or checkpoint ever sees the stale pre-promotion disk digest.
        if self.is_shared_client_source()
            && let Some((_, pending)) = self.doc.collab.pending_ooxml.as_ref()
        {
            let (saved, previous) = (pending.saved, pending.previous);
            if self.wb.rebase_shared_ooxml_disk_base(saved, Some(previous)) {
                self.doc.collab.wb_base_hash = hex::encode(saved);
                self.tasks.base_hash_rx = None;
                self.doc.collab.pending_ooxml = None;
            }
        }
        // Must run before the shared baseline is taken from `self.wb`.
        self.abort_pending_ai_writes_before_hosting();
        let mut peer = Peer::new(site);
        match net::host_auto_avoiding_ports(
            election.as_ref().map_or(&[], |e| e.legacy_ports.as_slice()),
            site,
            self.app.my_name.clone(),
            self.wb.title(),
            secret,
            session_id.clone(),
            started_ms,
            |n| {
                // This callback runs after a successful bind and all fallible
                // host setup, immediately before the first snapshot is exposed.
                let stripped = self.wb.strip_unloaded_picture_parts(&missing);
                let missing_dispimg = self.doc.collab.media.unhydrated_remote_dispimg_ids(&self.wb);
                if stripped > 0 || !missing_dispimg.is_empty() {
                    let (title, detail) = match (stripped, missing_dispimg.len()) {
                        (p, 0) => (
                            "接任主持前已移除未下载完成的图片".to_string(),
                            format!(
                                "原主持人断开前有 {p} 张远端图片尚未传输完成，已从当前工作簿移除以避免后续共享或另存损坏。"
                            ),
                        ),
                        (0, d) => (
                            "接任主持前检测到未下载完成的单元格图片".to_string(),
                            format!(
                                "原主持人断开前有 {d} 张单元格嵌入图片（DISPIMG）尚未传输完成，本地缺少图片数据；请核对或重新插入后再保存。"
                            ),
                        ),
                        (p, d) => (
                            "接任主持前已处理未下载完成的图片".to_string(),
                            format!(
                                "原主持人断开前有 {p} 张远端浮动图片（已移除）及 {d} 张单元格嵌入图片（DISPIMG，本地缺少图片数据）尚未传输完成，请核对后再保存。"
                            ),
                        ),
                    };
                    self.set_notice(NoticeBanner {
                        level: NoticeLevel::Warn,
                        title,
                        detail,
                        actions: Vec::new(),
                        tag: Some("collab_skipped_pictures"),
                        target_doc_uid: Some(self.doc_uid),
                    });
                }
                // O(页数) CoW 快照建立只读基准（零百万格逐格建树、零 UI 线程图片 ZIP/Base64 读取）
                self.wb.calc_manual |= self.doc.calc.manual_calc;
                peer.seed_workbook(&self.wb);
                // Seed before accepting the first connection, even on a fast local join.
                n.update_solo_autosave(self.tasks.shared_autosave.unwrap_or(self.app.autosave));
                n.enable_cell_shift_authority();
                n.seed_snapshot(
                    &peer,
                    &self.wb,
                    Cursor {
                        sheet: self.sheet_idx,
                        site,
                        name: self.app.my_name.clone(),
                        color: (site % 7) as u8,
                        row: self.sel.0,
                        col: self.sel.1,
                        end_row: Some(self.sel_end.0),
                        end_col: Some(self.sel_end.1),
                    },
                );
                n.sync_app_overlay_state(&self.wb, self.doc.calc.manual_calc);
                if !self.wb.dirty && !self.doc.collab.wb_base_hash.is_empty() {
                    n.set_base_hash(self.doc.collab.wb_base_hash.clone());
                }
            },
        ) {
            Ok(mut n) => {
                if let Some(guard) = election.as_mut() {
                    guard.disarm();
                }
                let was_in_room = self.net.is_some() || self.doc.collab.room_lost;
                if was_in_room {
                    self.finish_guest_promotion();
                    n.sync_app_overlay_state(&self.wb, self.doc.calc.manual_calc);
                    if !self.wb.dirty && !self.doc.collab.wb_base_hash.is_empty() {
                        n.set_base_hash(self.doc.collab.wb_base_hash.clone());
                    }
                } else {
                    self.doc.collab.pending_ooxml = None;
                }
                n.lock_secret = lock_secret.clone();
                n.share_secret = share_secret_for_net;
                let port = n.port;
                self.doc.collab.peers_list = vec![(site, self.app.my_name.clone(), (site % 7) as u8)];
                self.doc.collab.last_cursor = Some((self.sheet_idx, self.sel.0, self.sel.1, self.sel_end.0, self.sel_end.1));
                self.doc.collab.joined_doc = false;
                self.doc.collab.in_snapshot = false;
                self.doc.collab.snapshot_is_delta = false;
                self.doc.collab.awaiting_initial_discovery = false;
                self.doc.collab.delegated_save_pending = None;
                self.doc.collab.media.clear();
                self.doc.collab.clear_fw_blocked_state();
                self.doc.collab.collab_ui_cache = None;
                self.clear_notice_tag("collab_fw_blocked");
                self.clear_notice_tag("collab_join_blocked_dirty");
                self.clear_notice_tag("collab_join_denied");
                self.clear_notice_tag("collab_lease_lost");
                if let Some(p) = self.wb.path.as_deref() {
                    session_lock::invalidate_read_cache(p);
                }
                self.doc.collab.peer = Some(peer);
                let host_pivots_digest = sheetcore::pivot_sync::pivots_digest(&self.wb);
                self.doc.collab.shift_intro.synced_pivots_digest = Some(host_pivots_digest);
                self.doc.collab.shift_intro.last_known_pivots_digest = Some(host_pivots_digest);
                if let Ok(kp) = self.ensure_audit_keypair() {
                    n.announce_audit_identity(&self.app.my_name, &kp);
                    self.doc.audit.audit_state.peer_identities.insert(
                        site,
                        audit_store::current_author(&self.app.my_name, &kp),
                    );
                }
                if let Some(log) = self.wb.audit.log.as_ref() {
                    n.broadcast_audit_sync(log);
                }
                self.doc.collab.outbox.clear();
                if let Some(ctx) = wake_ctx.as_ref() {
                    n.set_wake_ctx(ctx);
                } else if let Some(ctx) = self.async_host_start_wake_ctx() {
                    n.set_wake_ctx(&ctx);
                }
                self.net = Some(n);
                self.doc.collab.guest_rejoin = None;
                self.doc.collab.join_backoff = None;
                self.doc.collab.host_resume = None;
                self.doc.collab.clear_foreign_host_block();
                self.doc.collab.last_host_saved_hhmm = None;
                self.tasks.clear_foreign_host_autosave_pause();
                self.clear_notice_tag("collab_fw_blocked");
                self.clear_notice_tag("collab_join_blocked_dirty");
                self.clear_notice_tag("collab_join_denied");
                self.clear_notice_tag("collab_conflict");
                if was_in_room {
                    self.undo.begin_host_history(site);
                } else {
                    let carried = self.undo.begin_host_history_with_links(site, &self.wb, || {
                        getrandom::u64().ok().filter(|id| *id != 0)
                    });
                    if let Some(net) = &self.net {
                        carried.iter().for_each(|step| net.seed_room_history(step));
                    }
                }
                self.on_collab_session_boundary_changed("已开启局域网协作共享，当前 AI 会话已重置。");
                let ips = session_lock::local_lan_ips();
                let primary_addr = format!("{}:{port}", ips[0]);
                // 在隐藏协作目录放占用卡并拉起独立后台宿主心跳线程：
                // - 本地盘同步落盘首卡后由后台心跳线程每 5 秒续期；
                // - UNC 或 Windows 映射网络驱动器（DRIVE_REMOTE）由可取消的后台心跳线程立即执行首轮落盘（避免阻塞 UI，且退出时同步回收绝不复活死卡）。
                if let Some(p) = self.wb.path.clone() {
                    let peer_count = self
                        .net
                        .as_ref()
                        .and_then(|net| net.host_peer_count())
                        .unwrap_or(1);
                    let peer_counter = self
                        .net
                        .as_ref()
                        .and_then(|net| net.host_peer_counter());
                    let net_alive = self.net.as_ref().map(|net| net.alive_flag());
                    let defer_initial_write =
                        is_remote_share || session_lock::is_remote_network_share(&p);
                    if !defer_initial_write {
                        let hosts: Vec<String> = ips.iter().map(|ip| format!("{ip}:{port}")).collect();
                        session_lock::enqueue_write_session_full(
                            p.clone(),
                            primary_addr.clone(),
                            hosts,
                            self.app.my_name.clone(),
                            session_id.clone(),
                            started_ms,
                            lock_secret.clone(),
                            Some(peer_count),
                            true,
                        );
                        if wake_ctx.is_none() {
                            session_lock::flush_io_queue_bounded_for_path(&p);
                        }
                    } else {
                        session_lock::invalidate_read_cache(&p);
                    }
                    self.stop_host_heartbeat();
                    self.doc.collab.host_heartbeat = Some(HostHeartbeat::start(
                        p,
                        port,
                        self.app.my_name.clone(),
                        session_id.clone(),
                        started_ms,
                        lock_secret.clone(),
                        peer_counter,
                        net_alive,
                        wake_ctx,
                        defer_initial_write,
                    ));
                    self.doc.collab.lock_beat = Some(std::time::Instant::now());
                }
                if is_promotion {
                    let active_port = self.active_net_port();
                    self.status = format!(
                        "已接任主持人，其他用户可通过此地址重新加入：{}:{}",
                        local_ip_hint(),
                        active_port
                    );
                    eprintln!("[net] 接任主持人 {}", self.status);
                } else if !allow_auto_join {
                    let doc_label = self.tab_title(self.workspace.active_tab);
                    self.status = format!(
                        "已开启单文件共享「{doc_label}」（不共享本地文件夹），点「复制邀请」发给其他用户即可加入"
                    );
                }
                eprintln!("[net] 已开启共享 {primary_addr}");
            }
            Err(e) => {
                // `election` 离开作用域自动释放 `.elect`（远端共享盘走后台线程释放）
                self.status = format!("共享失败: {e}");
            }
        }
    }

    pub(crate) fn can_auto_share(&self, path: &std::path::Path) -> bool {
        self.doc.collab.auto_share
            && (debug_flags::auto_share_forced() || session_lock::is_network_path(path))
    }

    /// 周期发现与无感故障转移（每 3 秒）：
    /// 1. 即使文件从本机盘符打开，只要同目录出现同事的新鲜占用卡，也立即自动连入；
    /// 2. 共享盘/SMB 共享目录无卡时自动当选宿主；
    /// 3. 原宿主关闭文件或离线后，存活成员自动接任宿主或转连新宿主，全程静默无感。
    #[allow(dead_code)]
    pub(crate) fn auto_discovery_tick(&mut self) {
        if !self.doc.collab.auto_share {
            return;
        }
        if self.net.as_ref().is_some_and(|n| n.hosting) {
            return;
        }
        if self.net.is_some() && !self.doc.collab.room_lost {
            return;
        }
        let Some(path) = self.wb.path.clone() else { return };
        let due = self
            .doc.collab.auto_tick
            .map(|t| t.elapsed().as_secs() >= 3)
            .unwrap_or(true);
        if !due {
            return;
        }
        self.doc.collab.auto_tick = Some(std::time::Instant::now());

        // 若此前连接的宿主已退出（room_lost），使用统一快速故障转移探测检查是否应立即接任或转连新宿主
        if self.doc.collab.room_lost && self.net.is_some() {
            let cur_addr = self.net.as_ref().map(|n| n.addr.clone()).unwrap_or_default();
            let cur_room = self
                .net
                .as_ref()
                .map(|n| n.connected_room_id())
                .unwrap_or_default();
            let prev_sess = self
                .doc
                .collab
                .closed_host_session
                .as_deref()
                .filter(|s| !s.is_empty())
                .or_else(|| (!cur_room.is_empty()).then_some(cur_room.as_str()));
            let graceful = self.doc.collab.host_closed_gracefully;
            match session_lock::probe_failover(
                &path,
                self.my_host_session(),
                prev_sess,
                &cur_addr,
                graceful,
            ) {
                session_lock::FailoverProbe::PromoteNow { expected_dead } => {
                    if self.can_auto_share(&path) {
                        self.promote_to_host_with_takeover(expected_dead, graceful, None);
                    }
                }
                session_lock::FailoverProbe::JoinNewHost(info) => {
                    self.join_lock(&info);
                }
                session_lock::FailoverProbe::WaitElection
                | session_lock::FailoverProbe::OldHostAlive(_)
                | session_lock::FailoverProbe::UnreachableButFresh(_) => {}
            }
            return;
        }

        // 同目录下只要发现同事的可达占用卡（含跨机时钟偏差 `!is_fresh`），立即加入；
        // 若对方心跳/文件时钟新鲜但端口超时则写防火墙提示，仅在无卡或确认 Dead 时才自动选主开房。
        if let Some(info) = session_lock::read(&path) {
            if self.is_foreign_lock(&info) {
                match session_lock::probe_host_for_file(&path, &info) {
                    session_lock::HostLiveness::Reachable => {
                        eprintln!("[net] 探测通过，加入 {}", info.host);
                        self.join_lock(&info);
                        return;
                    }
                    session_lock::HostLiveness::UnreachableButFresh => {
                        let spec = info.join_spec();
                        let disp = spec.split(',').next().unwrap_or(&spec);
                        let who = if info.user.is_empty() {
                            info.machine.clone()
                        } else {
                            info.user.clone()
                        };
                        self.doc.collab.remote_editor = Some(who.clone());
                        self.doc.collab.set_foreign_host_block(
                            path.clone(),
                            disp.to_string(),
                            who,
                            info.session.clone(),
                            ForeignHostBlockReason::Firewalled,
                        );
                        let p_hint = path.clone();
                        let me_hint = self.app.my_name.clone();
                        session_lock::enqueue_write_join_blocked_hint(p_hint, me_hint);
                        self.status = format!(
                            "检测到其他用户正在打开此文件，但无法连接 {disp}（请提醒对方点击「放行防火墙」）"
                        );
                        eprintln!("[net] 探测失败 {spec}");
                        return;
                    }
                    session_lock::HostLiveness::Dead => {}
                }
            }
        }
        // 没有卡（或卡确认已死亡）时，仅对共享盘/共享文件夹/同步盘自动选主开房
        if !self.can_auto_share(&path) {
            return;
        }
        self.start_host_with_options(None, true);
    }

    fn has_unsent_or_unconfirmed_guest_edits(&self) -> bool {
        self.net.as_ref().is_some_and(|n| !n.hosting
            && (n.has_unconfirmed_guest_edits() || !self.doc.collab.outbox.is_empty()))
    }

    /// 接管失败的访客能否用保留的基线核对这张占用卡上的主持人。
    fn can_retry_guest_rejoin(&self, info: &session_lock::LockInfo) -> bool {
        self.net.is_none()
            && self.wb.dirty
            && self.is_shared_client_source()
            && !info.session.is_empty()
            && self.doc.collab.guest_rejoin.as_ref()
                .is_some_and(|r| r.room_id == self.doc.collab.shift_intro.room_id)
    }

    /// 监视线程发现的占用卡现在是否可以自动加入。同一张卡刚拒绝过时退避，换了卡立即重试。
    fn auto_join_due(&self, info: &session_lock::LockInfo) -> bool {
        self.doc.collab.join_backoff.as_ref().is_none_or(|b| {
            (!b.blocked && std::time::Instant::now() >= b.next_try)
                || b.card != (info.session.clone(), info.join_spec())
        })
    }

    /// 登记即将尝试的占用卡。同一张卡保留失败次数，但用户手动重试会解除拒绝状态。
    fn note_join_attempt(&mut self, info: &session_lock::LockInfo, card_secret: bool) {
        let card = (info.session.clone(), info.join_spec());
        let failures = self
            .doc
            .collab
            .join_backoff
            .as_ref()
            .filter(|b| b.card == card)
            .map_or(0, |b| b.failures);
        self.doc.collab.join_backoff = Some(crate::doc_session::JoinBackoff {
            card,
            failures,
            next_try: std::time::Instant::now(),
            blocked: false,
            card_secret,
        });
    }

    /// 本次握手使用的是占用卡里的随机密钥，而非用户输入的口令或文件密码。
    fn uses_card_secret(&self, info: &session_lock::LockInfo) -> bool {
        !info.secret.trim().is_empty()
            && self.doc.collab.room_password.trim().is_empty()
            && self.workbook_open_password_secret().is_empty()
    }

    /// 自动加入被临时拒绝：推迟对同一张占用卡的下一次尝试。
    pub(crate) fn defer_auto_join_after_denial(&mut self) {
        if let Some(b) = self.doc.collab.join_backoff.as_mut() {
            b.failures = (b.failures + 1).min(5);
            b.next_try =
                std::time::Instant::now() + Duration::from_secs((1u64 << b.failures).min(30));
        }
    }

    /// 换了主持人立即重试；同一张卡刚失败过则退避，避免反复敲打错误的地址。
    fn guest_rejoin_due(&self, info: &session_lock::LockInfo) -> bool {
        self.doc.collab.guest_rejoin.as_ref().is_some_and(|r| {
            std::time::Instant::now() >= r.next_try || r.card != (info.session.clone(), info.join_spec())
        })
    }

    /// 换连接时把核对基线交给新连接，并记下离开原房间时的内容，以便连接失败后重试。
    fn carry_guest_takeover(&mut self, info: &session_lock::LockInfo) -> net::GuestTakeover {
        let card = (info.session.clone(), info.join_spec());
        if let Some(prior) = self.net.as_mut() {
            let takeover = prior.takeover.for_replacement();
            self.doc.collab.guest_rejoin = (self.wb.dirty && !prior.hosting).then(|| {
                Box::new(crate::doc_session::GuestRejoin {
                    room_id: self.doc.collab.shift_intro.room_id.clone(),
                    takeover: Default::default(),
                    confirmed: self.wb.sheets.clone(),
                    confirmed_settings: sheetcore::cell_shift_patch::TakeoverSettings::capture(&self.wb),
                    card,
                    failures: 0,
                    retrying: false,
                    next_try: std::time::Instant::now(),
                })
            });
            takeover
        } else if self.wb.dirty && let Some(r) = self.doc.collab.guest_rejoin.as_mut() {
            if r.card != card {
                r.card = card;
                r.failures = 0;
            }
            r.takeover.for_replacement()
        } else {
            self.doc.collab.guest_rejoin = None;
            Default::default()
        }
    }

    /// 当前访客连接失效后，未保存的内容是否还能凭基线与接任者核对。
    pub(crate) fn can_keep_guest_rejoin(&self) -> bool {
        let room = &self.doc.collab.shift_intro.room_id;
        self.wb.dirty
            && self.is_shared_client_source()
            && !self.doc.collab.in_snapshot
            && !room.is_empty()
            && self.net.as_ref().is_some_and(|n| {
                !n.hosting
                    && if n.takeover.replacing_connection {
                        self.doc.collab.guest_rejoin.as_ref().is_some_and(|r| r.room_id == *room)
                    } else {
                        !self.has_unsent_or_unconfirmed_guest_edits()
                    }
            })
    }

    /// 丢弃失效的访客连接前收回核对基线。返回后台是否会继续寻找接任的主持人。
    pub(crate) fn keep_guest_rejoin(&mut self) -> bool {
        if !self.can_keep_guest_rejoin() {
            self.doc.collab.guest_rejoin = None;
            return false;
        }
        let Some(n) = self.net.as_mut() else { return false };
        if !n.takeover.replacing_connection {
            self.doc.collab.guest_rejoin = Some(Box::new(crate::doc_session::GuestRejoin {
                room_id: self.doc.collab.shift_intro.room_id.clone(),
                takeover: Default::default(),
                confirmed: self.wb.sheets.clone(),
                confirmed_settings: sheetcore::cell_shift_patch::TakeoverSettings::capture(&self.wb),
                card: Default::default(),
                failures: 0,
                retrying: false,
                next_try: std::time::Instant::now(),
            }));
        }
        let Some(r) = self.doc.collab.guest_rejoin.as_mut() else { return false };
        r.takeover = n.takeover.for_replacement();
        r.retrying = true;
        r.failures = (r.failures + 1).min(5);
        r.next_try = std::time::Instant::now() + Duration::from_secs((1 << r.failures).min(30));
        self.doc.collab.auto_share
    }

    fn cannot_verify_guest_replacement(&self, successor: &str) -> bool {
        let Some(n) = self.net.as_ref().filter(|n| !n.hosting) else { return false };
        // Only a known shared file and room can be checked against the
        // successor's full snapshot before replacing unsaved contents.
        self.wb.dirty && (!self.is_shared_client_source() || self.doc.collab.in_snapshot
            || successor.is_empty() || self.doc.collab.shift_intro.room_id.is_empty()
            || n.connected_room_id() != self.doc.collab.shift_intro.room_id)
    }

    /// 打开文件后自动发现同编人：读文件旁边的占用卡，新鲜就在后台异步连入（0ms 阻塞）
    pub(crate) fn join_lock(&mut self, info: &session_lock::LockInfo) {
        self.doc.collab.awaiting_initial_discovery = false;
        if self.tasks.member_join.is_some() {
            return;
        }
        // 自动发现不能用远端快照替换独立编辑或尚未提交的输入。断线访客的操作由重连队列保留。
        // 上次接管失败的访客留有核对基线，退避窗口内静默等待到期重试（不误弹脏文档拒入告警），
        // 到期后再逐项核对接任者的完整快照。
        if self.net.is_none() && self.wb.dirty {
            if self.can_retry_guest_rejoin(info) {
                if !self.guest_rejoin_due(info) {
                    return;
                }
            } else {
                self.set_collab_join_blocked_dirty_notice(info);
                return;
            }
        }
        if self.editing.is_some()
            || self.doc.collab.pending_edit.is_some()
            || self.editor.dv_alert.is_some()
        {
            return;
        }
        // A running save cleared the unsaved mark already. Should it fail, the host's copy would
        // have replaced the only one with these edits.
        if self.net.is_none() && self.tasks.saving.is_some() {
            return;
        }
        // 接任者可能使用另一地址。更换整个网络连接前同样要检查旧连接的未确认修改。
        if self.has_unsent_or_unconfirmed_guest_edits() {
            self.set_status_warn(net::UNCONFIRMED_TAKEOVER);
            return;
        }
        if let Some(reason) = info
            .negotiate_protocol()
            .and_then(|neg| neg.denial_message(sheetcore::sync::ProtocolRole::Guest))
        {
            self.dialogs.collab_chart_app.join_addr = info.host.clone();
            self.handle_protocol_mismatch_rejection(reason);
            return;
        }
        if self.cannot_verify_guest_replacement(&info.session) {
            self.set_status_warn(net::UNCONFIRMED_TAKEOVER);
            return;
        }
        let who = if info.user.is_empty() { info.machine.clone() } else { info.user.clone() };
        self.status = format!("发现 {} 正在查看/编辑此文件，正在自动同步…", who);
        eprintln!("[net] 发现占用卡：{} @ {}", who, info.host);
        let site = rand_site();
        let spec = info.join_spec();
        let (secret, forwardable) = self.join_secret_for(info);
        let base_hash = if !self.wb.dirty {
            self.doc.collab.wb_base_hash.clone()
        } else {
            String::new()
        };
        let expected_session = (!info.session.is_empty()).then(|| info.session.clone());
        self.note_join_attempt(info, self.uses_card_secret(info));
        match net::join_discovered_with_session_and_handoff(
            site,
            self.app.my_name.clone(),
            self.wb.title(),
            &spec,
            secret,
            base_hash,
            expected_session,
            self.wb.path.clone(),
            net::SnapshotHandoff::Prepared(Some(self.wb.styles.clone())),
        ) {
            Ok(mut n) => {
                self.cancel_pending_host_start();
                if !forwardable {
                    n.share_secret.clear();
                }
                self.doc.collab.shared_client_source = self.wb.path.clone().map(|path| (self.doc_uid, path));
                self.doc.collab.delegated_save_pending = None;
                self.doc.collab.joined_doc = false;
                self.doc.collab.in_snapshot = false;
                self.doc.collab.snapshot_is_delta = false;
                self.doc.collab.room_lost = false;
                self.doc.collab.host_closed_gracefully = false;
                self.doc.collab.closed_host_session = None;
                self.doc.collab.urgent_failover = false;
                self.doc.collab.failover_retry_at = None;
                self.doc.collab.collab_ui_cache = None;
                if let Some(p) = self.wb.path.as_deref() {
                    session_lock::invalidate_read_cache(p);
                }
                // 从断线的旧会话换到新会话：旧副本里自己的编辑先暂存，快照后补发
                self.stash_own_ops_for_rejoin();
                self.doc.collab.shift_intro.clear_peer_shift_tracking();
                self.doc.collab.peer = Some(Peer::new(site));
                self.doc.collab.peers_list = vec![(site, self.app.my_name.clone(), (site % 7) as u8)];
                n.takeover = self.carry_guest_takeover(info);
                self.doc.collab.outbox.clear();
                if let Some(ctx) = self.async_host_start_wake_ctx() {
                    n.set_wake_ctx(&ctx);
                }
                self.net = Some(n);
                self.doc.collab.clear_foreign_host_block();
                self.doc.collab.last_host_saved_hhmm = None;
                self.tasks.clear_foreign_host_autosave_pause();
                self.clear_notice_tag("collab_fw_blocked");
                self.clear_notice_tag("collab_join_blocked_dirty");
                self.clear_notice_tag("collab_join_denied");
                self.clear_notice_tag("collab_lease_lost");
                self.clear_notice_tag("collab_conflict");
                self.dialogs.collab_chart_app.join_addr = info.host.clone();
                self.status = format!("正在与 {} 实时协作…", who);
                eprintln!("[net] {}", self.status);
                self.on_collab_session_boundary_changed("正在加入局域网协作会话，当前 AI 会话已重置。");
            }
            Err(e) => {
                let msg = format!("{} 正在编辑，但连不上 {}（{}）", who, info.host, e);
                self.defer_auto_join_after_denial();
                if let Some(path) = self.wb.path.clone() {
                    self.doc.collab.remote_editor = Some(who.clone());
                    self.doc.collab.set_foreign_host_block(
                        path,
                        info.host.clone(),
                        who.clone(),
                        info.session.clone(),
                        ForeignHostBlockReason::JoinDenied,
                    );
                }
                if self.dialogs.collab_chart_app.join_addr.trim().is_empty() {
                    self.dialogs.collab_chart_app.join_addr = info.host.clone();
                }
                // 后台仍会退避重试。同一原因只提示一次，用户关掉后不再弹出。
                if self.wb.path.is_some()
                    && self.doc.load.announce_once("collab_join_denied", msg.clone())
                {
                    self.set_collab_join_denied_notice(&msg);
                }
                self.status = msg;
            }
        }
    }

    /// 自动当选宿主：先抢选主文件，避免两人同时打开时开出两个房间
    pub(crate) fn start_host_auto(&mut self, _path: &std::path::Path) {
        // 绝不按本地墙钟 `!is_fresh` 透传 `takeover_from` 绕过 `UnreachableButFresh` 保护；
        // 真正 Dead 的旧宿主会在 `claim_election_takeover(..., None)` 内按 `liveness == Dead` 原子回收。
        self.start_host_with_options(None, true);
    }

    pub(crate) fn try_auto_join(&mut self) {
        if self.tasks.member_join.is_some() {
            return;
        }
        let Some(path) = self.wb.path.clone() else {
            self.doc.collab.awaiting_initial_discovery = false;
            return;
        };
        if self.net.is_some()
            || !self.doc.collab.auto_share
            || self.wb.dirty
            || self.doc.collab.auto_join_tried.as_ref() == Some(&path)
        {
            self.doc.collab.awaiting_initial_discovery = false;
            return;
        }
        self.launch_or_run_host_start(HostStartKind::AutoJoin, None, true, None);
    }

    /// 宿主同步心跳（供单测与同步路径调用）：每 5 秒刷新占用卡与选主文件，
    /// 并基于 TCP 探活 + 房间人数优先 + 确定性时间/会话号执行双宿主脑裂裁决。
    pub(crate) fn beat_lock(&mut self) {
        let Some((my_session, my_started_ms, port, lock_secret, my_peers)) = self
            .net
            .as_ref()
            .filter(|n| n.hosting)
            .map(|n| {
                let peers = n
                    .host_peer_count()
                    .unwrap_or_else(|| self.doc.collab.peers_list.len().max(1) as u32);
                (
                    n.session_id.clone(),
                    n.started_ms,
                    n.port,
                    n.lock_secret.clone(),
                    peers,
                )
            })
        else {
            return;
        };
        let Some(path) = self.wb.path.clone() else { return };
        let due = self.doc.collab.lock_beat.map(|t| t.elapsed().as_secs() >= 5).unwrap_or(true);
        if !due {
            return;
        }
        let mut probe_cache = session_lock::ProbeCache::new();
        let observed = session_lock::read_for_coordination(&path, &mut probe_cache);
        let mut won_tiebreak = false;
        if let Some(existing) = observed.as_ref() {
            if !session_lock::is_owned_by_session(existing, Some(&my_session)) {
                match probe_cache.probe_host_for_file(&path, existing) {
                    session_lock::HostLiveness::Reachable => {
                        if !session_lock::wins_tiebreak_with_peers(
                            my_started_ms,
                            &my_session,
                            Some(my_peers),
                            existing,
                        ) {
                            self.demote_conflicting_host(HostDemotion::Conflict(existing));
                            return;
                        }
                        won_tiebreak = true;
                    }
                    session_lock::HostLiveness::UnreachableButFresh => {
                        let foreign_owns_elect =
                            session_lock::election_owned_by_card(&path, existing);
                        let loses_tiebreak = !session_lock::wins_tiebreak_with_peers(
                            my_started_ms,
                            &my_session,
                            Some(my_peers),
                            existing,
                        );
                        if foreign_owns_elect || loses_tiebreak {
                            let who = if existing.user.is_empty() {
                                existing.machine.as_str()
                            } else {
                                existing.user.as_str()
                            };
                            let reason = format!(
                                "检测到不可直连但仍活跃的主持人 {who}（{}），为防止双主持人脑裂已停止共享",
                                existing.host
                            );
                            self.demote_lost_lease_host(&reason);
                        }
                        return;
                    }
                    session_lock::HostLiveness::Dead => {}
                }
            }
        }
        let ips = session_lock::local_lan_ips();
        let addr = format!("{}:{port}", ips[0]);
        let hosts: Vec<String> = ips.iter().map(|ip| format!("{ip}:{port}")).collect();
        let _ = session_lock::publish_session_card(
            &path,
            &addr,
            &hosts,
            &self.app.my_name,
            &my_session,
            my_started_ms,
            &lock_secret,
            Some(my_peers),
            session_lock::DiscoveryWrite::Heartbeat { observed: observed.as_ref(), won_tiebreak },
            &mut probe_cache,
        );
        session_lock::refresh_election(&path, &my_session);
        self.doc.collab.lock_beat = Some(std::time::Instant::now());
    }

    /// 轮询当前活动标签页及所有后台挂起标签页的独立宿主心跳线程状态：
    /// 及时更新防火墙受阻提示，并在脑裂裁决落败时立即安全降级（不丢失未保存改动）。
    pub(crate) fn poll_host_heartbeats(&mut self, ctx: &egui::Context) {
        // 续期卡在网络调用里时心跳线程无法报告，空闲窗口也不会刷新，须定时回来检查。
        let next_check = self
            .doc
            .collab
            .host_heartbeat
            .iter()
            .chain(self.workspace.tabs.iter().filter_map(|t| match t {
                TabSlot::Parked(doc) => doc.state.collab.host_heartbeat.as_ref(),
                TabSlot::Active => None,
            }))
            .map(HostHeartbeat::next_lease_check)
            .min();
        if let Some(delay) = next_check {
            ctx.request_repaint_after(delay);
        }
        // 1) 活动标签页宿主心跳
        let active_host_info = self
            .net
            .as_ref()
            .filter(|n| n.hosting)
            .and_then(|n| {
                self.wb.path.clone().map(|path| {
                    (
                        path,
                        n.port,
                        n.session_id.clone(),
                        n.started_ms,
                        n.lock_secret.clone(),
                        n.host_peer_counter(),
                        Some(n.alive_flag()),
                    )
                })
            });
        if let Some((path, port, session_id, started_ms, lock_secret, peer_counter, net_alive)) =
            active_host_info
        {
            let matches_existing = self
                .doc.collab.host_heartbeat
                .as_ref()
                .is_some_and(|hb| hb.path == path && hb.session_id == session_id);
            if !matches_existing {
                self.stop_host_heartbeat();
                self.doc.collab.host_heartbeat = Some(HostHeartbeat::start(
                    path,
                    port,
                    self.app.my_name.clone(),
                    session_id,
                    started_ms,
                    lock_secret,
                    peer_counter,
                    net_alive,
                    Some(ctx.clone()),
                    false,
                ));
            }
            if let Some(hb) = self.doc.collab.host_heartbeat.as_ref() {
                hb.set_wake_ctx(ctx);
                let status = hb.take_status();
                if let Some(fw) = status.fw_blocked_update {
                    self.doc.collab.apply_fw_blocked_update(fw);
                }
                if let Some(editor) = status.office_editor_update {
                    self.doc.collab.office_editor = editor;
                }
                if let Some(err_opt) = status.lock_publish_error_update {
                    match err_opt {
                        Some(err) => {
                            self.set_notice(NoticeBanner {
                                level: NoticeLevel::Warn,
                                title: "共享盘协作状态卡更新失败".into(),
                                detail: format!(
                                    "无法更新共享目录中的协作会话卡（{err}），其他同事打开此文件时可能无法发现当前主持会话；请检查共享盘连接与目录写入权限。"
                                ),
                                actions: Vec::new(),
                                tag: Some("collab_lock_publish_err"),
                                target_doc_uid: Some(self.doc_uid),
                            });
                        }
                        None => self.clear_notice_tag("collab_lock_publish_err"),
                    }
                }
                if let Some(winner) = status.conflict_winner {
                    self.demote_conflicting_host(HostDemotion::Conflict(&winner));
                } else if let Some(reason) = status.lease_lost {
                    self.demote_lost_lease_host(&reason);
                }
            }
        } else if self.doc.collab.host_heartbeat.is_some() {
            self.stop_host_heartbeat();
        }

        // 2) 后台挂起标签页（TabSlot::Parked）宿主心跳：确保切标签后仍能及时响应脑裂降级
        for tab in &mut self.workspace.tabs {
            let TabSlot::Parked(doc) = tab else { continue };
            let parked_host_info = doc
                .core.net
                .as_ref()
                .filter(|n| n.hosting)
                .and_then(|n| {
                    doc.core.wb.path.clone().map(|path| {
                        (
                            path,
                            n.port,
                            n.session_id.clone(),
                            n.started_ms,
                            n.lock_secret.clone(),
                            n.host_peer_counter(),
                            Some(n.alive_flag()),
                        )
                    })
                });
            if let Some((path, port, session_id, started_ms, lock_secret, peer_counter, net_alive)) =
                parked_host_info
            {
                let matches_existing = doc
                    .state.collab.host_heartbeat
                    .as_ref()
                    .is_some_and(|hb| hb.path == path && hb.session_id == session_id);
                if !matches_existing {
                    if let Some(mut old) = doc.state.collab.host_heartbeat.take() {
                        old.stop();
                    }
                    doc.state.collab.clear_fw_blocked_state();
                    doc.state.collab.office_editor = None;
                    doc.state.collab.host_heartbeat = Some(HostHeartbeat::start(
                        path,
                        port,
                        self.app.my_name.clone(),
                        session_id,
                        started_ms,
                        lock_secret,
                        peer_counter,
                        net_alive,
                        Some(ctx.clone()),
                        false,
                    ));
                }
                let (winner, lease_lost) = if let Some(hb) = doc.state.collab.host_heartbeat.as_ref() {
                    hb.set_wake_ctx(ctx);
                    let status = hb.take_status();
                    if let Some(fw) = status.fw_blocked_update {
                        doc.state.collab.apply_fw_blocked_update(fw);
                    }
                    if let Some(editor) = status.office_editor_update {
                        doc.state.collab.office_editor = editor;
                    }
                    if let Some(err_opt) = status.lock_publish_error_update {
                        match err_opt {
                            Some(err) => {
                                doc.state.load.push_notice(NoticeBanner {
                                    level: NoticeLevel::Warn,
                                    title: "共享盘协作状态卡更新失败".into(),
                                    detail: format!(
                                        "无法更新共享目录中的协作会话卡（{err}），其他同事打开此文件时可能无法发现当前主持会话；请检查共享盘连接与目录写入权限。"
                                    ),
                                    actions: Vec::new(),
                                    tag: Some("collab_lock_publish_err"),
                                    target_doc_uid: Some(doc.core.doc_uid),
                                });
                            }
                            None => {
                                doc.state.load.clear_notice_tag("collab_lock_publish_err");
                            }
                        }
                    }
                    (status.conflict_winner, status.lease_lost)
                } else {
                    (None, None)
                };
                if let Some(winner) = winner {
                    Self::demote_parked_conflicting_host(doc, HostDemotion::Conflict(&winner));
                } else if let Some(reason) = lease_lost {
                    Self::demote_parked_lost_lease_host(doc, &reason);
                }
            } else if let Some(mut old) = doc.state.collab.host_heartbeat.take() {
                old.stop();
                doc.state.collab.clear_fw_blocked_state();
                doc.state.collab.office_editor = None;
            }
        }
    }

    /// 每 2 秒做的事：宿主由独立后台心跳线程保活；未连网实例在后台线程低频检查"谁在编辑"（UI 线程零网盘 I/O）
    #[allow(dead_code)]
    pub(crate) fn tick_session(&mut self, ctx: &egui::Context) {
        self.poll_host_heartbeats(ctx);
        let hosting = self.net.as_ref().map(|n| n.hosting).unwrap_or(false);
        if hosting {
            self.doc.collab.remote_editor = None;
            return;
        }
        if self.net.is_some() {
            self.doc.collab.remote_editor = None;
            return;
        }
        if let Some(rx) = &self.doc.collab.bg_editor_rx {
            match rx.try_recv() {
                Ok(ed) => {
                    self.doc.collab.remote_editor = ed;
                    self.doc.collab.bg_editor_rx = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => return,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.doc.collab.bg_editor_rx = None;
                }
            }
        }
        let due = self
            .doc.collab.lock_beat
            .map(|t| t.elapsed().as_secs() >= 2)
            .unwrap_or(true);
        if !due {
            return;
        }
        self.doc.collab.lock_beat = Some(std::time::Instant::now());
        let Some(path) = self.wb.path.clone() else {
            self.doc.collab.remote_editor = None;
            return;
        };
        let my_sess = self.my_host_session().map(|s| s.to_string());
        let (tx, rx) = std::sync::mpsc::channel();
        self.doc.collab.bg_editor_rx = Some(rx);
        std::thread::spawn(move || {
            let _heap_guard = crate::recalc_sched::CollectThreadHeapGuard;
            let ed = session_lock::read(&path).and_then(|info| {
                if session_lock::is_owned_by_session(&info, my_sess.as_deref()) {
                    return None;
                }
                let live = session_lock::probe_host_for_file(&path, &info)
                    != session_lock::HostLiveness::Dead;
                if !live {
                    None
                } else if info.user.is_empty() {
                    Some(info.machine)
                } else {
                    Some(info.user)
                }
            });
            let _ = tx.send(ed);
        });
    }

    /// 常驻后台会话监控：轮询活动与后台挂起宿主的独立心跳结果，并将发现/故障转移（含后台标签）收拢为单个轻量后台线程。
    pub(crate) fn tick_session_monitor(&mut self, ctx: &egui::Context) {
        self.doc.collab.host_start_wake_ctx = Some(ctx.clone());
        let now = std::time::Instant::now();
        if let Some(retry_at) = self.doc.collab.failover_retry_at {
            if now >= retry_at {
                self.doc.collab.failover_retry_at = None;
                self.doc.collab.urgent_failover = true;
            } else {
                ctx.request_repaint_after(retry_at.saturating_duration_since(now));
            }
        }
        if self.doc.collab.urgent_failover {
            self.doc.collab.failover_nonce = self.doc.collab.failover_nonce.wrapping_add(1);
            self.doc.collab.urgent_failover = false;
        }
        for tab in &mut self.workspace.tabs {
            if let TabSlot::Parked(doc) = tab {
                if doc.core.net.is_some()
                    || doc.state.collab.room_lost
                    || doc.state.collab.pending_host_start.is_some()
                    || doc.state.collab.host_resume.is_some()
                {
                    doc.state.collab.host_start_wake_ctx = Some(ctx.clone());
                }
                if let Some(retry_at) = doc.state.collab.failover_retry_at {
                    if now >= retry_at {
                        doc.state.collab.failover_retry_at = None;
                        doc.state.collab.urgent_failover = true;
                    } else {
                        ctx.request_repaint_after(retry_at.saturating_duration_since(now));
                    }
                }
                if doc.state.collab.urgent_failover {
                    doc.state.collab.failover_nonce =
                        doc.state.collab.failover_nonce.wrapping_add(1);
                    doc.state.collab.urgent_failover = false;
                }
            }
        }
        // 自动协作关闭或已有连接后，不会再有发现结果来清除等待标记，而它会拦住保存和重命名。
        let settle = |collab: &mut crate::doc_session::DocCollabState, connected: bool| {
            if connected || !collab.auto_share {
                collab.awaiting_initial_discovery = false;
            }
        };
        settle(&mut self.doc.collab, self.net.is_some());
        for tab in &mut self.workspace.tabs {
            if let TabSlot::Parked(doc) = tab {
                settle(&mut doc.state.collab, doc.core.net.is_some());
            }
        }
        self.poll_host_heartbeats(ctx);
        self.poll_pending_host_start(Some(ctx));
        self.poll_pending_dir_share_results();
        let hosting = self.net.as_ref().map(|n| n.hosting).unwrap_or(false);
        let connected = self.net.is_some();
        if hosting || connected || self.wb.path.is_none() {
            self.doc.collab.remote_editor = None;
        }
        if connected {
            self.doc.collab.clear_foreign_host_block();
            self.tasks.clear_foreign_host_autosave_pause();
        }
        if hosting {
            self.doc.collab.last_host_saved_hhmm = None;
        }

        let forced = debug_flags::auto_share_forced();
        let my_session = self
            .net
            .as_ref()
            .filter(|n| n.hosting)
            .map(|n| n.session_id.as_str());
        let cur_addr = self.net.as_ref().map(|n| n.addr.as_str()).unwrap_or("");
        let cur_room_id = self
            .net
            .as_ref()
            .map(|n| n.connected_room_id())
            .unwrap_or_default();
        let active_needs_monitor = self.wb.path.is_some() && (!connected || self.doc.collab.room_lost);
        let parked_cfgs: Vec<SessionMonitorConfig> = self
            .workspace
            .tabs
            .iter()
            .filter_map(|tab| {
                let TabSlot::Parked(doc) = tab else {
                    return None;
                };
                if !crate::collab_session::parked_tab_needs_failover_monitor(doc) {
                    return None;
                }
                let p_net = doc.core.net.as_ref();
                // 等待重试的后台标签按“已断线的访客”监控，原房间号用于识别旧主持人的占用卡。
                let awaits_rejoin = crate::collab_session::parked_tab_awaits_rejoin(doc);
                Some(SessionMonitorConfig {
                    doc_uid: doc.core.doc_uid,
                    editor: crate::collab_session::EditorSnapshot::capture(
                        &doc.state.collab, &doc.core.tasks,
                    ),
                    path: doc.core.wb.path.clone(),
                    auto_share: doc.state.collab.auto_share,
                    auto_share_forced: forced,
                    connected: p_net.is_some() || awaits_rejoin,
                    hosting: p_net.is_some_and(|n| n.hosting),
                    room_lost: doc.state.collab.room_lost || awaits_rejoin,
                    my_session: p_net
                        .filter(|n| n.hosting)
                        .map(|n| n.session_id.clone()),
                    cur_addr: p_net.map(|n| n.addr.clone()).unwrap_or_default(),
                    cur_room_id: p_net.map(|n| n.connected_room_id()).unwrap_or_else(|| {
                        if awaits_rejoin { doc.state.collab.shift_intro.room_id.clone() } else { String::new() }
                    }),
                    my_name: self.app.my_name.clone(),
                    failover_nonce: doc.state.collab.failover_nonce,
                    host_closed_gracefully: doc.state.collab.host_closed_gracefully,
                    prev_host_session: doc.state.collab.closed_host_session.clone(),
                })
            })
            .collect();
        let needs_monitor = active_needs_monitor || !parked_cfgs.is_empty();

        if self.app.session_monitor.is_none() {
            if !needs_monitor {
                return;
            }
            let cfg = SessionMonitorConfig {
                doc_uid: self.doc_uid,
                editor: crate::collab_session::EditorSnapshot::capture(&self.doc.collab, &self.tasks),
                path: self.wb.path.clone(),
                auto_share: self.doc.collab.auto_share,
                auto_share_forced: forced,
                connected,
                hosting,
                room_lost: self.doc.collab.room_lost,
                my_session: my_session.map(|s| s.to_string()),
                cur_addr: cur_addr.to_string(),
                cur_room_id,
                my_name: self.app.my_name.clone(),
                failover_nonce: self.doc.collab.failover_nonce,
                host_closed_gracefully: self.doc.collab.host_closed_gracefully,
                prev_host_session: self.doc.collab.closed_host_session.clone(),
            };
            self.app.session_monitor = Some(SessionMonitor::start(cfg, parked_cfgs, ctx.clone()));
            return;
        }

        let mut active_events = Vec::new();
        let mut parked_events = Vec::new();
        if let Some(mon) = self.app.session_monitor.as_mut() {
            let same_active = mon.last_cfg.doc_uid == self.doc_uid
                && mon.last_cfg.editor.matches(&self.doc.collab, &self.tasks)
                && mon.last_cfg.path.as_deref() == self.wb.path.as_deref()
                && mon.last_cfg.auto_share == self.doc.collab.auto_share
                && mon.last_cfg.auto_share_forced == forced
                && mon.last_cfg.connected == connected
                && mon.last_cfg.hosting == hosting
                && mon.last_cfg.room_lost == self.doc.collab.room_lost
                && mon.last_cfg.my_session.as_deref() == my_session
                && mon.last_cfg.cur_addr.as_str() == cur_addr
                && mon.last_cfg.cur_room_id.as_str() == cur_room_id.as_str()
                && mon.last_cfg.my_name.as_str() == self.app.my_name.as_str()
                && mon.last_cfg.failover_nonce == self.doc.collab.failover_nonce
                && mon.last_cfg.host_closed_gracefully == self.doc.collab.host_closed_gracefully
                && mon.last_cfg.prev_host_session == self.doc.collab.closed_host_session;
            let same_parked = mon.last_parked == parked_cfgs;
            if !same_active || !same_parked {
                let cfg = SessionMonitorConfig {
                    doc_uid: self.doc_uid,
                    editor: crate::collab_session::EditorSnapshot::capture(&self.doc.collab, &self.tasks),
                    path: self.wb.path.clone(),
                    auto_share: self.doc.collab.auto_share,
                    auto_share_forced: forced,
                    connected,
                    hosting,
                    room_lost: self.doc.collab.room_lost,
                    my_session: my_session.map(|s| s.to_string()),
                    cur_addr: cur_addr.to_string(),
                    cur_room_id: cur_room_id.clone(),
                    my_name: self.app.my_name.clone(),
                    failover_nonce: self.doc.collab.failover_nonce,
                    host_closed_gracefully: self.doc.collab.host_closed_gracefully,
                    prev_host_session: self.doc.collab.closed_host_session.clone(),
                };
                let _ = mon
                    .cmd_tx
                    .send(SessionMonitorCmd::Update(cfg.clone(), parked_cfgs.clone()));
                mon.last_cfg = cfg;
                mon.last_parked = parked_cfgs;
            }
            while let Ok((source, ev)) = mon.evt_rx.try_recv() {
                if source.matches_session_context(&mon.last_cfg) {
                    active_events.push((source.editor, ev));
                } else if mon
                    .last_parked
                    .iter()
                    .any(|p| source.matches_session_context(p))
                {
                    parked_events.push((source.doc_uid, source.editor, ev));
                }
            }
        }
        for (editor, ev) in active_events {
            self.apply_session_monitor_event(&editor, ev, ctx, false);
        }
        for (target_uid, editor, ev) in parked_events {
            let Some(idx) = self.find_tab_by_uid(target_uid) else {
                continue;
            };
            if idx == self.workspace.active_tab {
                continue;
            }
            let _ = self.with_parked_doc_shielded(idx, |app| {
                app.apply_session_monitor_event(&editor, ev, ctx, true);
            });
        }
        // 若本轮事件刚刚通过 AutoHost / FailoverPromote 新建了 HostHeartbeat，立即绑定 wake_ctx 以便空闲窗口被及时唤醒
        if let Some(hb) = self.doc.collab.host_heartbeat.as_ref() {
            hb.set_wake_ctx(ctx);
        }
        for tab in &self.workspace.tabs {
            if let TabSlot::Parked(doc) = tab {
                if let Some(hb) = doc.state.collab.host_heartbeat.as_ref() {
                    hb.set_wake_ctx(ctx);
                }
            }
        }
    }

    // Refusal to overwrite persists across a change of owner. A message
    // asking someone to fix their firewall only describes that particular room.
    fn reconcile_host_notices(
        &mut self,
        ed: &crate::collab_session::ObservedEditor,
        reachable: bool,
    ) -> Option<ForeignHostBlockReason> {
        let block = self.doc.collab.foreign_host_for_path(self.wb.path.as_ref())?;
        if block.host != ed.host || block.session != ed.session || block.user != ed.user {
            self.clear_notice_tag("collab_join_blocked_dirty");
            self.clear_notice_tag("collab_join_denied");
        } else if !reachable || block.reason != ForeignHostBlockReason::Firewalled {
            return Some(block.reason);
        }
        self.clear_notice_tag("collab_fw_blocked");
        None
    }

    fn apply_session_monitor_event(
        &mut self,
        editor: &crate::collab_session::EditorSnapshot,
        event: SessionMonitorEvent,
        ctx: &egui::Context,
        parked: bool,
    ) {
        // A failover belongs to the connected room. Discovery on an unconnected
        // document also depends on its editor and save state at delivery time.
        match event {
            SessionMonitorEvent::FailoverPromote { expected_dead } => {
                if self.doc.collab.room_lost && self.net.is_some() && self.doc.collab.auto_share {
                    self.promote_to_host_with_takeover(
                        expected_dead,
                        self.doc.collab.host_closed_gracefully,
                        Some(ctx.clone()),
                    );
                }
            }
            SessionMonitorEvent::FailoverJoin(info) => {
                if parked && self.net.is_none() && self.doc.collab.guest_rejoin.is_some()
                    && self.doc.collab.auto_share
                {
                    self.join_lock(&info);
                } else if let Some(net) = self.net.as_ref()
                    && self.doc.collab.room_lost && self.doc.collab.auto_share
                    && ((!info.session.is_empty() && info.session != net.connected_room_id())
                        || info.addr_changed_from(&net.addr))
                {
                    self.join_lock(&info);
                }
            }
            // Recheck inside the parked swap and between events in the same
            // frame. An obsolete result cannot even complete initial discovery.
            _ if self.net.is_some() || !editor.matches(&self.doc.collab, &self.tasks) => {}
            SessionMonitorEvent::RemoteEditor(ed) => {
                if parked {
                    return;
                }
                let Some(ed) = ed else {
                    self.clear_foreign_host_gone_state();
                    return;
                };
                self.doc.collab.remote_editor = Some(ed.user.clone());
                if let Some(path) = self.wb.path.clone()
                    && crate::collab_session::doc_foreign_host_blocks_direct_save(
                        Some(&path), self.net.as_ref(), &self.tasks, &self.doc.collab,
                    )
                {
                    // A different owner can take over while auto-share is off.
                    // Keep the refusal and the original failed-save receipt.
                    let reason = self.reconcile_host_notices(&ed, false)
                        .unwrap_or(ForeignHostBlockReason::SaveIntercepted);
                    self.doc.collab.set_foreign_host_block(
                        path, ed.host, ed.user, ed.session, reason,
                    );
                }
            }
            SessionMonitorEvent::JoinDiscovered(info) => {
                self.doc.collab.awaiting_initial_discovery = false;
                if self.doc.collab.auto_share && self.auto_join_due(&info) {
                    self.join_lock(&info);
                }
                if self.net.is_none() && let Some(path) = self.wb.path.clone() {
                    let ed = crate::collab_session::ObservedEditor::from(&info);
                    self.doc.collab.remote_editor = Some(ed.user.clone());
                    let reason = self.reconcile_host_notices(&ed, true)
                        .unwrap_or_else(|| {
                            if self.wb.dirty && !self.can_retry_guest_rejoin(&info) {
                                ForeignHostBlockReason::DirtyAutoJoinBlocked
                            } else {
                                ForeignHostBlockReason::SaveIntercepted
                            }
                        });
                    self.doc.collab.set_foreign_host_block(
                        path, ed.host, ed.user, ed.session, reason,
                    );
                }
            }
            SessionMonitorEvent::ProbeFailed(ed) => {
                self.doc.collab.awaiting_initial_discovery = false;
                let _ = self.reconcile_host_notices(&ed, false);
                let disp = ed.host;
                self.doc.collab.remote_editor = Some(ed.user.clone());
                if let Some(path) = self.wb.path.clone() {
                    self.doc.collab.set_foreign_host_block(
                        path, disp.clone(), ed.user.clone(), ed.session.clone(),
                        ForeignHostBlockReason::Firewalled,
                    );
                }
                if !parked && self.dialogs.collab_chart_app.join_addr.trim().is_empty() {
                    self.dialogs.collab_chart_app.join_addr = disp.clone();
                }
                if self.announce_firewalled_host(&ed.user, &disp, &ed.session) && !parked {
                    self.status = format!(
                        "检测到其他用户正在打开此文件，但无法连接 {disp}（请提醒对方点击「放行防火墙」）"
                    );
                }
            }
            SessionMonitorEvent::AutoHost { prev_expired } => {
                self.doc.collab.awaiting_initial_discovery = false;
                self.clear_foreign_host_gone_state();
                if self.doc.collab.auto_share {
                    self.start_host_with_options_and_ctx(
                        prev_expired.as_deref(),
                        true,
                        HostStartKind::AutoHost,
                        Some(ctx.clone()),
                    );
                }
            }
            SessionMonitorEvent::InitialDiscoveryDone => {
                self.doc.collab.awaiting_initial_discovery = false;
                self.clear_foreign_host_gone_state();
            }
        }
    }

    pub(crate) fn revert_pending_home_join(&mut self, err_msg: Option<String>) {
        if self.workspace.polling_parked_collab {
            if self
                .workspace
                .pending_home_join_doc
                .is_some_and(|(uid, _, _)| uid == self.doc_uid)
            {
                self.workspace.pending_home_join_doc = None;
            }
            return;
        }
        if let Some(msg) = err_msg {
            self.dialogs.collab_chart_app.members_join_error = Some(msg);
        }
        if self
            .workspace
            .pending_home_join_doc
            .is_some_and(|(uid, _, _)| uid == self.doc_uid)
            && let Some((_, created_new_tab, prev_has_open_workbook)) =
                self.workspace.pending_home_join_doc.take()
        {
            if created_new_tab && self.workspace.tabs.len() > 1 {
                self.force_close_tab(self.workspace.active_tab);
            }
            // 恢复进入首页加入前的窗口状态；若仍有多个标签存在，绝不把窗口错标为“未打开工作簿”
            self.workspace.has_open_workbook =
                prev_has_open_workbook || self.workspace.tabs.len() > 1;
            self.workspace.show_start = true;
            self.dialogs.collab_chart_app.members_open = true;
        }
    }

    pub(crate) fn join_shared(&mut self) {
        self.join_shared_with_options(true, false);
    }

    pub(crate) fn join_shared_in_new_tab(&mut self) {
        self.join_shared_with_options(true, true);
    }

    pub(crate) fn join_shared_in_place(&mut self) {
        if let Some(join) = self.tasks.member_join.take_if(|j| j.step == JoinStep::Loaded) {
            self.start_member_join(join);
        } else {
            self.join_shared_with_options(false, false);
        }
    }

    pub(super) fn member_join_current(&self, join: &MemberJoin) -> bool {
        join.matches(self.doc_uid, self.doc_gen, &self.doc, &self.wb)
            && self.tasks.saving.is_none() && self.tasks.csv_export.is_none()
            && self.tasks.open_label.is_none() && !self.closing_document(self.doc_uid)
            && !crate::doc_io::open::join_draft_pending(self)
    }

    fn start_member_join(&mut self, mut join: Box<MemberJoin>) {
        if self.net.is_some() || !self.workspace.has_open_workbook || self.workspace.show_start
            || !self.member_join_current(&join)
        {
            self.set_status_warn("文档或编辑状态已变化，已保留本地内容。请确认后重新加入协作。");
            return;
        }
        join.step = JoinStep::Probing;
        self.join_shared_request(false, false, Some(join));
    }

    /// 检测到共享文件存在活跃主持人且本标签页无未保存修改时，立即就地加入协作。
    pub(crate) fn join_detected_host_clean(&mut self, addr: String) {
        let addr = addr.trim().to_string();
        if addr.is_empty() {
            return;
        }
        let Some(path) = self.wb.path.clone() else { return };
        let mut join = MemberJoin::new(
            self.doc_uid, self.doc_gen, &self.doc, path, None, addr, JoinStep::Loaded,
        );
        join.submitted_password = crate::doc_io::DocIoHost::take_member_password(self, &join.addr);
        self.start_member_join(join);
    }

    /// 用户二次确认放弃未保存本地改动并加入实时协作：
    /// 原地无提示重新加载原文件并在加载完成时自动就地加入目标主持人。
    pub(crate) fn discard_local_edits_and_join_host(&mut self, addr: String) {
        let addr = addr.trim().to_string();
        let Some(orig_path) = self.wb.path.clone() else {
            return;
        };
        if addr.is_empty() {
            return;
        }
        if self.tasks.saving.is_some() || self.tasks.csv_export.is_some() {
            self.status = "当前正在保存或导出，请完成后再重新加载并加入协作".into();
            return;
        }
        crate::doc_io::open::reload_path_and_join_host(self, orig_path, addr);
    }

    #[allow(dead_code)]
    pub(crate) fn join_shared_with_mode(&mut self, protect_unrelated_workbook: bool) {
        self.join_shared_with_options(protect_unrelated_workbook, false);
    }

    fn join_shared_with_options(
        &mut self,
        protect_unrelated_workbook: bool,
        force_new_tab: bool,
    ) {
        self.join_shared_request(protect_unrelated_workbook, force_new_tab, None);
    }

    fn join_shared_request(
        &mut self,
        protect_unrelated_workbook: bool,
        force_new_tab: bool,
        mut member: Option<Box<MemberJoin>>,
    ) {
        let raw_input = member.as_ref().map_or_else(
            || self.dialogs.collab_chart_app.join_addr.trim().to_string(),
            |join| join.addr.clone(),
        );
        let Some((addr, invite_secret)) = session_lock::parse_share_invite(&raw_input) else {
            let msg = "请粘贴其他用户发来的邀请消息或共享链接，或填写主持人地址（如 192.168.1.20:7878）".to_string();
            self.status = msg.clone();
            self.dialogs.collab_chart_app.members_join_error = Some(msg);
            return;
        };
        if member.is_none() && !self.finish_edit_for_sheet_command() {
            return;
        }
        discard_pending_join_probe(self.doc_uid);
        self.tasks.member_join.take_if(|j| matches!(j.step, JoinStep::Probing | JoinStep::AwaitingReload));
        // A probe or file reload can finish after another tab starts typing.
        // Consume only the form that initiated the request.
        let submitted_password = if let Some(join) = member.as_mut() {
            std::mem::take(&mut join.submitted_password)
        } else {
            self.dialogs.collab_chart_app.join_addr = addr.clone();
            std::mem::take(&mut self.dialogs.collab_chart_app.join_password)
        };
        let is_invite_link =
            invite_secret.is_some() || raw_input.to_ascii_lowercase().contains("cellan://");
        // Offload SMB lock file read + up to 1.2s TCP liveness probe off the UI thread whenever
        // a GUI context is bound so clicking Join on a file-backed workbook never stalls rendering.
        // Headless callers without a repaint context complete synchronously.
        if !force_new_tab
            && !is_invite_link
            && let Some(probe_path) = self.wb.path.clone()
        {
            if let Some(wake_ctx) = self.async_host_start_wake_ctx() {
                let doc_uid = self.doc_uid;
                let addr_bg = addr.clone();
                let (tx, rx) = std::sync::mpsc::channel();
                std::thread::Builder::new()
                    .name("cellan-join-probe".into())
                    .spawn(move || {
                        let matching_lock = session_lock::read(&probe_path).filter(|info| {
                            info.matches_addr(&addr_bg)
                                && session_lock::probe_host_for_file(&probe_path, info)
                                    != session_lock::HostLiveness::Dead
                        });
                        let _ = tx.send(matching_lock);
                        wake_ctx.request_repaint();
                    })
                    .ok();
                pending_join_probes()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(
                        doc_uid,
                        PendingJoinProbe {
                            addr: addr.clone(),
                            invite_secret,
                            is_invite_link,
                            protect_unrelated_workbook,
                            force_new_tab,
                            expected_path: self.wb.path.clone(),
                            member_id: member.as_ref().map(|join| join.id),
                            submitted_password,
                            rx,
                        },
                    );
                if member.is_some() {
                    self.tasks.member_join = member;
                }
                self.status = format!("正在检查共享状态并连接 {addr} …");
                return;
            }
            let matching_lock = session_lock::read(&probe_path).filter(|info| {
                info.matches_addr(&addr)
                    && session_lock::probe_host_for_file(&probe_path, info)
                        != session_lock::HostLiveness::Dead
            });
            self.finish_join_shared_with_lock(
                addr,
                invite_secret,
                is_invite_link,
                protect_unrelated_workbook,
                force_new_tab,
                matching_lock,
                submitted_password,
                member,
            );
            return;
        }
        self.finish_join_shared_with_lock(
            addr,
            invite_secret,
            is_invite_link,
            protect_unrelated_workbook,
            force_new_tab,
            None,
            submitted_password,
            member,
        );
    }

    pub(crate) fn poll_pending_join_probe(&mut self) {
        if self.tasks.joining_at(JoinStep::Probing)
            && crate::doc_io::open::member_join_waits_for_reference(self)
        {
            return;
        }
        let ready = {
            let mut map = pending_join_probes()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let Some(probe) = map.get(&self.doc_uid) else {
                return;
            };
            if probe.member_id.is_none()
                && (self.workspace.polling_parked_collab
                    || crate::doc_io::DocIoHost::foreground_action_pending(self)
                    || self.caches.ui_ctx.as_ref().is_some_and(Self::incoming_cell_text)
                    || crate::doc_io::open::member_join_waits_for_reference(self))
            {
                return;
            }
            match probe.rx.try_recv() {
                Ok(lock_opt) => map.remove(&self.doc_uid).map(|p| (p, Some(lock_opt))),
                Err(std::sync::mpsc::TryRecvError::Empty) => return,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    map.remove(&self.doc_uid).map(|p| (p, None))
                }
            }
        };
        let Some((probe, matching_lock)) = ready else {
            return;
        };
        let member = if let Some(id) = probe.member_id {
            let Some(join) = self.tasks.member_join.take_if(|j| j.id == id && j.step == JoinStep::Probing)
                else { return };
            if self.net.is_some() || !self.member_join_current(&join) {
                self.set_status_warn("检查共享状态期间文档已变化，已保留本地内容，未加入协作。");
                return;
            }
            Some(join)
        } else {
            None
        };
        let Some(matching_lock) = matching_lock else {
            self.set_status_warn("共享状态检查已中断，请重新加入协作。");
            return;
        };
        // A regular address may open a new tab or reuse a clean file. Recheck
        // before making that choice, even if validation has moved the draft
        // out of the inline editor. A member join has its own read-only gate.
        if member.is_none() && !self.finish_edit_for_sheet_command() {
            return;
        }
        let valid_lock = matching_lock.filter(|_| self.wb.path == probe.expected_path);
        self.finish_join_shared_with_lock(
            probe.addr,
            probe.invite_secret,
            probe.is_invite_link,
            probe.protect_unrelated_workbook,
            probe.force_new_tab,
            valid_lock,
            probe.submitted_password,
            member,
        );
    }

    fn finish_join_shared_with_lock(
        &mut self,
        addr: String,
        invite_secret: Option<String>,
        is_invite_link: bool,
        protect_unrelated_workbook: bool,
        force_new_tab: bool,
        matching_lock: Option<session_lock::LockInfo>,
        submitted_password: String,
        mut member: Option<Box<MemberJoin>>,
    ) {
        if let Some(join) = member.as_mut() {
            // A panel address alone does not authorize replacing a workbook.
            // Carry the verified room through the last snapshot chunk.
            let Some(info) = matching_lock.as_ref() else {
                self.set_status_warn("无法确认原文件的主持会话，未加入协作。请刷新成员面板后重试。");
                return;
            };
            if join.expected_room.as_ref().is_some_and(|room| *room != info.session) {
                self.set_status_warn("检测到主持会话已变化，未加入协作。请重新确认。");
                return;
            }
            if !info.session.is_empty() {
                join.expected_room = Some(info.session.clone());
            }
        }
        let prev_has_open_workbook = self.workspace.has_open_workbook;
        let started_from_home = self.workspace.show_start || !self.workspace.has_open_workbook;
        if let Some(reason) = matching_lock
            .as_ref()
            .and_then(|info| info.negotiate_protocol())
            .and_then(|neg| neg.denial_message(sheetcore::sync::ProtocolRole::Guest))
        {
            self.handle_protocol_mismatch_rejection(reason);
            return;
        }
        // 切换到新的访客标签之前记录原文件对应的身份和凭据；其他邀请只能使用显式传入的房间口令。
        // 刚输入的口令优先，否则首次加入仍会带着旧口令被拒。
        let explicit_join_pw = submitted_password.trim().to_string();
        let card_secret = explicit_join_pw.is_empty()
            && matching_lock.as_ref().is_some_and(|info| self.uses_card_secret(info));
        let source = matching_lock.as_ref().map(|info| {
            let secret = if explicit_join_pw.is_empty() {
                self.join_secret_for(info)
            } else {
                (explicit_join_pw.clone(), true)
            };
            (self.wb.title(), self.wb.path.clone(), info.session.clone(), secret)
        });
        // 仅当不是强制新标签、不是外部邀请链接、当前文件没有尚未同步的独立未保存改动，
        // 且文件旁存在匹配该地址的“新鲜”占用卡时才视为同文档就地接入；
        // 有未保存本地修改时保留原标签并在新标签接收快照，绝不覆盖用户编辑。
        // 接管失败的访客仍留有核对基线，手动重连同样就地核对，不另开标签。
        let has_unsynced_local_edits = self.wb.dirty && self.net.is_none()
            && !matching_lock.as_ref().is_some_and(|info| self.can_retry_guest_rejoin(info));
        // 断线访客既可重连原地址，也可通过同一共享文件的占用卡核对接任者的新地址。
        let shared_reconnect = self.is_shared_client_source() && matching_lock.is_some();
        let reconnecting_guest = !force_new_tab
            && !is_invite_link
            && !self.workspace.show_start
            && self.doc.collab.room_lost
            && self.net.as_ref().is_some_and(|n| {
                !n.hosting && (shared_reconnect || n.addr
                        .split(',')
                        .any(|a| a.trim().eq_ignore_ascii_case(&addr)))
            });
        let same_shared_doc = !force_new_tab && source.is_some() && !has_unsynced_local_edits
            && (self.net.is_none() || (reconnecting_guest && shared_reconnect));
        if reconnecting_guest && (self.has_unsent_or_unconfirmed_guest_edits()
            || self.cannot_verify_guest_replacement(
                matching_lock.as_ref().map_or("", |info| info.session.as_str()),
            ))
        {
            self.set_status_warn(net::UNCONFIRMED_TAKEOVER);
            return;
        }
        let current_is_empty_blank = !self.workspace.has_open_workbook
            || (self.wb.path.is_none()
                && !self.wb.dirty
                && self.net.is_none()
                && self.wb.sheets.iter().all(|s| s.used_bounds().is_none()));
        // 加入口令优先级：邀请链接内嵌口令 > 独立加入口令框 `join_password` > 非强制新标签时的当前文档 `room_password`
        let inherited_pw = if !explicit_join_pw.is_empty() {
            explicit_join_pw.clone()
        } else if force_new_tab {
            String::new()
        } else {
            self.doc.collab.room_password.clone()
        };
        let join_wake_ctx = self.async_host_start_wake_ctx();
        let mut pending_home_join: Option<(u64, bool, bool)> = None;
        if !self.workspace.has_open_workbook {
            self.new_document();
            if self.doc.collab.host_start_wake_ctx.is_none() {
                self.doc.collab.host_start_wake_ctx = join_wake_ctx.clone();
            }
            self.doc.collab.room_password = inherited_pw;
            // 鉴权（Welcome）完成前停留在首页与加入面板，避免口令错误或连接失败后把用户丢在空白表
            self.workspace.has_open_workbook = false;
            self.workspace.show_start = true;
            pending_home_join = Some((self.doc_uid, false, prev_has_open_workbook));
        } else if (force_new_tab && (!current_is_empty_blank || self.net.is_some()))
            || (protect_unrelated_workbook
                && !same_shared_doc
                && !current_is_empty_blank
                && !reconnecting_guest)
        {
            // 无论输入 cellan:// 邀请码还是普通 IP:端口，只要当前标签是已有工作簿或正在协作就开新标签，绝不覆盖或断开原会话
            if crate::doc_io::tabs::open_in_new_tab_after_check(self, PathBuf::new()).is_none() {
                return;
            }
            if self.doc.collab.host_start_wake_ctx.is_none() {
                self.doc.collab.host_start_wake_ctx = join_wake_ctx.clone();
            }
            self.doc.collab.room_password = inherited_pw;
            if started_from_home {
                self.workspace.show_start = true;
                pending_home_join = Some((self.doc_uid, true, prev_has_open_workbook));
            }
        } else if started_from_home {
            self.workspace.show_start = true;
            if !explicit_join_pw.is_empty() {
                self.doc.collab.room_password = explicit_join_pw;
            }
            pending_home_join = Some((self.doc_uid, false, prev_has_open_workbook));
        } else {
            self.workspace.show_start = false;
            self.workspace.has_open_workbook = true;
            if !explicit_join_pw.is_empty() {
                self.doc.collab.room_password = explicit_join_pw;
            }
        }
        if let Some(sec) = invite_secret {
            self.doc.collab.room_password = sec;
        }
        let site = rand_site();
        let base_hash = if !self.wb.dirty {
            self.doc.collab.wb_base_hash.clone()
        } else {
            String::new()
        };
        match matching_lock.as_ref().filter(|_| self.wb.path.is_some()) {
            Some(info) => self.note_join_attempt(info, card_secret),
            None => self.doc.collab.join_backoff = None,
        }
        let mut forwardable = true;
        let handoff = net::SnapshotHandoff::Prepared(Some(self.wb.styles.clone()));
        let join_res = if let Some((title, path, session, (secret, may_forward))) = source {
            forwardable = may_forward;
            net::join_discovered_with_session_and_handoff(
                site,
                self.app.my_name.clone(),
                title,
                &addr,
                secret,
                base_hash,
                (!session.is_empty()).then_some(session),
                path,
                handoff,
            )
        } else {
            net::join_with_base_and_handoff(
                site,
                self.app.my_name.clone(),
                self.wb.title(),
                &addr,
                self.doc.collab.room_password.trim().to_owned(),
                base_hash,
                handoff,
            )
        };
        match join_res {
            Ok(mut n) => {
                self.cancel_pending_host_start();
                self.dialogs.collab_chart_app.members_join_error = None;
                self.workspace.pending_home_join_doc = pending_home_join;
                if !forwardable {
                    n.share_secret.clear();
                }
                let keep_shared_source = same_shared_doc
                    || self.is_shared_client_source()
                    || (!force_new_tab
                        && !is_invite_link
                        && !protect_unrelated_workbook
                        && self.wb.path.as_deref().is_some_and(session_lock::is_network_path));
                self.doc.collab.shared_client_source = self
                    .wb
                    .path
                    .clone()
                    .filter(|_| keep_shared_source)
                    .map(|path| (self.doc_uid, path));
                self.doc.collab.delegated_save_pending = None;
                self.doc.collab.joined_doc = false;
                self.doc.collab.in_snapshot = false;
                self.doc.collab.snapshot_is_delta = false;
                self.doc.collab.room_lost = false;
                self.doc.collab.host_closed_gracefully = false;
                self.doc.collab.closed_host_session = None;
                self.doc.collab.urgent_failover = false;
                self.doc.collab.failover_retry_at = None;
                self.doc.collab.collab_ui_cache = None;
                if let Some(p) = self.wb.path.as_deref() {
                    session_lock::invalidate_read_cache(p);
                }
                // 从断线的旧会话换到新会话：旧副本里自己的编辑先暂存，快照后补发
                self.stash_own_ops_for_rejoin();
                self.doc.collab.shift_intro.clear_peer_shift_tracking();
                self.doc.collab.peer = Some(Peer::new(site));
                self.doc.collab.peers_list = vec![(site, self.app.my_name.clone(), (site % 7) as u8)];
                if same_shared_doc && let Some(info) = matching_lock.as_ref() {
                    n.takeover = self.carry_guest_takeover(info);
                } else {
                    self.doc.collab.guest_rejoin = None;
                }
                self.doc.collab.outbox.clear();
                if let Some(ctx) = join_wake_ctx
                    .as_ref()
                    .or(self.doc.collab.host_start_wake_ctx.as_ref())
                {
                    n.set_wake_ctx(ctx);
                } else if let Some(ctx) = self.async_host_start_wake_ctx() {
                    n.set_wake_ctx(&ctx);
                }
                self.net = Some(n);
                self.doc.collab.clear_foreign_host_block();
                self.doc.collab.last_host_saved_hhmm = None;
                self.tasks.clear_foreign_host_autosave_pause();
                self.clear_notice_tag("collab_fw_blocked");
                self.clear_notice_tag("collab_join_blocked_dirty");
                self.clear_notice_tag("collab_join_denied");
                self.clear_notice_tag("collab_lease_lost");
                self.clear_notice_tag("collab_conflict");
                self.status = format!("正在后台连接 {addr} …");
                self.on_collab_session_boundary_changed("正在加入局域网协作会话，当前 AI 会话已重置。");
                if let Some(mut join) = member && let Some(n) = self.net.as_ref() {
                    join.connecting(n.handle_id(), self.doc.collab.collab_session_epoch);
                    self.tasks.member_join = Some(join);
                }
            }
            Err(e) => {
                let msg = format!("连接失败: {e}");
                if self.wb.path.is_some() {
                    self.set_collab_join_denied_notice(&msg);
                }
                self.status = msg.clone();
                self.workspace.pending_home_join_doc = pending_home_join;
                self.revert_pending_home_join(Some(msg));
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn run_file_election_preflight_for_test(
        path: &std::path::Path,
        my_host_session: Option<&str>,
        takeover_from: Option<&str>,
        host_closed_gracefully: bool,
        mark_auto_join_tried: bool,
        probe_cache: &mut session_lock::ProbeCache,
        cancelled: &AtomicBool,
    ) -> HostStartPreflightOutcome {
        run_file_election_preflight(
            path,
            my_host_session,
            takeover_from,
            host_closed_gracefully,
            mark_auto_join_tried,
            probe_cache,
            cancelled,
        )
    }
}

struct PendingJoinProbe {
    addr: String,
    invite_secret: Option<String>,
    is_invite_link: bool,
    protect_unrelated_workbook: bool,
    force_new_tab: bool,
    expected_path: Option<PathBuf>,
    member_id: Option<u64>,
    submitted_password: String,
    rx: std::sync::mpsc::Receiver<Option<session_lock::LockInfo>>,
}

fn pending_join_probes() -> &'static std::sync::Mutex<std::collections::HashMap<u64, PendingJoinProbe>> {
    static MAP: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<u64, PendingJoinProbe>>,
    > = std::sync::OnceLock::new();
    MAP.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// 关闭标签页时丢弃该文档仍在等待的入会探测：探测线程随后发送的结果因接收端已释放而作废，
/// 条目中的邀请口令先覆写再释放，避免关标签后残留在进程级表里。返回是否确有条目被移除。
pub(crate) fn discard_pending_join_probe(doc_uid: u64) -> bool {
    let removed = pending_join_probes()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&doc_uid);
    let Some(probe) = removed else {
        return false;
    };
    if let Some(secret) = probe.invite_secret {
        let mut bytes = secret.into_bytes();
        bytes.fill(0);
        std::hint::black_box(&bytes);
    }
    true
}

#[cfg(test)]
mod pending_join_probe_lifecycle_tests {
    use super::*;
    use crate::test_env::TestEnv;

    fn has_probe(doc_uid: u64) -> bool {
        pending_join_probes()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&doc_uid)
    }

    #[test]
    fn closing_tab_discards_pending_join_probe_entry() {
        let env = TestEnv::new("join-probe-close-tab");
        let ctx = egui::Context::default();
        for close_parked in [false, true] {
            let mut app = SheetApp::new_with_context(&ctx, None);
            app.workspace.show_start = false;
            app.workspace.has_open_workbook = true;
            app.wb.path = Some(env.path(&format!("probe-{close_parked}.xlsx")));
            app.doc.collab.host_start_wake_ctx = Some(ctx.clone());
            app.dialogs.collab_chart_app.join_addr = "127.0.0.1:9".into();
            let uid = app.doc_uid;
            app.join_shared_in_place();
            assert!(has_probe(uid), "文件型工作簿入会应先登记后台探测");

            let idx = if close_parked {
                app.open_in_new_tab(PathBuf::new());
                assert_ne!(app.doc_uid, uid);
                0
            } else {
                app.workspace.active_tab
            };
            app.force_close_tab(idx);
            assert!(!has_probe(uid), "关闭标签后不得残留入会探测条目（close_parked={close_parked}）");
        }
    }

    #[test]
    fn discard_pending_join_probe_removes_only_target_entry() {
        let (_tx_a, rx_a) = std::sync::mpsc::channel();
        let (_tx_b, rx_b) = std::sync::mpsc::channel();
        let (a, b) = (crate::next_doc_uid(), crate::next_doc_uid());
        for (uid, rx) in [(a, rx_a), (b, rx_b)] {
            pending_join_probes().lock().unwrap_or_else(|e| e.into_inner()).insert(
                uid,
                PendingJoinProbe {
                    addr: "127.0.0.1:9".into(),
                    invite_secret: Some("secret".into()),
                    is_invite_link: false,
                    protect_unrelated_workbook: false,
                    force_new_tab: false,
                    expected_path: None,
                    member_id: None,
                    submitted_password: String::new(),
                    rx,
                },
            );
        }
        assert!(discard_pending_join_probe(a));
        assert!(!discard_pending_join_probe(a), "重复丢弃应为无变化");
        assert!(!has_probe(a));
        assert!(has_probe(b), "不得误删其他文档的探测");
        assert!(discard_pending_join_probe(b));
    }
}

#[cfg(test)]
mod collab_outbox_session_tests {
    use super::*;
    use crate::data_reorder::{sort_apps_with_baseline, until};
    use crate::test_env::TestEnv;
    use sheetcore::tx::{CellBatchIntent, CellWrite};
    use sheetcore::{Cell, Value};

    fn text(s: &str) -> Cell {
        Cell {
            value: Value::Text(s.into()),
            formula: None,
        }
    }

    fn three_outboxes(ctx: &egui::Context) -> Box<SheetApp> {
        let mut app = SheetApp::new_with_context(ctx, None);
        app.workspace.has_open_workbook = true;
        app.workspace.show_start = false;
        for site in 1..=3 {
            if site != 1 { app.new_document(); }
            app.net = Some(net::host_for_test(site, "host", "outbox", "pw").0);
            app.doc.collab.peer = Some(sheetcore::sync::Peer::new(site));
        }
        app
    }

    fn queue_cells(state: &mut doc_session::DocCollabState, uid: u64, net: &net::Net, count: usize) {
        let peer = state.peer.as_mut().unwrap();
        let cell = Cell { value: Value::Number(1.0), formula: None };
        let ops = (0..count as u32).map(|r| peer.local_set_shared(0, r, 0, &cell)).collect();
        state.outbox.enqueue_cells(uid, &net.outbox_session_id(), ops);
    }

    #[test]
    fn outbox_frame_shares_one_budget_and_skips_disconnected_rooms() {
        let _env = TestEnv::new("outbox-multi-budget");
        let ctx = egui::Context::default();
        let mut app = three_outboxes(&ctx);
        let limit = COLLAB_OUTBOX_FRAME_BUDGET;
        for tab in &mut app.workspace.tabs[..2] {
            let TabSlot::Parked(doc) = tab else { panic!() };
            queue_cells(&mut doc.state.collab, doc.core.doc_uid, doc.core.net.as_ref().unwrap(), limit / 2);
        }
        app.enqueue_collab_cell_ops(&[(0, 0, 0)]);
        assert_eq!(app.doc.collab.outbox.dispatched_cell_log().len(), 1);
        for tab in &app.workspace.tabs[..2] {
            let TabSlot::Parked(doc) = tab else { panic!() };
            assert_eq!(doc.state.collab.outbox.pending_ops(), limit / 2);
        }
        queue_cells(&mut app.doc.collab, app.doc_uid, app.net.as_ref().unwrap(), limit + limit / 2);
        // Drive the real phase. A duplicate drain after poll_find_scan would
        // incorrectly use a second allowance even with no find job.
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            crate::frame_pipeline::FramePipelineHost::run_phase2_chart_and_find_scan(&mut *app, ctx);
        });
        app.find.find = "no matching cell".into();
        app.start_replace_scan();
        assert!(app.find_jobs.find_scan.is_none());
        assert_eq!(app.doc.collab.outbox.pending_ops(), limit);
        for tab in &mut app.workspace.tabs[..2] {
            let TabSlot::Parked(doc) = tab else { panic!() };
            assert_eq!(doc.state.collab.outbox.pending_ops(), limit / 4);
            doc.state.collab.room_lost = true;
        }
        assert_eq!(app.drain_collab_outbox_frame().dispatched_ops, limit);
        for tab in &mut app.workspace.tabs[..2] {
            let TabSlot::Parked(doc) = tab else { panic!() };
            assert_eq!(doc.state.collab.outbox.pending_ops(), limit / 4);
            doc.state.collab.room_lost = false;
        }
        app.drain_collab_outbox_frame();
        for tab in &app.workspace.tabs[..2] {
            let TabSlot::Parked(doc) = tab else { panic!() };
            let log = doc.state.collab.outbox.dispatched_cell_log();
            assert_eq!(log.len(), limit / 2);
            assert!(log.windows(2).all(|ops| ops[0].4 < ops[1].4));
        }
    }

    #[test]
    fn outbox_rotates_whole_style_chunks_without_overtaking() {
        let _env = TestEnv::new("outbox-style-share");
        let mut app = three_outboxes(&egui::Context::default());
        let chunk = sheetcore::sync::STYLE_PALETTE_CHUNK_ITEMS;
        assert_eq!(chunk * 2, COLLAB_OUTBOX_FRAME_BUDGET);
        queue_cells(&mut app.doc.collab, app.doc_uid, app.net.as_ref().unwrap(), 4 * chunk);
        for (idx, tab) in app.workspace.tabs[..2].iter_mut().enumerate() {
            let TabSlot::Parked(doc) = tab else { panic!() };
            let uid = doc.core.doc_uid;
            let net = doc.core.net.as_ref().unwrap();
            let state = &mut doc.state.collab;
            if idx == 0 {
                queue_cells(state, uid, net, chunk / 2);
            } else {
                // This stale chunk must not hide the true cost of the first valid payload.
                queue_cells(state, uid + 100, net, 1);
            }
            let styles = (0..chunk as u32).map(|row| (row, 1, Default::default())).collect();
            state.outbox.enqueue_styles(uid, &net.outbox_session_id(), 0, styles);
            if idx == 1 { queue_cells(state, uid, net, 1); }
        }
        // First pass has only half a chunk left. Next the second room goes
        // first, then the first room. The cell after the style remains last.
        for expected in [[chunk, chunk + 1], [chunk, 1], [0, 1], [0, 0]] {
            assert_eq!(app.drain_collab_outbox_frame().dispatched_ops, chunk);
            for (idx, tab) in app.workspace.tabs[..2].iter().enumerate() {
                let TabSlot::Parked(doc) = tab else { panic!() };
                assert_eq!(doc.state.collab.outbox.pending_ops(), expected[idx]);
            }
        }
    }

    fn run_large_replace_leaving_outbox_pending(sender: &mut SheetApp, receiver: &mut SheetApp, rows: u32, replacement: &str) {
        sender.workspace.has_open_workbook = true;
        for r in 0..rows {
            sender.wb.sheets[0].set(r, 2, text("before"));
            receiver.wb.sheets[0].set(r, 2, text("before"));
        }
        sender.find.find = "before".into();
        sender.find.replace = replacement.into();
        sender.replace_all();
        let started = std::time::Instant::now();
        while sender.find_jobs.find_scan.is_some() {
            sender.poll_find_scan();
            assert!(started.elapsed().as_secs() < 15, "async replace timed out");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            sender.wb.sheet(0).value(rows - 1, 2),
            Value::Text(replacement.into())
        );
        assert!(
            !sender.doc.collab.outbox.is_empty(),
            "replace over COLLAB_OUTBOX_FRAME_BUDGET must leave unsent chunks in CollabOutbox"
        );
    }

    fn wait_peer_all_replaced(name: &str, receiver: &mut SheetApp, rows: u32, expected: &str) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let want = Value::Text(expected.into());
        while receiver.wb.sheet(0).value(rows - 1, 2) != want && std::time::Instant::now() < deadline {
            receiver.poll_net();
            std::thread::sleep(Duration::from_millis(2));
        }
        for row in 0..rows {
            assert_eq!(
                receiver.wb.sheet(0).value(row, 2),
                want,
                "{name}: missing replacement at C{}",
                row + 1
            );
        }
    }

    #[test]
    fn m5_audit_exit_budget_includes_unsent_outbox_chunks() {
        let env = TestEnv::new("m5-audit-exit-deadline");
        let (mut host, _guest) = sort_apps_with_baseline(&env, |_| {});
        let session = host.net.as_ref().unwrap().outbox_session_id();
        let op = host.doc.collab.peer.as_mut().unwrap().local_set_shared(0, 2, 3, &text("pending"));
        host.doc.collab.outbox.enqueue_cells(host.doc_uid, &session, vec![op]);
        let report = host.exit_collab_session_with_timeout(SessionExitReason::LeaveRoom, Duration::ZERO);
        assert_eq!(report.outcome, DeliveryFlushOutcome::TimedOut { remaining_ops: 1 });
        assert_eq!((report.drained_outbox_ops, report.remaining_outbox_ops), (0, 1));
    }

    #[test]
    fn m5_audit_rejoin_deduplicates_then_restores_lamport_order() {
        let env = TestEnv::new("m5-audit-rejoin-cell-order");
        let (_host, mut guest) = sort_apps_with_baseline(&env, |_| {});
        let peer = guest.doc.collab.peer.as_mut().unwrap();
        for r in (0..=sheetcore::sync::LIVE_OP_BATCH as u32).rev() {
            peer.local_set_shared(0, r, 3, &text("first"));
        }
        peer.local_set_shared(0, 1, 3, &text("latest"));
        guest.stash_own_ops_for_rejoin();
        guest.stash_own_ops_for_rejoin();
        let (_, ops) = guest.doc.collab.rejoin_outbox.as_ref().unwrap();
        assert_eq!(ops.len(), sheetcore::sync::LIVE_OP_BATCH + 1);
        assert!(ops.windows(2).all(|w| w[0].ts < w[1].ts));
        assert_eq!(ops.last().unwrap().row, 1);
    }

    #[test]
    fn m5_audit_reconnect_recovers_unsent_style_merge_and_meta_once() {
        let env = TestEnv::new("m5-audit-rejoin-mixed");
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});
        let old = guest.net.as_ref().unwrap().outbox_session_id();
        let uid = guest.doc_uid;
        let rect = (3, 5, 3, 6);
        let mut style = sheetcore::style::CellStyle::default();
        style.bold = true;
        // Leave three non-cell chunks behind the frame budget at disconnect.
        guest.doc.collab.outbox.enqueue_styles(uid, &old, 0, vec![(2, 5, style)]);
        guest.enqueue_collab_merge(0, rect, true);
        guest.enqueue_collab_sheet_meta(0, sheetcore::sync::SheetMetaKind::HiddenCols(vec![(8, true)]));
        assert_eq!(guest.doc.collab.outbox.pending_ops(), 3);
        guest.net.as_ref().unwrap().disconnect_socket_for_test();
        until(&mut host, &mut guest, |_, g| g.doc.collab.room_lost);
        until(&mut host, &mut guest, |_, g| {
            g.doc.collab.joined_doc && !g.doc.collab.room_lost && !g.doc.collab.in_snapshot
                && g.net.as_ref().unwrap().outbox_session_id() != old
        });
        let restored = |app: &SheetApp| {
            let sh = app.wb.sheet(0);
            app.wb.styles.get(sh.style_of(2, 5)).bold
                && sh.merges.contains(&rect) && sh.hidden_cols.contains(&8)
        };
        assert!(restored(&guest), "local replay missing after reconnect: {}", guest.status);
        until(&mut host, &mut guest, |h, _| restored(h));
        assert!(guest.doc.collab.outbox.is_empty());
        assert!(guest.doc.collab.rejoin_style_outbox.is_empty());
        assert!(guest.doc.collab.rejoin_merge_outbox.is_empty());
        assert!(guest.doc.collab.outbox.take_rejoin_meta().is_empty());
    }

    fn stage_guest_tail(guest: &mut SheetApp, cells: &[(u32, u32, &str)]) {
        let session = guest.net.as_ref().unwrap().outbox_session_id();
        let mut ops = Vec::new();
        for &(r, c, value) in cells {
            guest.wb.sheets[0].set(r, c, text(value));
            ops.push(guest.doc.collab.peer.as_mut().unwrap().local_set_shared(0, r, c, &text(value)));
        }
        guest.doc.collab.outbox.enqueue_cells(guest.doc_uid, &session, ops);
    }

    #[test]
    fn m5_audit_remote_axis_move_preserves_pending_guest_input() {
        let env = TestEnv::new("m5-audit-remote-axis");
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});
        stage_guest_tail(&mut guest, &[(0, 4, "follow")]);
        assert!(host.move_axis_headers(true, 0, 1, 3), "{}", host.status);
        until(&mut host, &mut guest, |_, g| g.doc.collab.shift_intro.applied_seq > 0);
        assert_eq!(guest.wb.sheet(0).value(2, 4), Value::Text("follow".into()));
        assert_eq!(guest.drain_collab_outbox_all().dispatched_ops, 1);
        until(&mut host, &mut guest, |h, _| h.wb.sheet(0).value(2, 4) == Value::Text("follow".into()));
        assert_eq!(host.wb.sheet(0).value(0, 4), Value::Empty);
    }

    #[test]
    fn m5_audit_remote_partial_shift_archives_only_intersecting_guest_inputs() {
        let env = TestEnv::new("m5-audit-remote-partial");
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});
        stage_guest_tail(&mut guest, &[(41, 0, "conflict"), (41, 3, "safe")]);
        host.sel = (1, 0);
        host.sel_end = host.sel;
        host.shift_cells(true, false);
        until(&mut host, &mut guest, |_, g| !g.doc.collab.cancelled_offline_drafts.is_empty());
        until(&mut host, &mut guest, |h, g| {
            g.doc.collab.joined_doc && !g.doc.collab.room_lost && !g.doc.collab.in_snapshot
                && h.wb.sheet(0).value(41, 3) == Value::Text("safe".into())
        });
        assert_eq!(guest.doc.collab.cancelled_offline_drafts.len(), 1);
        let draft = &guest.doc.collab.cancelled_offline_drafts[0];
        assert_eq!((draft.row, draft.col), (41, 0));
        assert!(guest.export_cancelled_offline_drafts_tsv().contains("conflict"));
        for app in [&host, &guest] {
            assert_eq!(app.wb.sheet(0).value(41, 0), Value::Empty);
            assert_eq!(app.wb.sheet(0).value(41, 3), Value::Text("safe".into()));
        }
    }

    #[test]
    fn m5_audit_remote_insert_rebases_unsubmitted_guest_tail_once() {
        let env = TestEnv::new("m5-audit-remote-insert");
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});
        let rows = COLLAB_OUTBOX_FRAME_BUDGET as u32 + 1;
        run_large_replace_leaving_outbox_pending(&mut guest, &mut host, rows, "moved");
        // Isolate the unsent UI tail. The preceding batch is already authoritative.
        until(&mut host, &mut guest, |h, _| h.wb.sheet(0).value(rows - 2, 2) == Value::Text("moved".into()));
        let mut style = sheetcore::style::CellStyle::default();
        style.bold = true;
        guest.enqueue_collab_styles(0, vec![(rows - 1, 2, style)]);
        guest.enqueue_collab_merge(0, (3, 6, 3, 7), true);
        guest.enqueue_collab_sheet_meta(0, sheetcore::sync::SheetMetaKind::HiddenRows(vec![(5, true)]));
        host.structural(sheetcore::structural::Structural::InsertRows { at: 0, n: 1 });
        until(&mut host, &mut guest, |_, g| g.wb.sheet(0).value(1, 0) == Value::Number(2.));
        assert_eq!(guest.wb.sheet(0).value(rows, 2), Value::Text("moved".into()));
        assert_eq!(guest.drain_collab_outbox_all().dispatched_ops, 4);
        until(&mut host, &mut guest, |h, _| !h.wb.sheet(0).hidden_rows_user.is_empty());
        let sh = host.wb.sheet(0);
        assert_eq!(sh.value(rows, 2), Value::Text("moved".into()));
        assert!(host.wb.styles.get(sh.style_of(rows, 2)).bold);
        assert!(!host.wb.styles.get(sh.style_of(rows - 1, 2)).bold);
        assert!(sh.merges.contains(&(4, 6, 4, 7)));
        assert!(sh.hidden_rows_user.contains(&6));
    }

    #[test]
    fn m5_audit_replace_then_insert_preserves_queued_tail() {
        let env = TestEnv::new("m5-audit-replace-insert");
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});
        let rows = COLLAB_OUTBOX_FRAME_BUDGET as u32 + 1;
        run_large_replace_leaving_outbox_pending(&mut host, &mut guest, rows, "moved");
        host.structural(sheetcore::structural::Structural::InsertRows { at: 0, n: 1 });
        until(&mut host, &mut guest, |h, _| {
            !h.net.as_ref().unwrap().pending_structure()
                && h.wb.sheet(0).value(rows, 2) == Value::Text("moved".into())
        });
        assert_eq!(host.wb.sheet(0).value(rows, 2), Value::Text("moved".into()), "{}", host.status);
        host.drain_collab_outbox_all();
        until(&mut host, &mut guest, |_, g| g.wb.sheet(0).value(1, 0) == Value::Number(2.));
        assert_eq!(guest.wb.sheet(0).value(rows, 2), Value::Text("moved".into()));
        assert_eq!(guest.wb.sheet(0).value(0, 2), Value::Empty);
    }

    #[test]
    fn m5_audit_new_comment_cannot_overtake_pending_note_metadata() {
        use sheetcore::model::CellRef;
        use sheetcore::sync::SheetMetaKind;

        let env = TestEnv::new("m5-audit-comment-fifo");
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});
        let session = host.net.as_ref().unwrap().outbox_session_id();
        for (row, as_thread) in [(2, false), (3, true)] {
            // An earlier paste has changed the local legacy note, but its chunk
            // still sits behind the frame budget when the next edit arrives.
            let key = CellRef::new(row, 4);
            let old = sheetcore::notes::Note {
                r: row, c: 4, author: "Alice".into(), text: "pending".into(),
            };
            host.wb.sheet_mut(0).notes.insert(key, old.clone());
            host.doc.collab.outbox.enqueue_sheet_meta(host.doc_uid, &session, 0, SheetMetaKind::Note {
                row, col: 4, author: old.author, text: Some(old.text),
            });
            assert_eq!(host.doc.collab.outbox.pending_ops(), 1);
            assert_eq!(host.set_comment_cell(0, row, 4, "latest", Some("Alice"), as_thread), Ok(true));
            assert!(host.doc.collab.outbox.is_empty());
        }
        // Wait for a later marker so a stale note cannot arrive after the assertion.
        host.enqueue_collab_sheet_meta(0, SheetMetaKind::HiddenCols(vec![(9, true)]));
        until(&mut host, &mut guest, |_, g| g.wb.sheet(0).hidden_cols.contains(&9));
        let remote = guest.wb.sheet(0);
        assert_eq!(remote.notes[&CellRef::new(2, 4)].text, "latest");
        let key = CellRef::new(3, 4);
        assert_eq!(remote.threads[&key].entries[0].text, "latest");
        assert_eq!(remote.threads.get(&key), host.wb.sheet(0).threads.get(&key));
    }

    #[test]
    fn m5_audit_rejected_sheet_meta_never_reports_delivered() {
        let env = TestEnv::new("m5-audit-outbox-meta");
        let (mut host, _guest) = sort_apps_with_baseline(&env, |_| {});
        let invalid = sheetcore::sync::SheetMetaKind::ColWidths(vec![(0, 4097.)]);
        assert!(!invalid.valid(0));
        host.enqueue_collab_sheet_meta(0, invalid);
        let report = host.exit_collab_session(SessionExitReason::LeaveRoom);
        assert_eq!(report.outcome, DeliveryFlushOutcome::Rejected, "{report:?}");
    }

    #[test]
    fn m5_audit_guest_style_only_exit_waits_for_host_rejection() {
        let env = TestEnv::new("m5-audit-guest-style-deny");
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});
        host.sel = (1, 1);
        host.sel_end = host.sel;
        host.begin_edit(None);
        until(&mut host, &mut guest, |_, g| g.lock_holder_on(0, 1, 1).is_some());
        guest.enqueue_collab_styles(0, vec![(1, 1, Default::default())]);
        let report = guest.exit_collab_session(SessionExitReason::LeaveRoom);
        assert_eq!(report.outcome, DeliveryFlushOutcome::Rejected, "{report:?}");
    }

    #[test]
    fn m5_audit_guest_rejection_does_not_cancel_later_valid_batches() {
        let env = TestEnv::new("m5-audit-guest-deny-prefix");
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});
        host.sel = (1, 1);
        host.sel_end = host.sel;
        host.begin_edit(None);
        until(&mut host, &mut guest, |_, g| g.lock_holder_on(0, 1, 1).is_some());
        guest.enqueue_collab_cell_ops(&[(0, 1, 1)]);
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while guest.net.as_ref().unwrap().write_deny_count() == 0 {
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        run_large_replace_leaving_outbox_pending(&mut guest, &mut host, 10_000, "valid");
        let report = guest.exit_collab_session(SessionExitReason::LeaveRoom);
        assert_eq!(report.outcome, DeliveryFlushOutcome::Rejected, "{report:?}");
        wait_peer_all_replaced("after rejection", &mut host, 10_000, "valid");
    }

    #[test]
    fn collab_outbox_commit_order_prevents_causality_inversion_in_live_room() {
        let env = TestEnv::new("m54-outbox-causality-order");
        let rows = (COLLAB_OUTBOX_FRAME_BUDGET + 1_808) as u32; // 10,000 rows > 8,192 frame budget
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |wb| {
            for r in 0..rows {
                wb.sheets[0].set(r, 2, text("before"));
            }
        });
        host.workspace.has_open_workbook = true;
        host.doc.collab.outbox.clear_dispatched_log();

        // Commit #1: Replace All > 8,192 cells -> Frame 1 drains exactly 8,192 ops, leaving 1,808 queued.
        host.find.find = "before".into();
        host.find.replace = "after_v1".into();
        host.replace_all();
        let started = std::time::Instant::now();
        while host.find_jobs.find_scan.is_some() {
            host.poll_find_scan();
            assert!(started.elapsed().as_secs() < 15);
            std::thread::sleep(Duration::from_millis(1));
        }

        let remaining_after_frame1 = host.doc.collab.outbox.pending_ops();
        assert_eq!(
            remaining_after_frame1,
            rows as usize - COLLAB_OUTBOX_FRAME_BUDGET,
            "Frame 1 must dispatch exactly COLLAB_OUTBOX_FRAME_BUDGET ops"
        );
        assert!(
            !host.doc.collab.outbox.chunks().is_empty(),
            "Commit #1 tail chunks must still reside in CollabOutbox before Commit #2"
        );
        let commit1_seq = host.doc.collab.outbox.chunks().front().unwrap().commit_seq();

        // Immediately BEFORE draining Frame 2, edit overlapping tail cells:
        // - Commit #2 via `execute_cell_batch_edit` (queues strictly FIFO behind Commit #1 in CollabOutbox)
        // - Commit #3 via `execute_single_replace_tx` (queues strictly FIFO behind Commit #2 in CollabOutbox)
        // - Commit #4 via interactive `cell_edit` (`begin_edit` + `commit_edit`, ALSO queues strictly FIFO
        //   behind Commit #3 in CollabOutbox with monotonic Lamport ts!)
        let overlap_batch_row = rows - 500;
        let overlap_single_row = rows - 1;
        let overlap_cell_edit_row = rows - 2;
        host.execute_cell_batch_edit(
            CellBatchIntent::new(0, vec![CellWrite::cell(overlap_batch_row, 2, text("FINAL_V2"))]),
            "覆盖编辑",
            (0, overlap_batch_row, 2),
        )
        .expect("Commit #2 execute_cell_batch_edit must succeed");

        assert!(
            host.execute_single_replace_tx(0, overlap_single_row, 2, text("FINAL_V3"), None)
                .expect("Commit #3 execute_single_replace_tx must succeed")
        );

        host.sel = (overlap_cell_edit_row, 2);
        host.sel_end = (overlap_cell_edit_row, 2);
        host.begin_edit(Some("FINAL_CELL_EDIT".into()));
        assert!(host.editing.is_some(), "host must enter interactive edit mode");
        host.commit_edit(None);
        let cell_edit_ts = host
            .doc
            .collab
            .peer
            .as_ref()
            .unwrap()
            .cells
            .get(&(0, overlap_cell_edit_row, 2))
            .expect("interactive cell_edit must mint peer op")
            .ts;

        // Before Frame 2 drains, Commit #2, #3, and #4 (including interactive cell_edit)
        // must ALL be queued strictly BEHIND Commit #1 in CollabOutbox!
        assert_eq!(
            host.doc.collab.outbox.pending_ops(),
            remaining_after_frame1 + 3,
            "Commit #2, #3, and #4 must queue behind Commit #1 without preempting Frame 1 budget"
        );
        let queued_seqs: Vec<u64> = host
            .doc
            .collab
            .outbox
            .chunks()
            .iter()
            .map(|c| c.commit_seq())
            .collect();
        assert!(
            queued_seqs.windows(2).all(|w| w[0] <= w[1]),
            "queued chunk commit_seq must be monotonically non-decreasing: {queued_seqs:?}"
        );
        let commit2_seq = queued_seqs[queued_seqs.len() - 3];
        let commit3_seq = queued_seqs[queued_seqs.len() - 2];
        let commit4_seq = *queued_seqs.last().unwrap();
        assert!(commit1_seq < commit2_seq && commit2_seq < commit3_seq && commit3_seq < commit4_seq);

        // Drain remaining frames and synchronize to Guest over real TCP.
        while !host.doc.collab.outbox.is_empty() {
            let step = host.drain_collab_outbox_frame();
            assert!(step.dispatched_ops <= COLLAB_OUTBOX_FRAME_BUDGET);
            assert!(step.dispatched_ops > 0);
        }
        until(&mut host, &mut guest, |_, g| {
            g.wb.sheet(0).value(overlap_single_row, 2) == Value::Text("FINAL_V3".into())
                && g.wb.sheet(0).value(overlap_batch_row, 2) == Value::Text("FINAL_V2".into())
                && g.wb.sheet(0).value(overlap_cell_edit_row, 2) == Value::Text("FINAL_CELL_EDIT".into())
        });

        // Hard Assertion ① & ②: Commit #1 Lamport ts < Commit #2 < Commit #3 < Commit #4, AND strict wire FIFO!
        let log = host.doc.collab.outbox.dispatched_cell_log();
        assert_eq!(log.len(), rows as usize + 3);
        let c1_entries = &log[..rows as usize];
        let c2_entry = log[rows as usize];
        let c3_entry = log[rows as usize + 1];
        let c4_entry = log[rows as usize + 2];

        assert!(
            c1_entries.iter().all(|&(seq, _, _, _, _)| seq == commit1_seq),
            "all Commit #1 ops must dispatch before Commit #2 on the wire"
        );
        assert_eq!(c2_entry.0, commit2_seq);
        assert_eq!((c2_entry.1, c2_entry.2, c2_entry.3), (0, overlap_batch_row, 2));
        assert_eq!(c3_entry.0, commit3_seq);
        assert_eq!((c3_entry.1, c3_entry.2, c3_entry.3), (0, overlap_single_row, 2));
        assert_eq!(c4_entry.0, commit4_seq);
        assert_eq!((c4_entry.1, c4_entry.2, c4_entry.3), (0, overlap_cell_edit_row, 2));
        assert_eq!(c4_entry.4, cell_edit_ts);

        let c1_max_ts = c1_entries.iter().map(|e| e.4).max().unwrap();
        assert!(
            c1_entries.windows(2).all(|w| w[0].4 < w[1].4),
            "Commit #1 Lamport timestamps must be strictly monotonic"
        );
        assert!(
            c1_max_ts < c2_entry.4 && c2_entry.4 < c3_entry.4 && c3_entry.4 < c4_entry.4,
            "causality invariant violated: max(ts_c1)={c1_max_ts}, ts_c2={}, ts_c3={}, ts_c4={}",
            c2_entry.4,
            c3_entry.4,
            c4_entry.4
        );

        // Hard Assertion ③: Both Host and Guest converge to Commit #2/#3/#4, never overwritten by Commit #1!
        for row in 0..rows {
            let expected = if row == overlap_batch_row {
                Value::Text("FINAL_V2".into())
            } else if row == overlap_single_row {
                Value::Text("FINAL_V3".into())
            } else if row == overlap_cell_edit_row {
                Value::Text("FINAL_CELL_EDIT".into())
            } else {
                Value::Text("after_v1".into())
            };
            assert_eq!(host.wb.sheet(0).value(row, 2), expected, "host row {row}");
            assert_eq!(guest.wb.sheet(0).value(row, 2), expected, "guest row {row}");
        }
    }

    #[test]
    fn collab_outbox_five_voluntary_exit_paths_deliver_and_report_reasons() {
        let rows = 10_000u32;

        // 1. CloseActiveTab (Host closes active tab while outbox still has unsent tail chunks)
        {
            let env = TestEnv::new("m54-exit-close-active-tab");
            let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});
            run_large_replace_leaving_outbox_pending(&mut host, &mut guest, rows, "exit_active");
            let active = host.workspace.active_tab;
            host.force_close_tab(active);
            let report = host
                .app
                .last_collab_exit
                .clone()
                .expect("CloseActiveTab must record SessionExitReport");
            assert_eq!(report.reason, SessionExitReason::CloseActiveTab);
            assert_eq!(report.outcome, DeliveryFlushOutcome::Delivered);
            assert_eq!(
                report.drained_outbox_ops,
                rows as usize - COLLAB_OUTBOX_FRAME_BUDGET
            );
            assert!(host.doc.collab.outbox.is_empty());
            wait_peer_all_replaced("CloseActiveTab", &mut guest, rows, "exit_active");
        }

        // 2. CloseBackgroundTab (Guest parks active tab with live session + parked outbox op, then closes parked tab)
        {
            let env = TestEnv::new("m54-exit-close-bg-tab");
            let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});
            run_large_replace_leaving_outbox_pending(&mut guest, &mut host, rows, "exit_bg");
            let uid_a = guest.doc_uid;
            guest.open_in_new_tab(std::path::PathBuf::new());
            assert_ne!(guest.doc_uid, uid_a);
            // Also inject one parked outbox op on the parked tab to verify Stage 1 drains parked outbox on close!
            if let TabSlot::Parked(doc) = &mut guest.workspace.tabs[0] {
                let sid = doc.core.net.as_ref().unwrap().outbox_session_id();
                let op = doc
                    .state
                    .collab
                    .peer
                    .as_mut()
                    .unwrap()
                    .local_set_shared(0, 0, 5, &text("parked_op"));
                doc.state
                    .collab
                    .outbox
                    .enqueue_cells(doc.core.doc_uid, &sid, vec![op]);
                assert_eq!(doc.state.collab.outbox.pending_ops(), 1);
            } else {
                panic!("expected TabSlot::Parked at index 0");
            }
            guest.force_close_tab(0);
            let report = guest
                .doc
                .collab
                .last_exit_report
                .clone()
                .expect("CloseBackgroundTab must propagate SessionExitReport");
            assert_eq!(report.doc_uid, uid_a);
            assert_eq!(report.reason, SessionExitReason::CloseBackgroundTab);
            assert_eq!(report.outcome, DeliveryFlushOutcome::Delivered);
            assert_eq!(report.drained_outbox_ops, 1);
            wait_peer_all_replaced("CloseBackgroundTab", &mut host, rows, "exit_bg");
            assert_eq!(host.wb.sheet(0).value(0, 5), Value::Text("parked_op".into()));
        }

        // 3. LeaveRoom (Guest clicks leave_session while outbox has unsent chunks)
        {
            let env = TestEnv::new("m54-exit-leave-room");
            let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});
            run_large_replace_leaving_outbox_pending(&mut guest, &mut host, rows, "exit_leave");
            guest.leave_session();
            let report = guest
                .app
                .last_collab_exit
                .clone()
                .expect("LeaveRoom must record SessionExitReport");
            assert_eq!(report.reason, SessionExitReason::LeaveRoom);
            assert_eq!(report.outcome, DeliveryFlushOutcome::Delivered);
            assert_eq!(
                report.drained_outbox_ops,
                rows as usize - COLLAB_OUTBOX_FRAME_BUDGET
            );
            assert_eq!(guest.status, "已退出局域网协作会话");
            wait_peer_all_replaced("LeaveRoom", &mut host, rows, "exit_leave");
        }

        // 4. CloseWindow (Explicit CloseWindow exit report + direct Drop of SheetApp)
        {
            let env = TestEnv::new("m54-exit-close-window");
            let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});
            run_large_replace_leaving_outbox_pending(&mut host, &mut guest, rows, "exit_win");
            let report = host.exit_collab_session(SessionExitReason::CloseWindow);
            assert_eq!(report.reason, SessionExitReason::CloseWindow);
            assert_eq!(report.outcome, DeliveryFlushOutcome::Delivered);
            assert_eq!(
                report.drained_outbox_ops,
                rows as usize - COLLAB_OUTBOX_FRAME_BUDGET
            );
            wait_peer_all_replaced("CloseWindow", &mut guest, rows, "exit_win");
        }

        // 5. NavigateOrSwitchDoc (Guest navigates/opens another doc via detach_session_for_navigation)
        {
            let env = TestEnv::new("m54-exit-navigate-switch");
            let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});
            run_large_replace_leaving_outbox_pending(&mut guest, &mut host, rows, "exit_nav");
            guest.detach_session_for_navigation();
            let report = guest
                .app
                .last_collab_exit
                .clone()
                .expect("NavigateOrSwitchDoc must record SessionExitReport");
            assert_eq!(report.reason, SessionExitReason::NavigateOrSwitchDoc);
            assert_eq!(report.outcome, DeliveryFlushOutcome::Delivered);
            assert_eq!(
                report.drained_outbox_ops,
                rows as usize - COLLAB_OUTBOX_FRAME_BUDGET
            );
            wait_peer_all_replaced("NavigateOrSwitchDoc", &mut host, rows, "exit_nav");
        }
    }

    #[test]
    fn collab_outbox_exit_bounded_timeout_disconnected_and_rejected_outcomes() {
        // 1. NoSession on local workbook
        {
            let _env = TestEnv::new("m54-exit-no-session");
            let mut local = SheetApp::new_with_context(&egui::Context::default(), None);
            let report = local.exit_collab_session(SessionExitReason::LeaveRoom);
            assert_eq!(report.outcome, DeliveryFlushOutcome::NoSession);
            assert_eq!(report.reason, SessionExitReason::LeaveRoom);
        }

        // 2. Deterministic TimedOut under short bounded timeout (never silently claims Delivered)
        {
            let env = TestEnv::new("m54-exit-timed-out");
            let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});
            run_large_replace_leaving_outbox_pending(&mut guest, &mut host, 10_000, "timeout_val");
            guest
                .net
                .as_ref()
                .unwrap()
                .set_block_exit_flush_for_test(true);
            let report = guest.exit_collab_session_with_timeout(
                SessionExitReason::LeaveRoom,
                Duration::from_millis(50),
            );
            assert_eq!(report.reason, SessionExitReason::LeaveRoom);
            assert!(
                matches!(report.outcome, DeliveryFlushOutcome::TimedOut { remaining_ops } if remaining_ops >= 1),
                "expected TimedOut with remaining_ops >= 1, got {report:?}"
            );
            assert!(
                report.elapsed < Duration::from_secs(1),
                "bounded timeout must not hang: {:?}",
                report.elapsed
            );
            assert!(guest.status.contains("超时"), "status={}", guest.status);
            assert!(guest.net.is_none());
            assert!(guest.doc.collab.outbox.is_empty());
        }

        // 3. Deterministic Disconnected when room link dropped before exit
        {
            let env = TestEnv::new("m54-exit-disconnected");
            let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});
            host.leave_session();
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            while !guest.doc.collab.room_lost && std::time::Instant::now() < deadline {
                guest.poll_net();
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(guest.doc.collab.room_lost, "guest must observe host disconnect");
            guest.wb.sheets[0].set(0, 0, text("offline_unsent"));
            let _ = guest.enqueue_collab_cell_ops(&[(0, 0, 0)]);
            assert_eq!(guest.doc.collab.outbox.pending_ops(), 1);
            let report = guest.exit_collab_session(SessionExitReason::LeaveRoom);
            assert_eq!(report.outcome, DeliveryFlushOutcome::Disconnected);
            assert_eq!(report.remaining_outbox_ops, 1);
            assert!(guest.doc.collab.outbox.is_empty());
            assert!(guest.status.contains("断开"), "status={}", guest.status);
        }

        // 4. Deterministic Rejected when host rejects a lock-conflicting write during exit flush
        {
            let env = TestEnv::new("m54-exit-rejected");
            let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});
            host.sel = (1, 1);
            host.sel_end = (1, 1);
            host.begin_edit(Some("host_editing".into()));
            until(&mut host, &mut guest, |h, g| {
                h.editing.is_some() && g.lock_holder_on(0, 1, 1).is_some()
            });
            // Simulate an in-flight guest op colliding with host's held lock right before exit.
            guest.wb.sheets[0].set(1, 1, text("conflict_write"));
            let _ = guest.enqueue_collab_cell_ops(&[(0, 1, 1)]);
            let report = guest.exit_collab_session_with_timeout(
                SessionExitReason::LeaveRoom,
                Duration::from_secs(2),
            );
            assert_eq!(
                report.outcome,
                DeliveryFlushOutcome::Rejected,
                "lock rejection during exit flush must report Rejected, got {report:?}"
            );
            assert!(guest.status.contains("拒绝"), "status={}", guest.status);
        }
    }

    #[test]
    fn collab_outbox_cross_doc_and_session_isolation() {
        let env = TestEnv::new("m54-outbox-cross-doc-isolation");
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});
        host.workspace.has_open_workbook = true;
        let doc_a = host.doc_uid;
        let sid_a = host.net.as_ref().unwrap().outbox_session_id();

        let (op_stale_session, op_wrong_doc, op_valid) = {
            let peer = host.doc.collab.peer.as_mut().unwrap();
            let op1 = peer.local_set_shared(0, 0, 5, &text("LEAK_STALE_SESSION"));
            let op2 = peer.local_set_shared(0, 1, 5, &text("LEAK_WRONG_DOC"));
            let op3 = peer.local_set_shared(0, 2, 5, &text("VALID_DOC_A"));
            (op1, op2, op3)
        };
        host.doc
            .collab
            .outbox
            .enqueue_cells(doc_a, "host:999999:stale-room", vec![op_stale_session]);
        host.doc
            .collab
            .outbox
            .enqueue_cells(doc_a + 777, &sid_a, vec![op_wrong_doc]);
        host.doc
            .collab
            .outbox
            .enqueue_cells(doc_a, &sid_a, vec![op_valid]);

        let drained = host.drain_collab_outbox_frame();
        assert_eq!(drained.dropped_mismatched_chunks, 2);
        assert_eq!(drained.dropped_mismatched_ops, 2);
        assert_eq!(drained.dispatched_ops, 1);
        assert!(host.doc.collab.outbox.is_empty());

        until(&mut host, &mut guest, |_, g| {
            g.wb.sheet(0).value(2, 5) == Value::Text("VALID_DOC_A".into())
        });
        assert_eq!(
            guest.wb.sheet(0).value(0, 5),
            Value::Empty,
            "stale-session chunk must never leak to guest"
        );
        assert_eq!(
            guest.wb.sheet(0).value(1, 5),
            Value::Empty,
            "wrong-doc chunk must never leak to guest"
        );

        // Switching to a brand new tab Doc B must never inherit Doc A's outbox or session.
        host.open_in_new_tab(std::path::PathBuf::new());
        assert_ne!(host.doc_uid, doc_a);
        assert!(host.net.is_none());
        assert!(host.doc.collab.outbox.is_empty());
    }

    fn backdate_sidecar(path: &std::path::Path, secs: u64) {
        let past = std::time::SystemTime::now()
            .checked_sub(Duration::from_secs(secs))
            .unwrap_or(std::time::UNIX_EPOCH);
        let f = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        f.set_modified(past).unwrap();
    }

    #[test]
    fn async_host_start_takeover_and_cancellation_via_tick_session_monitor() {
        let env = TestEnv::new("async-host-start-and-cancel");
        env.sc("SC_HOST_ADDR", "127.0.0.1");
        let ctx = egui::Context::default();

        // 1. 面对超时死宿主占用卡，异步 start_host 必须立即返回（不阻塞 UI 线程 1.2s），随后通过 tick_session_monitor 完成开房
        {
            let file = env.path("async_start.xlsx");
            let mut wb = sheetcore::model::Workbook::new_blank();
            wb.sheets[0].set(0, 0, text("seed"));
            sheetcore::xlsx::save_atomic(&file, &wb).unwrap();

            let stale_beat = session_lock::now_secs().saturating_sub(session_lock::STALE_SECS + 30);
            session_lock::ensure_sidecar_dir(&file).unwrap();
            std::fs::write(
                session_lock::lock_path(&file),
                format!(
                    "version=2\nfile=async_start.xlsx\nhost=10.255.255.1:7878\nhosts=10.255.255.1:7878\nuser=死宿主\nmachine=DEAD\npid=1\nbeat={stale_beat}\nsession=dead-sess-1\nstarted_ms=100\n"
                ),
            )
            .unwrap();
            backdate_sidecar(&session_lock::lock_path(&file), session_lock::STALE_SECS + 30);
            std::fs::write(
                session_lock::elect_path(&file),
                format!("machine=DEAD\npid=1\nbeat={stale_beat}\nsession=dead-sess-1\n"),
            )
            .unwrap();
            backdate_sidecar(&session_lock::elect_path(&file), session_lock::STALE_SECS + 30);

            let mut app = SheetApp::new_with_context(&ctx, None);
            app.wb = sheetcore::xlsx::load(&file).unwrap();
            app.doc.collab.auto_share = false;
            // 首帧运行 tick_session_monitor 激活 UI 异步宿主预检上下文
            app.tick_session_monitor(&ctx);

            let t0 = std::time::Instant::now();
            app.start_host();
            let ui_dur = t0.elapsed();
            assert!(
                ui_dur < Duration::from_millis(300),
                "异步 start_host 不得在 UI 线程阻塞等待 TCP 超时，实际耗时 {ui_dur:?}"
            );
            assert!(
                app.doc.collab.pending_host_start.is_some(),
                "应已派发后台预检任务"
            );
            assert!(app.net.is_none(), "预检完成前尚未持有活跃 Net");

            let deadline = std::time::Instant::now() + Duration::from_secs(6);
            while !app.net.as_ref().is_some_and(|n| n.hosting)
                && std::time::Instant::now() < deadline
            {
                app.tick_session_monitor(&ctx);
                std::thread::sleep(Duration::from_millis(15));
            }
            assert!(
                app.net.as_ref().is_some_and(|n| n.hosting),
                "tick_session_monitor 应完成异步开房，status={}",
                app.status
            );
            assert!(app.doc.collab.pending_host_start.is_none());
            let my_sess = app.net.as_ref().unwrap().session_id.clone();
            session_lock::flush_io_queue();
            assert_eq!(session_lock::read(&file).unwrap().session, my_sess);
            app.leave_session();
        }

        // 2. 异步 promote_to_host 接任死宿主并通过 tick_session_monitor 收口
        {
            let file = env.path("async_promote.xlsx");
            let mut wb = sheetcore::model::Workbook::new_blank();
            wb.sheets[0].set(0, 0, text("promote"));
            sheetcore::xlsx::save_atomic(&file, &wb).unwrap();

            // 绑定并立刻释放一个本地端口，确保 ConnectionRefused -> Dead
            let dead_port = {
                let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                l.local_addr().unwrap().port()
            };
            let dead_addr = format!("127.0.0.1:{dead_port}");
            session_lock::write_session_full(
                &file,
                &dead_addr,
                std::slice::from_ref(&dead_addr),
                "旧宿主",
                "dead-host-2",
                1000,
                "pw",
                Some(2),
            )
            .unwrap();
            assert!(session_lock::claim_election_for(&file, "dead-host-2"));

            let mut promoter = SheetApp::new_with_context(&ctx, None);
            promoter.wb = sheetcore::xlsx::load(&file).unwrap();
            promoter.doc.collab.auto_share = false;
            promoter.doc.collab.room_password = "pw".into();
            promoter.dialogs.collab_chart_app.join_addr = dead_addr;
            promoter.tick_session_monitor(&ctx);

            promoter.promote_to_host();
            assert!(promoter.doc.collab.pending_host_start.is_some());

            let deadline = std::time::Instant::now() + Duration::from_secs(6);
            while !promoter.net.as_ref().is_some_and(|n| n.hosting)
                && std::time::Instant::now() < deadline
            {
                promoter.tick_session_monitor(&ctx);
                std::thread::sleep(Duration::from_millis(15));
            }
            assert!(
                promoter.net.as_ref().is_some_and(|n| n.hosting),
                "异步 promote_to_host 应完成接任，status={}",
                promoter.status
            );
            assert!(
                promoter.status.contains("已接任主持人"),
                "接任后应更新接任状态文案，实际：{}",
                promoter.status
            );
            promoter.leave_session();
        }

        // 3. 中途变更 wb_epoch / doc_uid / 切标签停放时必须取消并立即释放已抢得的 .elect，绝不留僵尸锁
        for mode in ["wb_epoch", "doc_uid", "park_tab"] {
            let file = env.path(&format!("async_cancel_{mode}.xlsx"));
            let wb = sheetcore::model::Workbook::new_blank();
            sheetcore::xlsx::save_atomic(&file, &wb).unwrap();

            let mut app = SheetApp::new_with_context(&ctx, None);
            app.workspace.has_open_workbook = true;
            app.wb = sheetcore::xlsx::load(&file).unwrap();
            app.doc.collab.auto_share = false;
            app.tick_session_monitor(&ctx);

            app.start_host();
            assert!(app.doc.collab.pending_host_start.is_some());

            // 等后台预检写下 .elect 并把 ReadyToHost 放进通道（此时尚未调用 tick_session_monitor 消费）
            let wait_elect = std::time::Instant::now() + Duration::from_secs(4);
            while !session_lock::elect_path(&file).exists()
                && std::time::Instant::now() < wait_elect
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(
                session_lock::elect_path(&file).exists(),
                "mode={mode}: 后台预检应已先落盘 .elect"
            );

            match mode {
                "wb_epoch" => {
                    app.workspace.wb_epoch = app.workspace.wb_epoch.wrapping_add(1);
                    app.tick_session_monitor(&ctx);
                }
                "doc_uid" => {
                    app.doc_uid = app.doc_uid.wrapping_add(1);
                    app.tick_session_monitor(&ctx);
                }
                "park_tab" => {
                    app.open_in_new_tab(PathBuf::new());
                }
                _ => unreachable!(),
            }

            // 等待工作线程收尾（防止 tx.send 在取消瞬间竞态），确认 .elect 已被干净释放且未开房
            let release_deadline = std::time::Instant::now() + Duration::from_secs(3);
            while session_lock::elect_path(&file).exists()
                && std::time::Instant::now() < release_deadline
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(
                !session_lock::elect_path(&file).exists(),
                "mode={mode}: 取消/切换文档后必须立即释放已抢得的 .elect"
            );
            assert!(
                app.net.is_none(),
                "mode={mode}: 被取消的异步开房绝不能继续绑定 Net"
            );
            assert!(app.doc.collab.pending_host_start.is_none());
        }
    }

    #[test]
    fn member_popover_does_not_perform_per_frame_session_lock_read() {
        let env = TestEnv::new("member-popover-cached-lock-read");
        let ctx = egui::Context::default();
        let file = env.path("popover_cache.xlsx");
        let wb = sheetcore::model::Workbook::new_blank();
        sheetcore::xlsx::save_atomic(&file, &wb).unwrap();

        session_lock::write_session_full(
            &file,
            "10.0.0.55:7878",
            &["10.0.0.55:7878".into()],
            "HostA",
            "sess-pop-1",
            1000,
            "pw",
            Some(2),
        )
        .unwrap();
        session_lock::clear_read_cache_for_test(&file);

        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb = sheetcore::xlsx::load(&file).unwrap();
        app.dialogs.collab_chart_app.members_open = true;
        // Guest Net with empty addr reproduces the exact `main.rs:6131` fallback path.
        let (mut guest_net, _port) = net::host_for_test(2, "Guest", "pop", "pw");
        guest_net.hosting = false;
        guest_net.addr.clear();
        app.net = Some(guest_net);

        // 50 consecutive UI-frame queries must NOT block on UI-thread disk read and must
        // coalesce into at most 1 background refresh within TTL.
        for _ in 0..50 {
            let _ = app.active_share_addr_and_secret_with_ctx(Some(&ctx));
        }
        session_lock::flush_io_queue();
        assert_eq!(
            session_lock::read_cache_disk_reads_for_path_for_test(&file),
            1,
            "50 popover frames within TTL must trigger exactly 1 background session_lock::read"
        );

        // Next 50 frames serve directly from cache with 0 additional disk reads.
        for _ in 0..50 {
            let (addr, _) = app.active_share_addr_and_secret_with_ctx(Some(&ctx));
            assert_eq!(addr.as_deref(), Some("10.0.0.55:7878"));
        }
        session_lock::flush_io_queue();
        assert_eq!(
            session_lock::read_cache_disk_reads_for_path_for_test(&file),
            1,
            "fresh cache hits must trigger zero extra disk reads"
        );

        // Explicit invalidation (e.g., on room state transition) refreshes on next read.
        session_lock::write_session_full(
            &file,
            "10.0.0.99:7890",
            &["10.0.0.99:7890".into()],
            "HostB",
            "sess-pop-2",
            2000,
            "pw",
            Some(3),
        )
        .unwrap();
        session_lock::invalidate_read_cache(&file);
        assert_eq!(app.active_share_addr_and_secret_with_ctx(Some(&ctx)).0, None);
        session_lock::flush_io_queue();
        assert_eq!(
            session_lock::read_cache_disk_reads_for_path_for_test(&file),
            2,
            "invalidation must allow exactly 1 fresh background read"
        );
        assert_eq!(
            app.active_share_addr_and_secret_with_ctx(Some(&ctx)).0.as_deref(),
            Some("10.0.0.99:7890")
        );

        // Async ToggleDirShare offloads `set_dir_marked_shared` to background worker and applies via poll.
        app.net = None;
        session_lock::enqueue_set_dir_marked_shared(app.doc_uid, file.clone(), true, Some(ctx.clone()));
        session_lock::flush_io_queue();
        assert!(session_lock::is_dir_marked_shared(&file));
        app.poll_pending_dir_share_results();
        assert!(app.doc.collab.auto_share);
        assert!(app.status.contains("已标记为协作目录"), "status={}", app.status);
        app.leave_session();
    }

    #[test]
    fn new_net_sessions_bind_wake_ctx_immediately_on_host_join_lock_and_join_room() {
        let env = TestEnv::new("net-immediate-wake-ctx");
        let file = env.path("shared.xlsx");
        let wb = Workbook::new_blank();
        sheetcore::xlsx::save_atomic(&file, &wb).unwrap();

        fn wait_flag(timeout: std::time::Duration, mut pred: impl FnMut() -> bool) -> bool {
            let dl = std::time::Instant::now() + timeout;
            while std::time::Instant::now() < dl {
                if pred() {
                    return true;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            pred()
        }

        let host_wakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let host_wakes_cb = Arc::clone(&host_wakes);
        let host_ctx = egui::Context::default();
        host_ctx.set_request_repaint_callback(move |_| {
            host_wakes_cb.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        });

        // 1. start_host_with_options：创建 Host Net 后必须立刻绑定 wake_ctx（无需等到下一帧 Phase 1）
        let mut host = SheetApp::new_with_context(&host_ctx, None);
        host.workspace.show_start = false;
        host.workspace.has_open_workbook = true;
        host.wb.path = Some(file.clone());
        host.doc.collab.host_start_wake_ctx = Some(host_ctx.clone());
        host.start_host_with_options(None, false);
        assert!(
            wait_flag(std::time::Duration::from_secs(5), || {
                host.poll_pending_host_start(Some(&host_ctx));
                host.net.is_some()
            }),
            "host 应完成预检并创建 Net"
        );
        assert!(
            host.net.as_ref().is_some_and(|n| n.has_wake_ctx()),
            "start_host_with_options 创建的 Host Net 必须立即绑定 wake_ctx"
        );
        session_lock::flush_io_queue();
        let mut lock_info = session_lock::read(&file).expect("host 应写出占用卡");
        let port = host.net.as_ref().unwrap().port;
        lock_info.host = format!("127.0.0.1:{port}");
        lock_info.hosts = vec![lock_info.host.clone()];

        // 2. join_lock：创建 Guest Net 后必须立即绑定 wake_ctx，并在首包 Welcome 到达时主动唤醒 UI
        let g1_wakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let g1_wakes_cb = Arc::clone(&g1_wakes);
        let g1_ctx = egui::Context::default();
        g1_ctx.set_request_repaint_callback(move |_| {
            g1_wakes_cb.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        });
        let mut g1 = SheetApp::new_with_context(&g1_ctx, None);
        g1.workspace.show_start = false;
        g1.workspace.has_open_workbook = true;
        g1.wb.path = Some(file.clone());
        g1.doc.collab.host_start_wake_ctx = Some(g1_ctx.clone());
        g1.join_lock(&lock_info);
        assert!(
            g1.net.as_ref().is_some_and(|n| n.has_wake_ctx()),
            "join_lock 创建的 Guest Net 必须立即绑定 wake_ctx"
        );
        assert!(
            wait_flag(std::time::Duration::from_secs(5), || {
                g1_wakes.load(std::sync::atomic::Ordering::Acquire) > 0
            }),
            "join_lock 后无需任何 Phase 6 轮询即可被到达事件主动唤醒"
        );

        // 3. join_shared_in_new_tab（跨越 open_in_new_tab）：仍须立刻绑定 wake_ctx 并主动唤醒
        let g2_wakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let g2_wakes_cb = Arc::clone(&g2_wakes);
        let g2_ctx = egui::Context::default();
        g2_ctx.set_request_repaint_callback(move |_| {
            g2_wakes_cb.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        });
        let mut g2 = SheetApp::new_with_context(&g2_ctx, None);
        g2.workspace.show_start = false;
        g2.workspace.has_open_workbook = true;
        g2.wb.sheets[0].set(0, 0, text("existing-local-doc"));
        g2.doc.collab.host_start_wake_ctx = Some(g2_ctx.clone());
        let invite = host
            .net
            .as_ref()
            .map(|n| format!("cellan://127.0.0.1:{}#{}", n.port, n.share_secret))
            .unwrap();
        g2.dialogs.collab_chart_app.join_addr = invite;
        g2.join_shared_in_new_tab();
        assert_eq!(g2.workspace.tabs.len(), 2, "已有本地内容时应在新标签加入");
        assert!(
            g2.net.as_ref().is_some_and(|n| n.has_wake_ctx()),
            "join_shared_in_new_tab 新建标签后的 Guest Net 也必须立即绑定 wake_ctx"
        );
        assert!(
            wait_flag(std::time::Duration::from_secs(5), || {
                g2_wakes.load(std::sync::atomic::Ordering::Acquire) > 0
            }),
            "join_shared_in_new_tab 新建标签后应被首包到达主动唤醒"
        );
        assert!(
            wait_flag(std::time::Duration::from_secs(5), || {
                host_wakes.load(std::sync::atomic::Ordering::Acquire) > 0
            }),
            "访客加入时 Host Net 应立即通过 wake_ctx 唤醒 UI"
        );

        g2.leave_session();
        g1.leave_session();
        host.leave_session();
    }

    #[test]
    fn f06_phase1_or_phase2_commit_shares_single_frame_budget_no_double_drain() {
        let _env = TestEnv::new("f06-no-double-drain");
        let ctx = egui::Context::default();
        let mut host = SheetApp::new_with_context(&ctx, None);
        host.workspace.show_start = false;
        host.workspace.has_open_workbook = true;
        let (host_net, _port) = net::host_for_test(1, "Host", "f06-frame", "pw-f06");
        host.doc.collab.peer = Some(Peer::new(1));
        host.net = Some(host_net);

        let total = COLLAB_OUTBOX_FRAME_BUDGET * 2 + 512;
        let session_id = host.net.as_ref().unwrap().outbox_session_id();
        let ops: Vec<_> = (0..total as u32)
            .map(|r| {
                host.doc
                    .collab
                    .peer
                    .as_mut()
                    .unwrap()
                    .local_set_shared(0, r, 0, &text(&format!("r{r}")))
            })
            .collect();

        // Simulate a UI frame starting in `run_frame`, followed by a phase 1/2 commit
        // calling `drain_committed_outbox`, then `drain_collab_outbox_frame` at main.rs:16121.
        host.doc.collab.outbox.begin_frame_window();
        host.doc
            .collab
            .outbox
            .enqueue_cells(host.doc_uid, &session_id, ops);
        host.drain_committed_outbox();
        assert_eq!(
            host.doc.collab.outbox.pending_ops(),
            total - COLLAB_OUTBOX_FRAME_BUDGET,
            "phase 1/2 commit should drain at most one frame budget"
        );
        let same_frame = host.drain_collab_outbox_frame();
        assert_eq!(
            same_frame.dispatched_ops, 0,
            "same-frame phase-2 drain must NOT double-drain another 8,192 ops"
        );
        assert_eq!(
            host.doc.collab.outbox.pending_ops(),
            total - COLLAB_OUTBOX_FRAME_BUDGET
        );

        // Next frame starts a fresh window and drains the next 8,192 ops.
        host.doc.collab.outbox.begin_frame_window();
        let next_frame = host.drain_collab_outbox_frame();
        assert_eq!(next_frame.dispatched_ops, COLLAB_OUTBOX_FRAME_BUDGET);
        assert_eq!(host.doc.collab.outbox.pending_ops(), 512);

        // Verify the production time budget is in the 2-4 ms range and that a zero-budget
        // override stops after the first chunk with `stopped_by_deadline` (not transport error).
        assert!(
            (Duration::from_millis(2)..=Duration::from_millis(4))
                .contains(&crate::collab_outbox::COLLAB_OUTBOX_FRAME_TIME_BUDGET)
        );
        struct ResetBudget;
        impl Drop for ResetBudget {
            fn drop(&mut self) {
                crate::collab_outbox::set_frame_time_budget_for_test(None);
            }
        }
        let _reset = ResetBudget;
        crate::collab_outbox::set_frame_time_budget_for_test(Some(Duration::ZERO));
        let more: Vec<_> = (0..(sheetcore::sync::LIVE_OP_BATCH * 3) as u32)
            .map(|r| {
                host.doc
                    .collab
                    .peer
                    .as_mut()
                    .unwrap()
                    .local_set_shared(0, r, 1, &text(&format!("t{r}")))
            })
            .collect();
        host.doc.collab.outbox.clear();
        host.doc
            .collab
            .outbox
            .enqueue_cells(host.doc_uid, &session_id, more);
        host.doc.collab.outbox.begin_frame_window();
        let timed = host.drain_collab_outbox_frame();
        assert_eq!(timed.dispatched_chunks, 1);
        assert!(timed.stopped_by_deadline);
        assert!(!timed.stopped_by_transport);
        assert_eq!(
            host.doc.collab.outbox.pending_ops(),
            sheetcore::sync::LIVE_OP_BATCH * 2
        );

        host.leave_session();
    }

    #[test]
    fn f12_rejoin_replays_large_offline_styles_in_4096_chunks_and_converges() {
        let env = TestEnv::new("f12-rejoin-style-chunks");
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});
        let count = sheetcore::sync::STYLE_PALETTE_CHUNK_ITEMS + 256;
        let base_style = guest.wb.styles.get(guest.wb.sheet(0).style_of(0, 5)).clone();
        let mut styled = base_style.clone();
        styled.italic = !base_style.italic;
        let items: Vec<_> = (0..count as u32)
            .map(|r| (r, 5u32, base_style.clone(), styled.clone()))
            .collect();
        let coord = guest.current_outbox_coord();
        guest
            .doc
            .collab
            .rejoin_style_outbox
            .push(crate::cell_shift::RejoinStyleEntry {
                doc_uid: guest.doc_uid,
                coord,
                sheet: 0,
                items,
            });
        // Replay offline styles onto the live session: F12 chunks them at 4,096 items each.
        guest.replay_rejoin_outbox();
        until(&mut host, &mut guest, |h, _| {
            let sh = h.wb.sheet(0);
            h.wb.styles.get(sh.style_of(0, 5)).italic == styled.italic
                && h.wb.styles.get(sh.style_of(count as u32 - 1, 5)).italic == styled.italic
        });
        for r in [0u32, 4095, 4096, count as u32 - 1] {
            assert_eq!(
                host.wb.styles.get(host.wb.sheet(0).style_of(r, 5)).italic,
                styled.italic,
                "row {r} style must converge on host after chunked rejoin replay"
            );
        }
        guest.leave_session();
        host.leave_session();
    }

    #[test]
    fn f32_outbox_overflow_transitions_explicitly_to_offline_local_mode_without_losing_edits() {
        struct ResetLimits;
        impl Drop for ResetLimits {
            fn drop(&mut self) {
                crate::collab_outbox::set_outbox_capacity_limits_for_test(None);
            }
        }
        let _reset = ResetLimits;
        crate::collab_outbox::set_outbox_capacity_limits_for_test(Some((4, 8)));

        let _env = TestEnv::new("f32-outbox-offline-fallback");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        let (host_net, _port) = net::host_for_test(1, "Host", "f32-doc", "pw-f32");
        let session_id = host_net.outbox_session_id();
        app.doc.collab.peer = Some(Peer::new(1));
        app.net = Some(host_net);
        app.doc.collab.room_lost = true; // simulate stalled/offline backlog

        // 1. Repeated edits to the same 2 cells stay below max_ops via compaction.
        let mut dup_ops = Vec::new();
        for i in 0..10u32 {
            app.wb.sheets[0].set(i % 2, 0, text(&format!("v{i}")));
            dup_ops.push(
                app.doc
                    .collab
                    .peer
                    .as_mut()
                    .unwrap()
                    .local_set_shared(0, i % 2, 0, &text(&format!("v{i}"))),
            );
        }
        app.doc
            .collab
            .outbox
            .enqueue_cells(app.doc_uid, &session_id, dup_ops);
        assert!(
            !app.enforce_collab_outbox_capacity(),
            "compacting duplicate coords to 2 ops must stay connected"
        );
        assert!(app.net.is_some());
        assert_eq!(app.doc.collab.outbox.pending_ops(), 2);

        // 2. Distinct edits exceeding max_ops=8 must NOT silently drop chunks: explicitly
        //    switch to local offline mode with status notice while preserving local edits.
        let mut distinct_ops = Vec::new();
        for r in 2..14u32 {
            app.wb.sheets[0].set(r, 0, text(&format!("keep-{r}")));
            distinct_ops.push(
                app.doc
                    .collab
                    .peer
                    .as_mut()
                    .unwrap()
                    .local_set_shared(0, r, 0, &text(&format!("keep-{r}"))),
            );
        }
        app.doc
            .collab
            .outbox
            .enqueue_cells(app.doc_uid, &session_id, distinct_ops);
        assert!(
            app.enforce_collab_outbox_capacity(),
            "distinct pending ops > max_ops must transition explicitly to offline local mode"
        );
        assert!(app.net.is_none());
        assert!(!app.doc.collab.room_lost);
        assert!(app.doc.collab.outbox.is_empty());
        assert!(
            app.status.contains("本地离线编辑模式"),
            "unexpected status: {}",
            app.status
        );
        for r in 2..14u32 {
            assert_eq!(
                app.wb.sheet(0).value(r, 0),
                Value::Text(format!("keep-{r}").into()),
                "local edit at row {r} must remain intact after offline fallback"
            );
        }
    }

    #[test]
    fn h3_guest_failover_reconnects_when_same_session_host_changes_ip() {
        let env = TestEnv::new("h3-same-session-host-ip-change");
        env.sc("SC_HOST_ADDR", "127.0.0.1");
        let ctx = egui::Context::default();
        let file = env.path("ip_failover.xlsx");
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, text("initial"));
        sheetcore::xlsx::save_atomic(&file, &wb).unwrap();

        let same_sess = "sess-h3-same-host".to_string();
        let secret = session_lock::new_room_secret().unwrap();
        let l1 = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr1 = l1.local_addr().unwrap().to_string();
        let host1 = net::host_on_with_session(
            l1,
            1,
            "HostA".into(),
            "ip_failover.xlsx".into(),
            secret.clone(),
            same_sess.clone(),
            session_lock::now_ms(),
        )
        .unwrap();
        let mut p1 = Peer::new(1);
        p1.seed_workbook(&wb);
        host1.seed_snapshot(
            &p1,
            &wb,
            Cursor {
                sheet: 0,
                site: 1,
                name: "HostA".into(),
                color: 1,
                row: 0,
                col: 0,
                end_row: None,
                end_col: None,
            },
        );
        assert!(session_lock::claim_election_for(&file, &same_sess));
        session_lock::write_session_full(
            &file,
            &addr1,
            std::slice::from_ref(&addr1),
            "HostA",
            &same_sess,
            1000,
            &secret,
            Some(1),
        )
        .unwrap();

        let mut guest = SheetApp::new_with_context(&ctx, None);
        guest.workspace.show_start = false;
        guest.workspace.has_open_workbook = true;
        guest.wb = sheetcore::xlsx::load(&file).unwrap();
        guest.doc.collab.auto_share = true;
        let card1 = session_lock::read(&file).unwrap();
        guest.join_lock(&card1);

        let dl1 = std::time::Instant::now() + Duration::from_secs(6);
        while !(guest.doc.collab.joined_doc && !guest.doc.collab.in_snapshot)
            && std::time::Instant::now() < dl1
        {
            guest.poll_net();
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(guest.doc.collab.joined_doc, "guest must join initial host address");
        assert_eq!(guest.net.as_ref().unwrap().addr, addr1);

        // Simulate Host changing LAN IP while keeping the exact same `session_id`:
        // old listener stops -> guest enters `room_lost`; new listener starts on `addr2` and updates `.lock`.
        host1.shutdown();
        drop(host1);
        let dl_lost = std::time::Instant::now() + Duration::from_secs(6);
        while !guest.doc.collab.room_lost && std::time::Instant::now() < dl_lost {
            guest.poll_net();
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(guest.doc.collab.room_lost, "guest must enter room_lost when old IP drops");

        let mut wb2 = Workbook::new_blank();
        wb2.sheets[0].set(0, 0, text("after-ip-change"));
        let l2 = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr2 = l2.local_addr().unwrap().to_string();
        assert_ne!(addr1, addr2);
        let host2 = net::host_on_with_session(
            l2,
            1,
            "HostA".into(),
            "ip_failover.xlsx".into(),
            secret.clone(),
            same_sess.clone(),
            1000,
        )
        .unwrap();
        let mut p2 = Peer::new(1);
        p2.seed_workbook(&wb2);
        host2.seed_snapshot(
            &p2,
            &wb2,
            Cursor {
                sheet: 0,
                site: 1,
                name: "HostA".into(),
                color: 1,
                row: 0,
                col: 0,
                end_row: None,
                end_col: None,
            },
        );
        session_lock::write_session_full(
            &file,
            &addr2,
            std::slice::from_ref(&addr2),
            "HostA",
            &same_sess,
            1000,
            &secret,
            Some(1),
        )
        .unwrap();

        let dl2 = std::time::Instant::now() + Duration::from_secs(8);
        while std::time::Instant::now() < dl2 {
            guest.tick_session_monitor(&ctx);
            guest.poll_net();
            if guest.doc.collab.joined_doc
                && !guest.doc.collab.room_lost
                && guest.net.as_ref().is_some_and(|n| n.addr == addr2)
                && guest.wb.sheet(0).value(0, 0) == Value::Text("after-ip-change".into())
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            guest.doc.collab.joined_doc && !guest.doc.collab.room_lost,
            "guest must reconnect to same-session host on its new IP"
        );
        assert_eq!(guest.net.as_ref().unwrap().addr, addr2);
        assert_eq!(
            guest.wb.sheet(0).value(0, 0),
            Value::Text("after-ip-change".into())
        );
        guest.leave_session();
        host2.shutdown();
        session_lock::withdraw_host_session(&file, &same_sess);
    }

    #[test]
    fn h4_auto_join_does_not_defer_to_reused_port_with_skewed_or_fresh_card() {
        let env = TestEnv::new("h4-auto-join-reused-port");
        let file = env.path("auto_join_skew.xlsx");
        let wb = Workbook::new_blank();
        sheetcore::xlsx::save_atomic(&file, &wb).unwrap();

        // Another room answers on the reused port with a different room_tag (RAII-stopped on drop).
        let greeting = serde_json::to_string(&sheetcore::sync::Msg::ChallengeSalt {
            nonce: 1,
            salt: sheetcore::wire::b64_encode(&[1; 16]),
            room_salt: sheetcore::wire::b64_encode(&[2; 16]),
            protocol_gen: sheetcore::sync::PROTOCOL_GEN_CURRENT,
            min_protocol_gen: sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
            room_tag: session_lock::room_tag("sess-unrelated-room"),
        })
        .unwrap();
        let mock_room = session_lock::test_mock_room::MockRoomListener::start(greeting);
        let reused_sock = mock_room.socket_addr();
        let addr = mock_room.addr_string();
        let mock_exited = mock_room.exited_flag();

        session_lock::ensure_sidecar_dir(&file).unwrap();
        let card_path = session_lock::lock_path(&file);
        for beat in [session_lock::now_secs() + 3600, session_lock::now_secs()] {
            std::fs::write(
                &card_path,
                format!(
                    "version=2\nfile=auto_join_skew.xlsx\nhost={addr}\nhosts={addr}\nuser=OldHost\nmachine=PC-OLD\npid=11\nbeat={beat}\nsession=sess-dead-old\nstarted_ms=1000\nproto_gen={}\nmin_proto_gen={}\n",
                    sheetcore::sync::PROTOCOL_GEN_CURRENT,
                    sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
                ),
            )
            .unwrap();
            std::fs::OpenOptions::new()
                .write(true)
                .open(&card_path)
                .unwrap()
                .set_modified(
                    std::time::SystemTime::now()
                        - Duration::from_secs(session_lock::STALE_SECS + 60),
                )
                .unwrap();

            let outcome = elect_host(
                HostStartPreflightRequest {
                    path: Some(file.clone()),
                    kind: HostStartKind::AutoJoin,
                    my_host_session: None,
                    takeover_from: None,
                    auto_share_forced: true,
                    my_name: "Guest".into(),
                    verify_digest: None,
                },
                &AtomicBool::new(false),
            );
            assert!(
                matches!(outcome, HostStartPreflightOutcome::ReadyToHost { .. }),
                "beat={beat}: AutoJoin must verify CardIdentity and take over aged dead card instead of deferring to another room on reused port"
            );
            outcome.release_election_now();
        }
        drop(mock_room);
        assert!(
            mock_exited.load(std::sync::atomic::Ordering::Acquire),
            "mock room listener thread must exit cleanly on drop"
        );
        assert!(
            std::net::TcpStream::connect_timeout(
                &reused_sock,
                Duration::from_millis(200),
            )
            .is_err(),
            "mock room listener port must be released on drop"
        );
    }

    #[test]
    fn l1_parked_tab_with_host_resume_auto_resumes_when_share_recovers() {
        let env = TestEnv::new("l1-parked-host-resume");
        env.sc("SC_HOST_ADDR", "127.0.0.1");
        env.sc("SC_AUTO_SHARE", "1");
        let ctx = egui::Context::default();
        let file = env.path("parked_resume.xlsx");
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, text("v1"));
        sheetcore::xlsx::save_atomic(&file, &wb).unwrap();

        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.wb = sheetcore::xlsx::load(&file).unwrap();
        app.doc.collab.auto_share = true;
        let tab0_uid = app.doc_uid;
        app.start_host_auto(&file);
        assert!(app.net.as_ref().is_some_and(|n| n.hosting));

        // Open a second tab so Tab 0 becomes Parked while hosting.
        app.open_in_new_tab(PathBuf::new());
        let parked_doc = app
            .workspace
            .tabs
            .iter_mut()
            .find_map(|t| match t {
                TabSlot::Parked(d) if d.core.doc_uid == tab0_uid => Some(d),
                _ => None,
            })
            .expect("Tab 0 must be parked");
        assert!(parked_doc.core.net.as_ref().is_some_and(|n| n.hosting));

        // Simulate host lease loss while Tab 0 is parked.
        SheetApp::demote_parked_lost_lease_host(parked_doc, "share-offline");
        session_lock::flush_io_queue_bounded_for_path(&file);
        assert!(parked_doc.core.net.is_none());
        assert!(parked_doc.state.collab.host_resume.is_some());
        assert!(crate::collab_session::parked_tab_needs_failover_monitor(
            parked_doc
        ));

        // Drive SessionMonitor WITHOUT switching back to Tab 0: parked tab must auto-resume hosting!
        let dl = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < dl {
            app.tick_session_monitor(&ctx);
            let resumed = app.workspace.tabs.iter().any(|t| match t {
                TabSlot::Parked(d) if d.core.doc_uid == tab0_uid => {
                    d.core.net.as_ref().is_some_and(|n| n.hosting)
                        && d.state.collab.host_resume.is_none()
                }
                _ => false,
            });
            if resumed {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let parked_after = app
            .workspace
            .tabs
            .iter()
            .find_map(|t| match t {
                TabSlot::Parked(d) if d.core.doc_uid == tab0_uid => Some(d),
                _ => None,
            })
            .expect("Tab 0 parked");
        assert!(
            parked_after.core.net.as_ref().is_some_and(|n| n.hosting),
            "parked tab must automatically resume hosting when share recovers with unchanged file"
        );
        assert!(parked_after.state.collab.host_resume.is_none());

        // Cleanup: demote again, mutate disk file, and verify parked tab refuses to resume.
        let parked_mut = app
            .workspace
            .tabs
            .iter_mut()
            .find_map(|t| match t {
                TabSlot::Parked(d) if d.core.doc_uid == tab0_uid => Some(d),
                _ => None,
            })
            .unwrap();
        SheetApp::demote_parked_lost_lease_host(parked_mut, "share-offline-2");
        session_lock::flush_io_queue_bounded_for_path(&file);

        let mut wb_changed = Workbook::new_blank();
        wb_changed.sheets[0].set(0, 0, text("external-v2"));
        sheetcore::xlsx::save_atomic(&file, &wb_changed).unwrap();

        let dl2 = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < dl2 {
            app.tick_session_monitor(&ctx);
            let refused = app.workspace.tabs.iter().any(|t| match t {
                TabSlot::Parked(d) if d.core.doc_uid == tab0_uid => d
                    .state
                    .collab
                    .host_resume
                    .as_ref()
                    .is_some_and(|r| r.disk_changed),
                _ => false,
            });
            if refused {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let parked_final = app
            .workspace
            .tabs
            .iter()
            .find_map(|t| match t {
                TabSlot::Parked(d) if d.core.doc_uid == tab0_uid => Some(d),
                _ => None,
            })
            .unwrap();
        assert!(
            parked_final
                .state
                .collab
                .host_resume
                .as_ref()
                .is_some_and(|r| r.disk_changed)
        );
        assert!(parked_final.core.net.is_none());
    }

    #[test]
    fn l2_guest_rejoin_backoff_does_not_show_spurious_dirty_blocked_notice() {
        let env = TestEnv::new("l2-guest-rejoin-backoff-notice");
        let ctx = egui::Context::default();
        let file = env.path("rejoin_backoff.xlsx");
        let wb = Workbook::new_blank();
        sheetcore::xlsx::save_atomic(&file, &wb).unwrap();

        let mut guest = SheetApp::new_with_context(&ctx, None);
        guest.workspace.show_start = false;
        guest.workspace.has_open_workbook = true;
        guest.wb = sheetcore::xlsx::load(&file).unwrap();
        guest.wb.dirty = true;
        guest.doc.collab.shared_client_source = Some((guest.doc_uid, file.clone()));
        guest.doc.collab.shift_intro.room_id = "orig-room".into();

        let card = session_lock::LockInfo {
            legacy_path: false,
            file: "rejoin_backoff.xlsx".into(),
            host: "127.0.0.1:7878".into(),
            hosts: vec!["127.0.0.1:7878".into()],
            user: "Successor".into(),
            machine: "PC-SUCC".into(),
            pid: 55,
            beat: session_lock::now_secs(),
            session: "succ-room".into(),
            started_ms: 2000,
            secret: "sec".into(),
            peer_count: Some(2),
            protocol_gen: Some(sheetcore::sync::PROTOCOL_GEN_CURRENT),
            min_protocol_gen: Some(sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED),
        };
        guest.doc.collab.guest_rejoin = Some(Box::new(crate::doc_session::GuestRejoin {
            room_id: "orig-room".into(),
            takeover: Default::default(),
            confirmed: guest.wb.sheets.clone(),
            confirmed_settings: sheetcore::cell_shift_patch::TakeoverSettings::capture(&guest.wb),
            card: (card.session.clone(), card.join_spec()),
            failures: 1,
            retrying: true,
            next_try: std::time::Instant::now() + Duration::from_secs(30),
        }));
        assert!(guest.can_retry_guest_rejoin(&card));
        assert!(!guest.guest_rejoin_due(&card));

        // During active guest_rejoin backoff, join_lock must silently defer without showing
        // the spurious `collab_join_blocked_dirty` notice banner.
        guest.join_lock(&card);
        assert!(
            guest.doc.load.notice.is_none(),
            "active guest_rejoin backoff must NOT show dirty auto-join refusal banner: {:?}",
            guest.doc.load.notice.as_ref().map(|n| (&n.tag, &n.title))
        );
        assert!(guest.doc.collab.foreign_host_block.is_none());

        // Without guest_rejoin (genuinely independent dirty edits), the banner MUST still appear.
        guest.doc.collab.guest_rejoin = None;
        guest.join_lock(&card);
        assert_eq!(
            guest.doc.load.notice.as_ref().and_then(|n| n.tag),
            Some("collab_join_blocked_dirty"),
            "independent dirty workbook must still show dirty auto-join refusal banner"
        );
    }
}

#[cfg(test)]
#[test]
fn ordinary_join_waiting_for_a_probe_never_installs_into_a_rejected_tab() {
    use sheetcore::{
        Cell, Value, Workbook,
        dv::{DataValidation, DvKind, DvStyle},
        xlsx,
    };
    let env = crate::test_env::TestEnv::new("ordinary-join-tab");
    env.sc("SC_AUTO_SHARE", "0");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let create = |file: &std::path::Path, shared: bool, warning: bool| {
        let mut wb = Workbook::new_blank();
        let num = |x| Cell {
            value: Value::Number(x),
            formula: None,
        };
        wb.sheet_mut(0)
            .set(0, 0, num(if shared { 100. } else { 222. }));
        if shared {
            wb.sheet_mut(0).set(0, 1, num(777.));
        } else {
            wb.sheet_mut(0).dv.push(DataValidation {
                ranges: vec![(0, 1, 0, 1)],
                kind: DvKind::Whole,
                f1: "1".into(),
                f2: "10".into(),
                error_style: if warning {
                    DvStyle::Warning
                } else {
                    DvStyle::Stop
                },
                show_error: true,
                ..Default::default()
            });
        }
        xlsx::save_atomic(file, &wb).unwrap();
        let mut a = SheetApp::new_with_context(&egui::Context::default(), None);
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        a.app.autosave = false;
        a.app.prefs.backup_enabled = false;
        a.app.prefs.autorecover = false;
        a.doc.collab.auto_share = false;
        a.app.my_name = if shared { "Host" } else { "Guest" }.into();
        a.wb = xlsx::load(file).unwrap();
        a
    };
    let has_probe = |id| {
        pending_join_probes()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&id)
    };
    let shared = env.path("room.xlsx");
    let mut h = create(&shared, true, false);
    h.start_host();
    session_lock::flush_io_queue_bounded();
    let info = session_lock::read(&shared).unwrap();
    assert!(info.host.starts_with("127.0.0.1:"));
    for mode in ["none", "ok", "stop", "warn", "warn-open", "stop-open"] {
        let warning = mode.starts_with("warn");
        let success = matches!(mode, "ok" | "none");
        let file = env.path(&format!("local-{mode}.xlsx"));
        let mut a = create(&file, false, warning);
        let uid = a.doc_uid;
        a.doc.collab.host_start_wake_ctx = Some(egui::Context::default());
        a.begin_edit(Some("555".into()));
        assert!(a.commit_edit(None));
        assert_eq!(a.undo.depth(), (1, 0));
        a.dialogs.collab_chart_app.join_addr = info.host.clone();
        a.dialogs.collab_chart_app.join_password = info.secret.clone();
        a.join_shared();
        assert!(a.net.is_none() && has_probe(uid));
        if mode != "none" {
            a.sel = (0, 1);
            a.sel_end = a.sel;
            a.begin_edit(Some(if success { "7" } else { "888" }.into()));
            if mode.ends_with("-open") {
                assert!(!a.commit_edit(None));
            }
        }
        let start = std::time::Instant::now();
        loop {
            h.poll_net();
            a.poll_pending_join_probe();
            a.poll_open();
            a.poll_net();
            if !has_probe(uid)
                && (a.net.is_none() || (a.doc.collab.joined_doc && !a.doc.collab.in_snapshot))
            {
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(12),
                "{mode}: {}",
                a.status
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        if success {
            assert!(a.net.is_some() && a.doc.collab.joined_doc);
            assert_eq!(a.workspace.tabs.len(), 2);
            assert_ne!(a.doc_uid, uid);
            assert_eq!(a.wb.sheet(0).value(0, 0), Value::Number(100.));
            assert_eq!(a.wb.sheet(0).value(0, 1), Value::Number(777.));
            assert!(a.editing.is_none() && a.editor.dv_alert.is_none());
            a.leave_session();
            a.switch_tab(0);
        } else {
            assert!(a.net.is_none() && !a.doc.collab.joined_doc);
            assert_eq!(a.workspace.tabs.len(), 1);
            assert_eq!(a.undo.depth(), (1, 0));
            if warning {
                assert_eq!(a.editor.dv_alert.as_ref().unwrap().buf, "888");
                a.resolve_dv_alert(crate::DvAlertChoice::Primary);
            } else {
                assert_eq!(a.editing.as_ref().unwrap().buf, "888");
                assert!(!a.commit_edit(None));
                a.cancel_edit();
            }
        }
        assert_eq!(a.doc_uid, uid);
        assert_eq!(a.wb.path.as_deref(), Some(file.as_path()));
        assert!(a.wb.dirty);
        assert_eq!(a.wb.sheet(0).value(0, 0), Value::Number(555.));
        let b1 = if warning {
            Value::Number(888.)
        } else if mode == "ok" {
            Value::Number(7.)
        } else {
            Value::Empty
        };
        assert_eq!(a.wb.sheet(0).value(0, 1), b1);
        assert_eq!(a.undo.depth(), (if b1 == Value::Empty { 1 } else { 2 }, 0));
        assert_eq!(
            xlsx::load(&file).unwrap().sheet(0).value(0, 0),
            Value::Number(222.)
        );
        h.poll_net();
        assert_eq!(h.wb.sheet(0).value(0, 1), Value::Number(777.));
    }
    h.leave_session();
}

#[cfg(test)]
#[test]
fn returning_to_an_idle_tab_forgets_its_departed_editor_without_a_new_name() {
    use std::time::{Duration, Instant};
    let env = crate::test_env::TestEnv::new("local-presence-clear");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = eframe::egui::Context::default();
    let p = env.path("Alpha.xlsx");
    let q = env.path("Beta.xlsx");
    for path in [&p, &q] {
        sheetcore::xlsx::save_atomic(path, &sheetcore::Workbook::new_blank()).unwrap();
    }
    let mut a = crate::audit_history_tests::open(&p, "observer");
    a.workspace.show_start = false;
    a.doc.collab.auto_share = false;
    let uid = a.doc_uid;
    // 只种入已确认的旧显示值。两条本地路径都没有活跃会话。
    a.doc.collab.remote_editor = Some("previous-editor".into());
    a.open_in_new_tab(std::path::PathBuf::new());
    assert_ne!(a.doc_uid, uid);
    a.wb = sheetcore::xlsx::load(&q).unwrap();
    assert_eq!(a.wb.path.as_deref(), Some(q.as_path()));
    a.doc.collab.auto_share = false;
    for _ in 0..6 {
        a.tick_session_monitor(&ctx);
        assert!(a.net.is_none());
        assert!(a.doc.collab.remote_editor.is_none());
        std::thread::sleep(Duration::from_millis(12));
    }
    let other = a.doc_uid;
    assert_eq!(
        a.app.session_monitor.as_ref().unwrap().last_cfg.doc_uid,
        other
    );
    a.switch_tab(0);
    assert_eq!(a.doc_uid, uid);
    assert_eq!(a.wb.path.as_deref(), Some(p.as_path()));
    let start = Instant::now();
    loop {
        a.tick_session_monitor(&ctx);
        assert!(a.net.is_none());
        if a.doc.collab.remote_editor.is_none() {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(4),
            "empty current observation must clear the old name"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        a.app.session_monitor.as_ref().unwrap().last_cfg.doc_uid,
        uid
    );
    a.switch_tab(1);
    a.tick_session_monitor(&ctx);
    assert_eq!(a.doc_uid, other);
    assert!(a.doc.collab.remote_editor.is_none());
    if let Some(mon) = a.app.session_monitor.take() {
        mon.stop();
    }
}

#[cfg(test)]
#[path = "m5p2c_m_collab.rs"]
mod m5p2c_m;

#[cfg(test)]
mod m5p3b_tests {
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    #[test]
    fn m5p3b_700_parked_host_receives_and_preserves_continuous_fw_blocked_prompt() {
        let env = crate::test_env::TestEnv::new("m5p3b-700-parked-fw-prompt");
        env.sc("SC_HOST_ADDR", "127.0.0.1");
        env.sc("SC_AUTO_SHARE", "0");
        let ctx = eframe::egui::Context::default();
        let file = env.path("hosted_fw.xlsx");
        sheetcore::xlsx::save_atomic(&file, &sheetcore::Workbook::new_blank()).unwrap();

        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.app.autosave = false;
        app.app.prefs.backup_enabled = false;
        app.app.prefs.autorecover = false;
        app.app.my_name = "Host700".into();
        app.wb = sheetcore::xlsx::load(&file).unwrap();
        app.doc.collab.auto_share = true;
        app.start_host();
        assert!(
            app.net.as_ref().is_some_and(|n| n.hosting),
            "host session must start on saved workbook"
        );
        let host_uid = app.doc_uid;

        // Replace default 5s heartbeat with fast 30ms heartbeat for deterministic polling.
        {
            let net = app.net.as_ref().unwrap();
            let port = net.port;
            let sess = net.session_id.clone();
            let started_ms = net.started_ms;
            let secret = net.lock_secret.clone();
            let peers = net.host_peer_counter();
            let alive = Some(net.alive_flag());
            app.stop_host_heartbeat();
            app.doc.collab.host_heartbeat = Some(crate::HostHeartbeat::start_with_interval(
                file.clone(),
                port,
                "Host700".into(),
                sess,
                started_ms,
                secret,
                peers,
                alive,
                Some(ctx.clone()),
                true,
                Duration::from_millis(30),
            ));
        }

        // Wait for at least 1 initial clean beat so `last_blocked == None`.
        let dl0 = Instant::now() + Duration::from_secs(5);
        while app.doc.collab.host_heartbeat.as_ref().unwrap().beats() < 1 {
            app.poll_host_heartbeats(&ctx);
            assert!(Instant::now() < dl0, "initial host heartbeat did not tick");
            std::thread::sleep(Duration::from_millis(10));
        }
        app.poll_host_heartbeats(&ctx);
        assert_eq!(app.doc.collab.fw_blocked_peer, None);

        // Part A: Park hosted workbook in background, then write `.fw` hint from a blocked peer.
        app.open_in_new_tab(PathBuf::new());
        assert_ne!(app.doc_uid, host_uid);
        assert!(matches!(app.workspace.tabs[0], crate::TabSlot::Parked(_)));

        crate::session_lock::write_join_blocked_hint(&file, "防墙同事甲");
        let start_beats = match &app.workspace.tabs[0] {
            crate::TabSlot::Parked(doc) => doc
                .state
                .collab
                .host_heartbeat
                .as_ref()
                .expect("parked host heartbeat must stay alive")
                .beats(),
            crate::TabSlot::Active => panic!("tab 0 must be parked"),
        };
        let dl1 = Instant::now() + Duration::from_secs(5);
        loop {
            app.poll_host_heartbeats(&ctx);
            let beats = match &app.workspace.tabs[0] {
                crate::TabSlot::Parked(doc) => {
                    doc.state.collab.host_heartbeat.as_ref().unwrap().beats()
                }
                crate::TabSlot::Active => panic!("tab 0 must be parked"),
            };
            if beats >= start_beats + 3 {
                app.poll_host_heartbeats(&ctx);
                break;
            }
            assert!(Instant::now() < dl1, "parked host heartbeat did not advance");
            std::thread::sleep(Duration::from_millis(10));
        }

        // Switch back to the hosted tab while the same colleague's `.fw` hint persists.
        app.switch_tab(0);
        assert_eq!(app.doc_uid, host_uid);
        app.poll_host_heartbeats(&ctx);
        assert_eq!(
            app.doc.collab.fw_blocked_peer.as_deref(),
            Some("防墙同事甲"),
            "#700 Part A: firewall prompt received while hosted tab was parked must survive unparking"
        );
        assert_eq!(
            app.doc.collab.visible_fw_blocked_peer(),
            Some("防墙同事甲"),
            "#700 Part A: unparked firewall prompt must be visible"
        );

        // Part B: With an active foreground prompt, switch away and back while the same
        // colleague's `.fw` hint remains continuous (no edge transition on heartbeat).
        crate::session_lock::write_join_blocked_hint(&file, "防墙同事乙");
        let dl2 = Instant::now() + Duration::from_secs(5);
        while app.doc.collab.fw_blocked_peer.as_deref() != Some("防墙同事乙") {
            app.poll_host_heartbeats(&ctx);
            assert!(
                Instant::now() < dl2,
                "foreground host did not pick up second blocked peer"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        app.switch_tab(1);
        assert_ne!(app.doc_uid, host_uid);
        let parked_beats = match &app.workspace.tabs[0] {
            crate::TabSlot::Parked(doc) => {
                doc.state.collab.host_heartbeat.as_ref().unwrap().beats()
            }
            crate::TabSlot::Active => panic!("tab 0 must be parked"),
        };
        let dl3 = Instant::now() + Duration::from_secs(5);
        loop {
            app.poll_host_heartbeats(&ctx);
            let beats = match &app.workspace.tabs[0] {
                crate::TabSlot::Parked(doc) => {
                    doc.state.collab.host_heartbeat.as_ref().unwrap().beats()
                }
                crate::TabSlot::Active => panic!("tab 0 must be parked"),
            };
            if beats >= parked_beats + 2 {
                app.poll_host_heartbeats(&ctx);
                break;
            }
            assert!(
                Instant::now() < dl3,
                "parked host heartbeat did not tick during background stay"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        app.switch_tab(0);
        assert_eq!(app.doc_uid, host_uid);
        app.poll_host_heartbeats(&ctx);
        assert_eq!(
            app.doc.collab.fw_blocked_peer.as_deref(),
            Some("防墙同事乙"),
            "#700 Part B: continuous same-user firewall prompt must survive parking and switching back"
        );
        assert_eq!(
            app.doc.collab.visible_fw_blocked_peer(),
            Some("防墙同事乙"),
            "#700 Part B: continuous same-user firewall prompt must remain visible after switching back"
        );

        app.leave_session();
    }

    #[test]
    fn m5p3b_700_manual_dismiss_persists_across_park_until_peer_clears_or_changes() {
        let env = crate::test_env::TestEnv::new("m5p3b-700-manual-dismiss");
        env.sc("SC_HOST_ADDR", "127.0.0.1");
        env.sc("SC_AUTO_SHARE", "0");
        let ctx = eframe::egui::Context::default();
        let file = env.path("hosted_fw_dismiss.xlsx");
        sheetcore::xlsx::save_atomic(&file, &sheetcore::Workbook::new_blank()).unwrap();

        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.app.autosave = false;
        app.app.prefs.backup_enabled = false;
        app.app.prefs.autorecover = false;
        app.app.my_name = "Host700Dismiss".into();
        app.wb = sheetcore::xlsx::load(&file).unwrap();
        app.doc.collab.auto_share = true;
        app.start_host();
        assert!(app.net.as_ref().is_some_and(|n| n.hosting));
        let host_uid = app.doc_uid;

        {
            let net = app.net.as_ref().unwrap();
            let port = net.port;
            let sess = net.session_id.clone();
            let started_ms = net.started_ms;
            let secret = net.lock_secret.clone();
            let peers = net.host_peer_counter();
            let alive = Some(net.alive_flag());
            app.stop_host_heartbeat();
            app.doc.collab.host_heartbeat = Some(crate::HostHeartbeat::start_with_interval(
                file.clone(),
                port,
                "Host700Dismiss".into(),
                sess,
                started_ms,
                secret,
                peers,
                alive,
                Some(ctx.clone()),
                true,
                Duration::from_millis(30),
            ));
        }

        // 1. Peer A triggers firewall prompt -> visible.
        crate::session_lock::write_join_blocked_hint(&file, "防墙同事甲");
        let dl1 = Instant::now() + Duration::from_secs(5);
        while app.doc.collab.visible_fw_blocked_peer() != Some("防墙同事甲") {
            app.poll_host_heartbeats(&ctx);
            assert!(Instant::now() < dl1, "peer A firewall prompt did not appear");
            std::thread::sleep(Duration::from_millis(10));
        }

        // 2. User manually dismisses ("暂不提示") -> hidden locally, underlying peer kept,
        //    and stays dismissed across parking and returning while peer A keeps retrying.
        app.doc.collab.dismiss_fw_blocked_prompt();
        assert_eq!(app.doc.collab.fw_blocked_peer.as_deref(), Some("防墙同事甲"));
        assert_eq!(app.doc.collab.visible_fw_blocked_peer(), None);

        app.open_in_new_tab(PathBuf::new());
        assert_ne!(app.doc_uid, host_uid);
        let start_beats = match &app.workspace.tabs[0] {
            crate::TabSlot::Parked(doc) => {
                doc.state.collab.host_heartbeat.as_ref().unwrap().beats()
            }
            crate::TabSlot::Active => panic!("tab 0 must be parked"),
        };
        let dl2 = Instant::now() + Duration::from_secs(5);
        loop {
            app.poll_host_heartbeats(&ctx);
            let beats = match &app.workspace.tabs[0] {
                crate::TabSlot::Parked(doc) => {
                    doc.state.collab.host_heartbeat.as_ref().unwrap().beats()
                }
                crate::TabSlot::Active => panic!("tab 0 must be parked"),
            };
            if beats >= start_beats + 2 {
                app.poll_host_heartbeats(&ctx);
                break;
            }
            assert!(Instant::now() < dl2, "parked heartbeat did not advance");
            std::thread::sleep(Duration::from_millis(10));
        }
        app.switch_tab(0);
        assert_eq!(app.doc_uid, host_uid);
        app.poll_host_heartbeats(&ctx);
        assert_eq!(
            app.doc.collab.visible_fw_blocked_peer(),
            None,
            "#700: manual dismissal must persist across park while same peer remains blocked"
        );

        // 3. When peer A clears and later returns, prompt must reappear.
        crate::session_lock::clear_join_blocked_hint(&file);
        let dl3 = Instant::now() + Duration::from_secs(5);
        while app.doc.collab.fw_blocked_peer.is_some() {
            app.poll_host_heartbeats(&ctx);
            assert!(Instant::now() < dl3, "clearing .fw hint did not clear fw_blocked_peer");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(app.doc.collab.fw_blocked_dismissed, None);

        crate::session_lock::write_join_blocked_hint(&file, "防墙同事甲");
        let dl4 = Instant::now() + Duration::from_secs(5);
        while app.doc.collab.visible_fw_blocked_peer() != Some("防墙同事甲") {
            app.poll_host_heartbeats(&ctx);
            assert!(
                Instant::now() < dl4,
                "#700: prompt must reappear when peer A clears and hits firewall again"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        // 4. When dismissed for peer A and a different peer B hits the firewall, prompt shows peer B.
        app.doc.collab.dismiss_fw_blocked_prompt();
        assert_eq!(app.doc.collab.visible_fw_blocked_peer(), None);
        crate::session_lock::write_join_blocked_hint(&file, "防墙同事丙");
        let dl5 = Instant::now() + Duration::from_secs(5);
        while app.doc.collab.visible_fw_blocked_peer() != Some("防墙同事丙") {
            app.poll_host_heartbeats(&ctx);
            assert!(
                Instant::now() < dl5,
                "#700: a different blocked peer must override prior dismissal and prompt"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        app.leave_session();
    }
}
