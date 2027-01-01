//! 单标签协作会话状态辅助、后台保活判定与多窗口启动入口（窄接口零 `SheetApp` 耦合）。
//!
//! 本模块仅操作 `DocSession` / `DocCollabState` / `DocumentTasks` / `Workbook` / `Net` 等单文档域类型，
//! 供多标签切换、后台轮询、保存回执、标签栏状态指示与协作面板复用。

use std::path::PathBuf;

use sheetcore::Workbook;

use crate::doc_session::{DocCollabState, DocSession, ForeignHostBlockReason};
use crate::document_tasks::DocumentTasks;
use crate::net;

/// Display and room identity always come from the same observation. No
/// credentials or heartbeat timestamps are needed to track editor changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ObservedEditor {
    pub(crate) user: String,
    pub(crate) host: String,
    pub(crate) session: String,
}

impl From<&crate::session_lock::LockInfo> for ObservedEditor {
    fn from(info: &crate::session_lock::LockInfo) -> Self {
        let user = if info.user.is_empty() { &info.machine } else { &info.user };
        let host = std::iter::once(&info.host)
            .chain(&info.hosts)
            .map(|s| s.trim())
            .find(|s| !s.is_empty())
            .unwrap_or_default();
        Self {
            user: user.clone(),
            host: host.to_owned(),
            session: info.session.clone(),
        }
    }
}

/// What this document knew before a background editor check. The same user
/// can start another room, and a failed save can install its own pause meanwhile.
#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct EditorSnapshot {
    pub(crate) name: Option<String>,
    block: Option<Box<crate::doc_session::ForeignHostBlock>>,
    pause: Option<Box<crate::document_tasks::ForeignHostSavePause>>,
}

impl EditorSnapshot {
    // A save refusal alone is not a previously observed presence. An empty
    // first card read must not turn it into an apparent departure.
    pub(crate) fn observed(&self) -> Option<ObservedEditor> {
        self.name.as_ref().map(|name| ObservedEditor {
            user: name.clone(),
            host: self.block.as_ref().map(|b| b.host.clone()).unwrap_or_default(),
            session: self.block.as_ref().map(|b| b.session.clone()).unwrap_or_default(),
        })
    }

    pub(crate) fn capture(collab: &DocCollabState, tasks: &DocumentTasks) -> Self {
        Self {
            name: collab.remote_editor.clone(),
            block: collab.foreign_host_block.clone(),
            pause: tasks.autosave_paused_for_foreign_host.clone(),
        }
    }

    pub(crate) fn matches(&self, collab: &DocCollabState, tasks: &DocumentTasks) -> bool {
        self.name == collab.remote_editor
            && self.block == collab.foreign_host_block
            && self.pause == tasks.autosave_paused_for_foreign_host
    }
}

/// 顶部文档标签页的协作状态指示（活动与后台标签页统一渲染）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TabCollabBadge {
    None,
    Hosting { peers: usize },
    Guest { peers: usize },
    Disconnected,
}

impl TabCollabBadge {
    pub(crate) fn is_active(self) -> bool {
        !matches!(self, Self::None)
    }

    pub(crate) fn tooltip_suffix(self, en: bool) -> Option<String> {
        match self {
            Self::None => None,
            Self::Hosting { peers } => Some(if en {
                if peers > 1 {
                    format!("Sharing · {peers} online")
                } else {
                    "Sharing (waiting for peers)".into()
                }
            } else if peers > 1 {
                format!("正在共享 · {peers} 人在线")
            } else {
                "正在共享（等待成员加入）".into()
            }),
            Self::Guest { peers } => Some(if en {
                format!("Collaborating · {peers} online")
            } else {
                format!("协作中 · {peers} 人在线")
            }),
            Self::Disconnected => Some(if en {
                "Collaboration disconnected".into()
            } else {
                "协作已断开".into()
            }),
        }
    }
}

/// 根据单个标签页的 `Net`、`room_lost` 与在线人数计算顶栏协作状态圆点。
pub(crate) fn tab_collab_badge(
    net: Option<&net::Net>,
    room_lost: bool,
    peers_len: usize,
) -> TabCollabBadge {
    if room_lost {
        return TabCollabBadge::Disconnected;
    }
    let Some(n) = net else {
        return TabCollabBadge::None;
    };
    let peers = peers_len.max(1);
    if n.hosting {
        TabCollabBadge::Hosting { peers }
    } else {
        TabCollabBadge::Guest { peers }
    }
}

/// 计算单个文档会话（活动或后台挂起标签）是否存在需要定时唤醒的时间敏感协作状态：
/// - 协作发件箱仍有可立即排空的分片 -> `Duration::ZERO`；
/// - 选主短暂繁忙（`failover_retry_at`）-> 剩余重试间隔；
/// - 活动标签持有单元格编辑锁（`my_lock`）-> 距下次 8s 续期的剩余时间（防失焦无光标闪烁时 20s 租约超时）；
/// - 委托访客未确认编辑（`guest_unconfirmed_since`）-> 5s 宽限窗口剩余时间；
/// - 委托宿主保存等待（`delegated_save_pending`）-> 8s 超时窗口剩余时间；
/// - 完全静置、已收敛的协作会话（Host/Guest、活动/后台标签、或静置等待后台重连/SessionMonitor 推送）返回 `None`，
///   完全由 `EvtTx` / `HostHeartbeat` / `SessionMonitor` 到达事件主动唤醒以实现 0Hz 休眠。
pub(crate) fn collab_session_repaint_delay(
    net: Option<&net::Net>,
    collab: &crate::doc_session::DocCollabState,
    tasks: &crate::document_tasks::DocumentTasks,
    is_active_tab: bool,
    now: std::time::Instant,
) -> Option<std::time::Duration> {
    const LOCK_RENEW_INTERVAL: std::time::Duration = std::time::Duration::from_secs(8);
    const LOCK_RENEW_FLOOR: std::time::Duration = std::time::Duration::from_millis(50);
    const GUEST_ACK_GRACE_WINDOW: std::time::Duration = std::time::Duration::from_secs(5);
    const DELEGATED_SAVE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);

    let mut soonest: Option<std::time::Duration> = None;
    let mut consider = |delay: std::time::Duration| {
        soonest = Some(match soonest {
            Some(cur) => cur.min(delay),
            None => delay,
        });
    };

    let live_connected = net.is_some_and(|n| n.is_live()) && !collab.room_lost;

    if !collab.outbox.is_empty()
        && live_connected
        && net.is_some_and(|n| {
            n.hosting || !collab.outbox.waiting_for_welcome(&n.outbox_session_id())
        })
    {
        consider(std::time::Duration::ZERO);
    }

    if let Some(retry_at) = collab.failover_retry_at {
        consider(retry_at.saturating_duration_since(now));
    }

    if is_active_tab && collab.my_lock.is_some() && live_connected {
        let elapsed = now.saturating_duration_since(collab.lock_renew);
        let rem = LOCK_RENEW_INTERVAL.saturating_sub(elapsed);
        consider(rem.max(LOCK_RENEW_FLOOR));
    }

    if let Some(first) = tasks.guest_unconfirmed_since
        && live_connected
        && net.is_some_and(|n| !n.hosting && n.has_unconfirmed_guest_edits())
    {
        let since = tasks.last_edit.map_or(first, |le| first.min(le));
        let elapsed = now.saturating_duration_since(since);
        if elapsed < GUEST_ACK_GRACE_WINDOW {
            consider(GUEST_ACK_GRACE_WINDOW.saturating_sub(elapsed));
        }
    }

    if let Some((_, started)) = collab.delegated_save_pending
        && live_connected
    {
        let elapsed = now.saturating_duration_since(started);
        if elapsed < DELEGATED_SAVE_TIMEOUT {
            consider(DELEGATED_SAVE_TIMEOUT.saturating_sub(elapsed));
        }
    }

    soonest
}

/// 后台挂起标签页的时间敏感协作唤醒延迟（完全静置、已收敛时返回 `None`）。
pub(crate) fn parked_tab_repaint_delay(
    doc: &DocSession,
    now: std::time::Instant,
) -> Option<std::time::Duration> {
    collab_session_repaint_delay(
        doc.core.net.as_ref(),
        &doc.state.collab,
        &doc.core.tasks,
        false,
        now,
    )
}

/// 后台挂起标签页是否存在需要定时唤醒的时间敏感协作状态（完全静置已收敛的协作标签返回 `false`）。
pub(crate) fn parked_tab_needs_repaint(doc: &DocSession) -> bool {
    parked_tab_repaint_delay(doc, std::time::Instant::now()).is_some()
}

/// 当前协作会话是否存在可立即继续排空的协作发件箱分片；
/// 访客重连后尚未收到 Host `Welcome` 时返回 `false`，避免等待握手期间触发满帧空转。
pub(crate) fn has_drainable_pending_outbox(
    net: Option<&net::Net>,
    collab: &DocCollabState,
) -> bool {
    !collab.outbox.is_empty()
        && !collab.room_lost
        && net.is_some_and(|n| {
            n.is_live()
                && (n.hosting || !collab.outbox.waiting_for_welcome(&n.outbox_session_id()))
        })
}

/// 后台挂起标签页是否存在可立即继续排空的协作发件箱分片。
pub(crate) fn parked_tab_has_pending_outbox(doc: &DocSession) -> bool {
    has_drainable_pending_outbox(doc.core.net.as_ref(), &doc.state.collab)
}

/// 后台挂起标签页是否需要由 `SessionMonitor` 持续跟踪无感故障转移、租约恢复或首次共享盘发现。
pub(crate) fn parked_tab_needs_failover_monitor(doc: &DocSession) -> bool {
    doc.core.wb.path.is_some()
        && doc.state.collab.auto_share
        && ((doc.state.collab.room_lost && doc.core.net.is_some())
            || parked_tab_awaits_rejoin(doc)
            || parked_tab_awaits_host_resume(doc)
            // Edits made while waiting must not stop discovery: saving stays blocked until it ends.
            || (doc.core.net.is_none() && doc.state.collab.awaiting_initial_discovery))
}

/// 后台标签页失去主持租约后，在磁盘尚未确认变更前须持续监控，以便共享盘恢复后自动核验并恢复共享。
pub(crate) fn parked_tab_awaits_host_resume(doc: &DocSession) -> bool {
    doc.core.net.is_none()
        && doc
            .state
            .collab
            .host_resume
            .as_ref()
            .is_some_and(|r| !r.disk_changed)
}

/// 后台标签的接管连接失败后没有网络对象，但仍须继续寻找接任的主持人。
pub(crate) fn parked_tab_awaits_rejoin(doc: &DocSession) -> bool {
    doc.core.net.is_none() && doc.core.wb.dirty && doc.state.collab.guest_rejoin.is_some()
}

/// 统一计算文档标签标题（兼容无本地路径的邀请码远端访客标签与未保存自定义草稿名）。
pub(crate) fn doc_title_with_remote(
    wb: &Workbook,
    open_path: Option<&PathBuf>,
    net: Option<&net::Net>,
    en: bool,
) -> String {
    wb.path
        .as_ref()
        .or(open_path)
        .and_then(|p| p.file_name())
        .map(|s| s.to_string_lossy().to_string())
        .or_else(|| {
            net.filter(|n| !n.hosting)
                .and_then(|n| n.connected_doc_title())
                .filter(|t| t != "未命名" && t != "Untitled")
                .map(|t| {
                    if en {
                        format!("{t} (Shared)")
                    } else {
                        format!("{t}（共享）")
                    }
                })
        })
        .or_else(|| {
            wb.draft_title
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| if en { "Untitled".into() } else { "未命名".into() })
}

fn outline_levels_digest(sh: &sheetcore::model::Sheet) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mix = |h: &mut u64, v: u64| {
        *h ^= v;
        *h = h.wrapping_mul(0x0000_0100_0000_01b3);
    };
    let mut rows: Vec<(u32, u8)> = sh.row_levels.iter().map(|(&r, &l)| (r, l)).collect();
    rows.sort_unstable_by_key(|&(r, _)| r);
    mix(&mut h, rows.len() as u64);
    for (r, l) in rows {
        mix(&mut h, ((r as u64) << 8) | (l as u64));
    }
    let mut cols: Vec<(u32, u8)> = sh.col_levels.iter().map(|(&c, &l)| (c, l)).collect();
    cols.sort_unstable_by_key(|&(c, _)| c);
    mix(&mut h, cols.len() as u64);
    for (c, l) in cols {
        mix(&mut h, ((c as u64) << 8) | (l as u64) | (1u64 << 48));
    }
    h
}

/// 单个工作表布局修订五元组（列宽/行高/用户隐藏行/隐藏列/分级大纲层级摘要，用于校验委托保存是否已同步）。
pub(crate) fn sheet_layout_revs(sh: &sheetcore::model::Sheet) -> (u64, u64, u64, u64, u64) {
    let rows_rev = sh
        .rows
        .revision()
        .wrapping_mul(0x9e37_79b9_7f4a_7c15)
        ^ sh.auto_row_heights.revision().rotate_left(17);
    (
        sh.cols.revision(),
        rows_rev,
        sh.hidden_rows_user.revision(),
        sh.hidden_cols.revision(),
        outline_levels_digest(sh),
    )
}

/// 目标文档是否通过共享盘占用卡连入过与本地路径一致的原文件。
pub(crate) fn is_doc_shared_client_source(
    doc_uid: u64,
    wb_path: Option<&PathBuf>,
    collab: &DocCollabState,
) -> bool {
    collab
        .shared_client_source
        .as_ref()
        .is_some_and(|(uid, source)| *uid == doc_uid && wb_path == Some(source))
}

/// 目标文档当前是否处于委托宿主保存的活跃访客态（活动与后台标签统一判定，避免后台脏访客直写覆盖原文件）。
pub(crate) fn is_doc_delegated_collab_client(
    doc_uid: u64,
    wb_path: Option<&PathBuf>,
    net: Option<&net::Net>,
    collab: &DocCollabState,
) -> bool {
    let Some(net) = net else { return false };
    if net.hosting || collab.room_lost || !collab.joined_doc {
        return false;
    }
    is_doc_shared_client_source(doc_uid, wb_path, collab)
}

/// Whether `net` and `collab` represent an actively connected, non-hosting collaboration Guest
/// outside snapshot replay.
pub(crate) fn is_live_collab_guest_session(
    net: Option<&net::Net>,
    collab: &DocCollabState,
) -> bool {
    net.is_some_and(|n| !n.hosting && n.is_live())
        && !collab.room_lost
        && collab.joined_doc
        && !collab.in_snapshot
}

/// Both a drive join and a pathless invitation save into the room's original.
/// A member with their own independent file also owns a local save destination.
pub(crate) fn saves_room_original(
    uid: u64,
    path: Option<&PathBuf>,
    net: Option<&crate::net::Net>,
    collab: &DocCollabState,
) -> bool {
    is_live_collab_guest_session(net, collab)
        && (path.is_none() || is_doc_shared_client_source(uid, path, collab))
}

/// Whether this member lost the connection to a room it had joined, so that its cells, formats
/// and merges are queued until it is back.
pub(crate) fn awaits_rejoin(net: Option<&net::Net>, collab: &DocCollabState) -> bool {
    net.is_some_and(|n| {
        !n.hosting && !collab.in_snapshot && (collab.room_lost || (!n.is_live() && collab.joined_doc))
    })
}

/// Advance `shared_cell_generation` to `(doc_uid, doc_gen)` after a confirmed remote or
/// broadcast-backed delegated edit when the workbook was previously clean or shared-only.
pub(crate) fn preserve_shared_cell_generation(
    doc_uid: u64,
    doc_gen: u64,
    collab: &mut DocCollabState,
) {
    collab.shared_cell_generation = Some((doc_uid, doc_gen));
}

/// True when the document has only already-covered shared edits OR queued outbox chunks from a
/// covered delegated edit at `(doc_uid, doc_gen)` in the current live guest session.
pub(crate) fn doc_only_shared_or_pending_outbox_edits(
    doc_uid: u64,
    doc_gen: u64,
    wb: &Workbook,
    net: Option<&net::Net>,
    collab: &DocCollabState,
) -> bool {
    doc_only_shared_cell_edits(doc_uid, doc_gen, wb, collab)
        || (is_live_collab_guest_session(net, collab)
            && net.is_some_and(|n| {
                collab.outbox.has_pending_delegated_coverage(
                    doc_uid,
                    doc_gen,
                    &n.outbox_session_id(),
                )
            }))
        || (awaits_rejoin(net, collab)
            && (collab.outbox.has_offline_coverage(doc_uid, doc_gen)
                || collab.outbox.has_staged_coverage(doc_uid, doc_gen)))
}

/// Record the layouts a guest's pivot edit shares with the room. Call it right after the edit was
/// broadcast, with the layout state its sheets (by identity) had before the edit: the patch carries
/// the pivot's own column widths, so an earlier unsent layout edit stays unsynced. Doing this only
/// once the host confirms would also claim layout edits made in between.
pub(crate) fn mark_sent_pivot_widths(
    doc_uid: u64,
    wb: &Workbook,
    collab: &mut DocCollabState,
    layout_was_shared: impl Fn(u64) -> bool,
) {
    if collab.room_lost {
        return;
    }
    let Some(sent) = collab.shift_intro.pending_pivot_sync.back().filter(|p| p.already_local)
    else {
        return;
    };
    let sheets: std::collections::BTreeSet<usize> =
        sent.patch.col_widths.iter().map(|&(si, _, _)| si).collect();
    for sh in sheets.into_iter().filter_map(|si| wb.sheets.get(si)) {
        let key = (doc_uid, sh.identity);
        if layout_was_shared(sh.identity) {
            collab.synced_layout_revs.insert(key, sheet_layout_revs(sh));
        } else {
            collab.synced_layout_revs.remove(&key);
        }
    }
}

pub(crate) fn drops_pivot_dynamic(net: Option<&crate::net::Net>, room_lost: bool) -> bool {
    !room_lost && net.is_some_and(|n| n.is_live() && !n.supports_pivot_dynamic())
}

/// Whether the room cannot take rules that follow a moved pivot report: a member with an older version would keep the rules as they were.
pub(crate) fn drops_moved_rules(net: Option<&crate::net::Net>, room_lost: bool) -> bool {
    // Offline the version is checked when the edit is sent after reconnecting.
    !room_lost && net.is_some_and(|n| n.is_live() && !n.supports_paste_arrays_links())
}

/// Forget the pivot edits still waiting for the host, because the room will not confirm them.
/// Edits count as shared from when they are sent, so losing a pivot edit which the workbook
/// already shows (`local_lost`, or any still queued) takes that back until a full snapshot
/// replaces the edit.
pub(crate) fn drop_pending_pivots(collab: &mut DocCollabState, local_lost: bool) {
    if local_lost || collab.shift_intro.pending_pivot_sync.iter().any(|p| p.already_local) {
        if let Some(shared) = collab.shared_cell_generation.take() {
            collab.shift_intro.lost_pivot_generation = Some(shared);
        }
        collab.outbox.clear_pending_delegated_coverage();
    }
    collab.shift_intro.pending_pivot_sync.clear();
    collab.shift_intro.replay_pivot_queue.clear();
}

/// Certify a broadcast-backed delegated guest edit at `(doc_uid, doc_gen)`:
/// - If `collab.outbox` already drained cleanly to the live transport, require the cell ACK (when
///   cell ops were signed) and advance `shared_cell_generation` immediately.
/// - If chunks remain queued in `collab.outbox` (multi-frame budget > 8,192 ops), stage pending
///   coverage bound to `(doc_uid, session_id, doc_gen)` so it promotes once `outbox` empties.
/// - Without a connection, remember that the queue holds the edit. Rejoining sends it.
pub(crate) fn certify_delegated_edit(
    doc_uid: u64,
    doc_gen: u64,
    net: Option<&net::Net>,
    collab: &mut DocCollabState,
    sent_cell_ops: bool,
) -> bool {
    if awaits_rejoin(net, collab) && collab.peer.is_some() {
        collab.outbox.stage_offline_coverage(doc_uid, doc_gen);
        return true;
    }
    let Some(net) = net.filter(|_| is_live_collab_guest_session(net, collab)) else {
        return false;
    };
    let cell_ack_clock = if sent_cell_ops {
        let Some(peer) = collab.peer.as_ref() else {
            return false;
        };
        Some(peer.clock)
    } else {
        None
    };
    if collab.outbox.is_empty() {
        if let Some(clock) = cell_ack_clock {
            collab.outbox.require_batch_ack(clock);
        }
        collab.outbox.clear_pending_delegated_coverage();
        collab.shared_cell_generation = Some((doc_uid, doc_gen));
    } else {
        collab.outbox.stage_delegated_coverage(
            doc_uid,
            &net.outbox_session_id(),
            doc_gen,
            cell_ack_clock,
        );
    }
    true
}

/// Increment `doc_gen` for non-edit cache/theme/recalc refreshes without breaking existing
/// delegated receipt coverage (and without ever certifying previously unconfirmed local edits).
pub(crate) fn bump_doc_gen_preserving_shared(
    doc_uid: u64,
    generation: &mut u64,
    wb: &Workbook,
    collab: &mut DocCollabState,
) {
    let prev_gen = *generation;
    let was_covered = collab.shared_cell_generation == Some((doc_uid, prev_gen));
    *generation = generation.wrapping_add(1);
    if was_covered && wb.dirty {
        collab.shared_cell_generation = Some((doc_uid, *generation));
    }
    collab
        .outbox
        .advance_pending_delegated_coverage_gen(doc_uid, prev_gen, *generation);
}

/// Snapshot pre-edit axis-style coverage `(row_styles_ok, col_styles_ok)` for `sh`.
pub(crate) fn sheet_axis_styles_covered(
    doc_uid: u64,
    sh: &sheetcore::model::Sheet,
    collab: &DocCollabState,
) -> (bool, bool) {
    let sm = collab.synced_structural_meta.get(&(doc_uid, sh.identity));
    let row_ok = !sh.row_styles_dirty || sm.is_some_and(|m| m.covers_row_styles(sh));
    let col_ok = !sh.col_styles_dirty || sm.is_some_and(|m| m.covers_col_styles(sh));
    (row_ok, col_ok)
}

/// Record acknowledged axis-style snapshots for `sh` without masking any pre-existing unsynced
/// local edit on the other axis.
pub(crate) fn mark_sheet_axis_styles_synced(
    doc_uid: u64,
    sh: &sheetcore::model::Sheet,
    collab: &mut DocCollabState,
    row_styles_ok_before: bool,
    col_styles_ok_before: bool,
) {
    let need_row = row_styles_ok_before && sh.row_styles_dirty;
    let need_col = col_styles_ok_before && sh.col_styles_dirty;
    if !need_row && !need_col {
        return;
    }
    let entry = collab
        .synced_structural_meta
        .entry((doc_uid, sh.identity))
        .or_default();
    if need_row {
        entry.row_styles = Some(sh.row_styles.clone());
    }
    if need_col {
        entry.col_styles = Some(sh.col_styles.clone());
    }
}

/// Snapshot pre-edit record metadata coverage `(notes_ok, rich_ok, hyperlinks_ok)` for `sh`.
pub(crate) fn sheet_record_metadata_covered(
    doc_uid: u64,
    sh: &sheetcore::model::Sheet,
    collab: &DocCollabState,
) -> (bool, bool, bool) {
    let rec = collab.synced_record_metadata.get(&(doc_uid, sh.identity));
    let notes_ok = !sh.notes_dirty || rec.is_some_and(|m| m.covers_notes(sh));
    let rich_ok = !sh.rich_dirty || rec.is_some_and(|m| m.covers_rich(sh));
    let hyperlinks_ok = !sh.hyperlinks_dirty || rec.is_some_and(|m| m.covers_hyperlinks(sh));
    (notes_ok, rich_ok, hyperlinks_ok)
}

/// Record acknowledged note/thread metadata for `sh` without masking unsynced rich/hyperlink edits.
pub(crate) fn mark_sheet_notes_synced(
    doc_uid: u64,
    sh: &sheetcore::model::Sheet,
    collab: &mut DocCollabState,
    notes_ok_before: bool,
) {
    if notes_ok_before && sh.notes_dirty {
        collab
            .synced_record_metadata
            .entry((doc_uid, sh.identity))
            .or_default()
            .sync_notes(sh);
    }
}

/// Record acknowledged rich-text metadata for `sh` without masking unsynced note/hyperlink edits.
pub(crate) fn mark_sheet_rich_synced(
    doc_uid: u64,
    sh: &sheetcore::model::Sheet,
    collab: &mut DocCollabState,
    rich_ok_before: bool,
) {
    if rich_ok_before && sh.rich_dirty {
        collab
            .synced_record_metadata
            .entry((doc_uid, sh.identity))
            .or_default()
            .sync_rich(sh);
    }
}

/// Record acknowledged hyperlink metadata for `sh` without masking unsynced note/rich edits.
pub(crate) fn mark_sheet_hyperlinks_synced(
    doc_uid: u64,
    sh: &sheetcore::model::Sheet,
    collab: &mut DocCollabState,
    hyperlinks_ok_before: bool,
) {
    if hyperlinks_ok_before && sh.hyperlinks_dirty {
        collab
            .synced_record_metadata
            .entry((doc_uid, sh.identity))
            .or_default()
            .sync_hyperlinks(sh);
    }
}

/// Snapshot pre-edit sheet visibility coverage for `sh`.
pub(crate) fn sheet_visibility_covered(
    doc_uid: u64,
    sh: &sheetcore::model::Sheet,
    collab: &DocCollabState,
) -> bool {
    !sh.hidden_dirty
        || collab
            .synced_structural_meta
            .get(&(doc_uid, sh.identity))
            .is_some_and(|m| m.covers_visibility(sh))
}

/// Record acknowledged sheet visibility for `sh` without masking unsynced local visibility edits.
pub(crate) fn mark_sheet_visibility_synced(
    doc_uid: u64,
    sh: &sheetcore::model::Sheet,
    collab: &mut DocCollabState,
    vis_ok_before: bool,
) {
    if vis_ok_before && sh.hidden_dirty {
        collab
            .synced_structural_meta
            .entry((doc_uid, sh.identity))
            .or_default()
            .visibility = Some(sh.visibility());
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum DelegatedCommitScope {
    /// `apply_style_xy` axis-style path: axis styles already broadcast via
    /// `broadcast_local_axis_styles` (+ optional sparse styles via `broadcast_net_style`)
    /// immediately before `commit_cow_batch_tx`.
    AxisStyle { sheet_idx: usize },
    /// `apply_style_xy` cell-style / `apply_format_painter`: styles (and any merges) already
    /// enqueued & drained before `commit_cell_action_tx` / `record_deltas`.
    PreBroadcastCellAction,
    /// Comment/thread metadata already broadcast via `broadcast_note_meta` /
    /// `broadcast_thread_change` / `broadcast_comment_diffs` immediately before `commit_meta_tx`.
    PreBroadcastMeta { all_ok: bool, any_sent: bool },
    /// `toggle_merge` / `merge_across` / `merge_contents` / `unmerge_and_fill` / `fill_ops` /
    /// `wps_tools` / `wps_menus` / `grid` drag-back clear / `review_security`:
    /// commit runs first, then outbound `enqueue_collab_*` calls run on the same synchronous UI turn.
    PostCommitSync {
        eligible: bool,
        armed: bool,
        sent_cell_ops: bool,
        doc_uid: u64,
        expected_gen: u64,
        prev_shared_gen: Option<(u64, u64)>,
    },
}

std::thread_local! {
    static DELEGATED_COMMIT_SCOPE: std::cell::Cell<Option<DelegatedCommitScope>> =
        const { std::cell::Cell::new(None) };
}

/// Panic-safe RAII scope linking verified broadcast-backed edits in narrow UI modules to their
/// paired `tx_exec` commit / outbox-drain hooks without widening host traits.
pub(crate) struct DelegatedCommitGuard {
    prev: Option<DelegatedCommitScope>,
}

impl Drop for DelegatedCommitGuard {
    fn drop(&mut self) {
        DELEGATED_COMMIT_SCOPE.with(|slot| slot.set(self.prev));
    }
}

pub(crate) fn scoped_delegated_axis_style_commit(sheet_idx: usize) -> DelegatedCommitGuard {
    let prev = DELEGATED_COMMIT_SCOPE
        .with(|slot| slot.replace(Some(DelegatedCommitScope::AxisStyle { sheet_idx })));
    DelegatedCommitGuard { prev }
}

pub(crate) fn scoped_delegated_pre_broadcast_cell_action() -> DelegatedCommitGuard {
    let prev = DELEGATED_COMMIT_SCOPE
        .with(|slot| slot.replace(Some(DelegatedCommitScope::PreBroadcastCellAction)));
    DelegatedCommitGuard { prev }
}

pub(crate) fn scoped_delegated_pre_broadcast_meta() -> DelegatedCommitGuard {
    let prev = DELEGATED_COMMIT_SCOPE.with(|slot| {
        slot.replace(Some(DelegatedCommitScope::PreBroadcastMeta {
            all_ok: true,
            any_sent: false,
        }))
    });
    DelegatedCommitGuard { prev }
}

pub(crate) fn scoped_delegated_pre_broadcast_meta_verified() -> DelegatedCommitGuard {
    let prev = DELEGATED_COMMIT_SCOPE.with(|slot| {
        slot.replace(Some(DelegatedCommitScope::PreBroadcastMeta {
            all_ok: true,
            any_sent: true,
        }))
    });
    DelegatedCommitGuard { prev }
}

pub(crate) fn note_delegated_pre_broadcast_meta_result(ok: bool) {
    DELEGATED_COMMIT_SCOPE.with(|slot| {
        if let Some(DelegatedCommitScope::PreBroadcastMeta { all_ok, .. }) = slot.get() {
            slot.set(Some(DelegatedCommitScope::PreBroadcastMeta {
                all_ok: all_ok && ok,
                any_sent: true,
            }));
        }
    });
}

pub(crate) fn take_delegated_pre_broadcast_meta() -> bool {
    DELEGATED_COMMIT_SCOPE.with(|slot| match slot.get() {
        Some(DelegatedCommitScope::PreBroadcastMeta { all_ok, any_sent }) => {
            slot.set(None);
            all_ok && any_sent
        }
        _ => false,
    })
}

pub(crate) fn scoped_delegated_post_commit_sync() -> DelegatedCommitGuard {
    let prev = DELEGATED_COMMIT_SCOPE.with(|slot| {
        slot.replace(Some(DelegatedCommitScope::PostCommitSync {
            eligible: false,
            armed: false,
            sent_cell_ops: false,
            doc_uid: 0,
            expected_gen: 0,
            prev_shared_gen: None,
        }))
    });
    DelegatedCommitGuard { prev }
}

pub(crate) fn take_delegated_axis_style_commit(sheet_idx: usize) -> bool {
    DELEGATED_COMMIT_SCOPE.with(|slot| match slot.get() {
        Some(DelegatedCommitScope::AxisStyle { sheet_idx: target }) if target == sheet_idx => {
            slot.set(None);
            true
        }
        _ => false,
    })
}

pub(crate) fn take_delegated_pre_broadcast_cell_action() -> bool {
    DELEGATED_COMMIT_SCOPE.with(|slot| match slot.get() {
        Some(DelegatedCommitScope::PreBroadcastCellAction) => {
            slot.set(None);
            true
        }
        _ => false,
    })
}

pub(crate) fn has_armed_delegated_post_commit_sync(doc_uid: u64, expected_gen: u64) -> bool {
    DELEGATED_COMMIT_SCOPE.with(|slot| {
        matches!(
            slot.get(),
            Some(DelegatedCommitScope::PostCommitSync {
                eligible: true,
                armed: true,
                doc_uid: scope_uid,
                expected_gen: scope_gen,
                ..
            }) if scope_uid == doc_uid && scope_gen == expected_gen
        )
    })
}

pub(crate) fn advance_delegated_post_commit_sync_gen(
    doc_uid: u64,
    prev_gen: u64,
    next_gen: u64,
) {
    DELEGATED_COMMIT_SCOPE.with(|slot| {
        if let Some(DelegatedCommitScope::PostCommitSync {
            eligible: true,
            armed: true,
            sent_cell_ops,
            doc_uid: scope_uid,
            expected_gen,
            prev_shared_gen,
        }) = slot.get()
            && scope_uid == doc_uid
            && expected_gen == prev_gen
        {
            slot.set(Some(DelegatedCommitScope::PostCommitSync {
                eligible: true,
                armed: true,
                sent_cell_ops,
                doc_uid: scope_uid,
                expected_gen: next_gen,
                prev_shared_gen,
            }));
        }
    });
}

pub(crate) fn arm_delegated_post_commit_sync(
    eligible: bool,
    doc_uid: u64,
    expected_gen: u64,
    prev_shared_gen: Option<(u64, u64)>,
) {
    DELEGATED_COMMIT_SCOPE.with(|slot| {
        if matches!(
            slot.get(),
            Some(DelegatedCommitScope::PostCommitSync { armed: false, .. })
        ) {
            slot.set(Some(DelegatedCommitScope::PostCommitSync {
                eligible,
                armed: true,
                sent_cell_ops: false,
                doc_uid,
                expected_gen,
                prev_shared_gen,
            }));
        }
    });
}

/// The rest of this commit reaches the room only if nothing else changes there meanwhile, so the
/// commit does not count as shared.
pub(crate) fn abandon_delegated_post_commit_sync(collab: &mut DocCollabState) {
    DELEGATED_COMMIT_SCOPE.with(|slot| {
        if let Some(DelegatedCommitScope::PostCommitSync {
            armed: true, sent_cell_ops, doc_uid, expected_gen, prev_shared_gen, ..
        }) = slot.get()
        {
            collab.outbox.clear_pending_delegated_coverage();
            slot.set(Some(DelegatedCommitScope::PostCommitSync {
                eligible: false,
                armed: true,
                sent_cell_ops,
                doc_uid,
                expected_gen,
                prev_shared_gen,
            }));
        }
    });
}

/// Update `collab.shared_cell_generation` (or stage pending outbox coverage when chunks exceed
/// the single-frame drain budget) during a `PostCommitSync` scope.
pub(crate) fn finish_delegated_post_commit_sync_step(
    doc_uid: u64,
    doc_gen: u64,
    net: Option<&net::Net>,
    collab: &mut DocCollabState,
    sent_cell_ops: bool,
) {
    DELEGATED_COMMIT_SCOPE.with(|slot| {
        let Some(DelegatedCommitScope::PostCommitSync {
            eligible,
            armed: true,
            sent_cell_ops: prev_cell_ops,
            doc_uid: scope_uid,
            expected_gen,
            prev_shared_gen,
        }) = slot.get()
        else {
            return;
        };
        if !eligible || scope_uid != doc_uid || expected_gen != doc_gen {
            return;
        }
        let total_cell_ops = prev_cell_ops || sent_cell_ops;
        let cell_ack_ready = !total_cell_ops || collab.peer.is_some();
        if !cell_ack_ready
            || !(is_live_collab_guest_session(net, collab) || awaits_rejoin(net, collab))
        {
            collab.shared_cell_generation = prev_shared_gen;
            collab.outbox.clear_pending_delegated_coverage();
            slot.set(Some(DelegatedCommitScope::PostCommitSync {
                eligible: false,
                armed: true,
                sent_cell_ops: total_cell_ops,
                doc_uid: scope_uid,
                expected_gen,
                prev_shared_gen,
            }));
            return;
        }
        if !collab.outbox.is_empty() {
            // Do not falsely mark `shared_cell_generation` covered until queued chunks drain;
            // stage pending coverage on `outbox` so draining promotes it cleanly.
            collab.shared_cell_generation = prev_shared_gen;
        }
        let ok = certify_delegated_edit(doc_uid, doc_gen, net, collab, total_cell_ops);
        slot.set(Some(DelegatedCommitScope::PostCommitSync {
            eligible: ok,
            armed: true,
            sent_cell_ops: total_cell_ops,
            doc_uid: scope_uid,
            expected_gen,
            prev_shared_gen,
        }));
    });
}

/// 目标文档是否必须由宿主执行原位保存（禁止访客断线/切标签后直接覆写共享原文件）。
pub(crate) fn doc_shared_source_requires_host(
    doc_uid: u64,
    wb_path: Option<&PathBuf>,
    net: Option<&net::Net>,
    tasks: &DocumentTasks,
    collab: &DocCollabState,
) -> bool {
    net.is_none_or(|n| !n.hosting)
        && (tasks.autosave_after_detach == Some(false)
            || is_doc_shared_client_source(doc_uid, wb_path, collab))
}

/// 当前未连入协作的文档是否因检测到他人在主持协作而禁止自动直写覆盖原文件。
pub(crate) fn doc_foreign_host_blocks_direct_save(
    wb_path: Option<&PathBuf>,
    net: Option<&net::Net>,
    tasks: &DocumentTasks,
    collab: &DocCollabState,
) -> bool {
    net.is_none()
        && (tasks.foreign_host_autosave_paused_for(wb_path)
            || collab.foreign_host_for_path(wb_path).is_some())
}

/// 顶部自动保存开关、顶部共享胶囊与底部状态栏共享的单一协作保存状态真源。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CollabSaveStatus {
    LocalStandalone,
    Discovering,
    BlockedByForeignHost {
        user: String,
        host: String,
        dirty: bool,
        firewalled: bool,
    },
    DetachedSharedSource {
        dirty: bool,
    },
    Hosting {
        peers: usize,
        dirty: bool,
    },
    GuestDisconnected {
        dirty: bool,
    },
    GuestSyncing,
    GuestSyncedUnsyncedLocal,
    GuestSyncedWaitingHostSave {
        requesting_save: bool,
        last_saved_hhmm: Option<(u8, u8)>,
    },
    GuestSyncedHostSaved {
        last_saved_hhmm: Option<(u8, u8)>,
    },
}

/// 统一计算当前文档的协作与保存状态真源。
pub(crate) fn compute_collab_save_status(
    doc_uid: u64,
    doc_gen: u64,
    wb: &Workbook,
    net: Option<&net::Net>,
    tasks: &DocumentTasks,
    collab: &DocCollabState,
) -> CollabSaveStatus {
    if let Some(n) = net {
        if n.hosting {
            if collab.room_lost {
                return CollabSaveStatus::GuestDisconnected { dirty: wb.dirty };
            }
            return CollabSaveStatus::Hosting {
                peers: collab.peers_list.len().max(1),
                dirty: wb.dirty,
            };
        }
        if collab.room_lost || (!n.is_live() && collab.joined_doc) {
            return CollabSaveStatus::GuestDisconnected { dirty: wb.dirty };
        }
        if !n.is_live()
            || !collab.joined_doc
            || collab.in_snapshot
            || !collab.outbox.is_empty()
            || n.has_unconfirmed_guest_edits()
            || !collab.shift_intro.pending_pivot_sync.is_empty()
        {
            return CollabSaveStatus::GuestSyncing;
        }
        if wb.dirty && !doc_host_receipt_covers_workbook(doc_uid, doc_gen, wb, collab) {
            return CollabSaveStatus::GuestSyncedUnsyncedLocal;
        }
        if wb.dirty || collab.delegated_save_pending.is_some() {
            return CollabSaveStatus::GuestSyncedWaitingHostSave {
                requesting_save: collab.delegated_save_pending.is_some(),
                last_saved_hhmm: collab.last_host_saved_hhmm,
            };
        }
        return CollabSaveStatus::GuestSyncedHostSaved {
            last_saved_hhmm: collab.last_host_saved_hhmm,
        };
    }

    if collab.room_lost {
        return CollabSaveStatus::GuestDisconnected { dirty: wb.dirty };
    }

    if let Some(block) = collab.foreign_host_for_path(wb.path.as_ref()) {
        let pause = tasks
            .foreign_host_autosave_paused_for(wb.path.as_ref())
            .then(|| tasks.autosave_paused_for_foreign_host.as_deref())
            .flatten();
        let user = if !block.user.is_empty() {
            block.user.clone()
        } else if let Some(u) = pause.map(|p| p.user.as_str()).filter(|s| !s.is_empty()) {
            u.to_string()
        } else {
            collab.remote_editor.clone().unwrap_or_default()
        };
        let host = if !block.host.is_empty() {
            block.host.clone()
        } else {
            pause.map(|p| p.host.clone()).unwrap_or_default()
        };
        return CollabSaveStatus::BlockedByForeignHost {
            user,
            host,
            dirty: wb.dirty,
            firewalled: block.reason == ForeignHostBlockReason::Firewalled
                || collab.fw_blocked_peer.is_some(),
        };
    }

    if tasks.foreign_host_autosave_paused_for(wb.path.as_ref())
        && let Some(pause) = tasks.autosave_paused_for_foreign_host.as_deref()
    {
        let user = if !pause.user.is_empty() {
            pause.user.clone()
        } else {
            collab.remote_editor.clone().unwrap_or_default()
        };
        return CollabSaveStatus::BlockedByForeignHost {
            user,
            host: pause.host.clone(),
            dirty: wb.dirty,
            firewalled: collab.fw_blocked_peer.is_some(),
        };
    }

    if doc_shared_source_requires_host(doc_uid, wb.path.as_ref(), net, tasks, collab) {
        return CollabSaveStatus::DetachedSharedSource { dirty: wb.dirty };
    }

    if collab.awaiting_initial_discovery
        || collab
            .pending_host_start
            .as_ref()
            .is_some_and(|p| p.doc_uid == doc_uid)
    {
        return CollabSaveStatus::Discovering;
    }

    CollabSaveStatus::LocalStandalone
}

/// 目标文档是否仅包含已发送给协作房间的修改。其中的透视表修改可能仍在等待主持人确认
/// （见 `pending_pivot_sync`），确认前不算已保存。
pub(crate) fn doc_only_shared_cell_edits(
    doc_uid: u64,
    doc_gen: u64,
    wb: &Workbook,
    collab: &DocCollabState,
) -> bool {
    !wb.dirty || collab.shared_cell_generation == Some((doc_uid, doc_gen))
}

/// 校验目标文档（活动或后台标签）的全部改动是否已被宿主保存回执覆盖。
pub(crate) fn doc_host_receipt_covers_workbook(
    doc_uid: u64,
    doc_gen: u64,
    wb: &Workbook,
    collab: &DocCollabState,
) -> bool {
    !wb.dirty
        || (collab.shift_intro.pending_pivot_sync.is_empty()
            && doc_room_has_every_edit(doc_uid, doc_gen, wb, collab))
}

/// 目标文档的全部改动是否都已发到协作房间。与保存回执的区别仅在于：等待主持人确认的
/// 透视表修改也算已发出，它们被拒绝或丢失时由 `drop_pending_pivots` 撤回。
pub(crate) fn doc_room_has_every_edit(
    doc_uid: u64,
    doc_gen: u64,
    wb: &Workbook,
    collab: &DocCollabState,
) -> bool {
    let pivots_covered = !collab.shift_intro.pending_pivot_sync.is_empty()
        || collab.shift_intro.synced_pivots_digest
        == Some(sheetcore::pivot_sync::pivots_digest(wb))
        || (!wb.pivots.iter().any(|p| p.needs_rebuild(wb))
            && wb.pivots_removed_parts.is_empty()
            && wb.pivot_calc_fields.is_empty()
            && wb.pivot_shifts.is_empty());
    let names_covered = !wb.names_dirty
        || collab
            .synced_names
            .as_ref()
            .is_some_and(|(uid, names, hidden)| {
                *uid == doc_uid && *names == wb.names && *hidden == wb.hidden_names
            });
    let wb_protection_covered = !(wb.protection_dirty || wb.file_sharing_dirty)
        || collab
            .synced_wb_protection
            .as_deref()
            .is_some_and(|(uid, prot, sharing)| {
                *uid == doc_uid
                    && *prot == wb.protection
                    && sheetcore::file_sharing::FileSharing::same_policy_opt(
                        wb.file_sharing.as_ref(),
                        sharing.as_ref(),
                    )
            });
    let encryption_covered = wb.encryption.as_ref().map(|e| (&e.password, e.spin))
        == wb.source_encryption.as_ref().map(|e| (&e.password, e.spin))
        || (wb.encryption.is_none() && collab.synced_open_password_cleared == Some(doc_uid));
    let links_covered = match collab.synced_external_links.as_ref() {
        Some((uid, links, removed)) => {
            *uid == doc_uid && *links == wb.links && *removed == wb.links_removed
        }
        None => !wb.links.iter().any(|l| l.refreshed) && !wb.links_removed,
    };
    let sources_covered = match collab.synced_external_sources.as_ref() {
        Some((uid, sources)) => *uid == doc_uid && *sources == wb.sources,
        None => true,
    };
    !wb.dirty
        || (doc_only_shared_cell_edits(doc_uid, doc_gen, wb, collab)
            && names_covered
            && pivots_covered
            && wb_protection_covered
            && wb.chart_edits.is_empty()
            && links_covered
            && sources_covered
            && encryption_covered
            && !wb.sheets.iter().any(|sh| {
                let layout_synced = collab
                    .synced_layout_revs
                    .get(&(doc_uid, sh.identity))
                    .is_some_and(|&rev| rev == sheet_layout_revs(sh));
                let tables_synced = (!sh.tables_dirty && !sh.filter_dirty)
                    || collab
                        .synced_tables
                        .get(&(doc_uid, sh.identity))
                        .is_some_and(|(tables, filter, hidden)| {
                            *tables == sh.tables
                                && *filter == sh.filter
                                && *hidden == sh.hidden_rows
                        });
                let dv_synced = !sh.dv_dirty
                    || collab
                        .synced_validations
                        .get(&(doc_uid, sh.identity))
                        .is_some_and(|dv| *dv == sh.dv);
                let cf_synced = !sh.cf_dirty
                    || collab
                        .synced_cf
                        .get(&(doc_uid, sh.identity))
                        .is_some_and(|cf| *cf == sh.cf);
                let struct_meta = collab.synced_structural_meta.get(&(doc_uid, sh.identity));
                let row_styles_synced = !sh.row_styles_dirty
                    || struct_meta.is_some_and(|m| m.covers_row_styles(sh));
                let col_styles_synced = !sh.col_styles_dirty
                    || struct_meta.is_some_and(|m| m.covers_col_styles(sh));
                let freeze_synced = !sh.freeze_dirty
                    || struct_meta.is_some_and(|m| m.covers_freeze(sh));
                let page_synced = !sh.page_dirty
                    || struct_meta.is_some_and(|m| m.covers_page(sh));
                let ignored_errors_synced = !sh.ignored_errors_dirty
                    || struct_meta.is_some_and(|m| m.covers_ignored_errors(sh));
                let charts_synced = !sh.charts_dirty
                    || struct_meta.is_some_and(|m| m.covers_charts(sh));
                let sparklines_synced = !sh.sparklines_dirty
                    || struct_meta.is_some_and(|m| m.covers_sparklines(sh));
                let pictures_synced = !sh.pictures_dirty
                    || struct_meta.is_some_and(|m| m.covers_pictures(sh));
                let textboxes_synced = !sh.textboxes_dirty
                    || struct_meta.is_some_and(|m| m.covers_textboxes(sh));
                let foreign_anchors_synced = !sh.foreign_anchors_dirty
                    || struct_meta.is_some_and(|m| m.covers_foreign_anchors(sh));
                let visibility_synced = !sh.hidden_dirty
                    || struct_meta.is_some_and(|m| m.covers_visibility(sh));
                let tab_color_synced = !sh.tab_color_dirty
                    || struct_meta.is_some_and(|m| m.covers_tab_color(sh));
                let protection_synced = !sh.protect_dirty
                    || struct_meta.is_some_and(|m| m.covers_protection(sh));
                let protected_ranges_synced = !sh.protected_ranges_dirty
                    || struct_meta.is_some_and(|m| m.covers_protected_ranges(sh));
                let scenarios_synced = !sh.scenarios_dirty
                    || struct_meta.is_some_and(|m| m.covers_scenarios(sh));
                let sheet_view_synced = !sh.view_dirty
                    || struct_meta.is_some_and(|m| m.covers_sheet_view(sh));
                let outline_pr_synced = !sh.outline_pr_dirty
                    || struct_meta.is_some_and(|m| m.covers_outline_pr(sh));
                let arrays_synced = struct_meta.is_none_or(|m| m.covers_arrays(sh));
                !page_synced
                    || !pictures_synced
                    || !col_styles_synced
                    || !row_styles_synced
                    || !cf_synced
                    || !dv_synced
                    || !freeze_synced
                    || (sh.layout_dirty && !layout_synced)
                    || !scenarios_synced
                    || !ignored_errors_synced
                    || !outline_pr_synced
                    || !arrays_synced
                    || !tables_synced
                    || !charts_synced
                    || !tab_color_synced
                    || !protection_synced
                    || !protected_ranges_synced
                    || !sheet_view_synced
                    || ((sh.notes_dirty || sh.rich_dirty || sh.hyperlinks_dirty)
                        && !collab
                            .synced_record_metadata
                            .get(&(doc_uid, sh.identity))
                            .is_some_and(|m| m.covers(sh)))
                    || !sparklines_synced
                    || !textboxes_synced
                    || !foreign_anchors_synced
                    || !visibility_synced
            }))
}

/// 为活动或后台宿主文档提取保存水位回执快照信息 `(session_id, peer_clock, watermark_cursor)`。
pub(crate) fn doc_save_host_info(
    net: Option<&net::Net>,
    collab: &DocCollabState,
) -> Option<(String, u64, Option<(u64, usize)>)> {
    net.filter(|n| n.hosting).map(|n| {
        let clock = collab.peer.as_ref().map_or(0, |p| p.clock);
        let cursor = n.note_save_snapshot(clock);
        (n.session_id.clone(), clock, cursor)
    })
}

/// Compute a fast `O(sheets + names + pivots)` mutation fingerprint across all workbook
/// revisions and coordinate-participant counters so Host's single-slot `CheckRoomTx`
/// prepare cache detects ANY intervening local or remote edit before reusing a prepared
/// `AxisStructuralPatch`.
pub(crate) fn workbook_mutation_fingerprint(
    wb: &Workbook,
    peer_clock: u64,
    applied_seq: u64,
    last_struct_rev: usize,
) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mix = |h: &mut u64, v: u64| {
        *h ^= v;
        *h = h.wrapping_mul(0x0000_0100_0000_01b3);
    };
    let mix_bytes = |h: &mut u64, bytes: &[u8]| {
        mix(h, bytes.len() as u64);
        for chunk in bytes.chunks(8) {
            let mut buf = [0u8; 8];
            buf[..chunk.len()].copy_from_slice(chunk);
            mix(h, u64::from_le_bytes(buf));
        }
    };
    mix(&mut h, wb.coord_epoch());
    mix(
        &mut h,
        u64::from(wb.dirty)
            | (u64::from(wb.precision_as_displayed) << 1)
            | (u64::from(wb.calc_iterate) << 2)
            | (u64::from(wb.calc_manual) << 3)
            | (u64::from(wb.date_system.is_1904()) << 4),
    );
    mix(&mut h, peer_clock);
    mix(&mut h, applied_seq);
    mix(&mut h, last_struct_rev as u64);
    mix(&mut h, wb.styles.len() as u64);
    mix(&mut h, wb.cell_images.len() as u64);
    mix(&mut h, wb.cell_image_catalog.len() as u64);
    mix(&mut h, wb.biff8_row_ops.len() as u64);
    mix(&mut h, wb.sources.len() as u64);
    mix(&mut h, wb.names.len() as u64);
    for (name, scope, formula) in &wb.names {
        mix_bytes(&mut h, name.as_bytes());
        mix(&mut h, scope.map_or(u64::MAX, |i| i as u64));
        mix_bytes(&mut h, formula.as_bytes());
    }
    mix(&mut h, wb.pivots.len() as u64);
    for p in &wb.pivots {
        mix(&mut h, p.target_sheet as u64);
        mix(&mut h, (u64::from(p.rect.0) << 32) | u64::from(p.rect.1));
        mix(&mut h, (u64::from(p.rect.2) << 32) | u64::from(p.rect.3));
    }
    mix(&mut h, wb.external_pivots.len() as u64);
    for ep in &wb.external_pivots {
        mix(&mut h, ep.sheet_id);
        mix(&mut h, (u64::from(ep.rect.0) << 32) | u64::from(ep.rect.1));
        mix(&mut h, (u64::from(ep.rect.2) << 32) | u64::from(ep.rect.3));
    }
    mix(&mut h, wb.sheets.len() as u64);
    for sh in &wb.sheets {
        mix(&mut h, sh.identity);
        mix_bytes(&mut h, sh.name.as_bytes());
        mix(&mut h, sh.cell_revision());
        mix(&mut h, sh.formula_revision());
        mix(&mut h, sh.display_style_revision());
        mix(&mut h, sh.coordinate_revision());
        mix(&mut h, sh.merges_revision());
        mix(&mut h, sh.cols.revision());
        mix(&mut h, sh.rows.revision());
        mix(&mut h, sh.hidden_rows.revision());
        mix(&mut h, sh.hidden_rows_user.revision());
        mix(&mut h, sh.hidden_cols.revision());
        mix(&mut h, sh.row_styles.len() as u64);
        mix(&mut h, sh.col_styles.len() as u64);
        mix(&mut h, sh.row_levels.len() as u64);
        mix(&mut h, sh.col_levels.len() as u64);
        mix(&mut h, sh.notes.len() as u64);
        mix(&mut h, sh.threads.len() as u64);
        mix(&mut h, sh.rich.len() as u64);
        mix(&mut h, sh.hyperlinks.len() as u64);
        mix(&mut h, sh.ignored_errors.len() as u64);
        mix(&mut h, sh.dynamic_formula_declarations().len() as u64);
        mix(&mut h, sh.spilled.len() as u64);
        mix(&mut h, sh.spill_shapes.len() as u64);
        mix(&mut h, sh.arrays.len() as u64);
        for &(anchor, rect) in &sh.arrays {
            mix(&mut h, (u64::from(anchor.row) << 32) | u64::from(anchor.col));
            mix(&mut h, (u64::from(rect.0) << 32) | u64::from(rect.1));
            mix(&mut h, (u64::from(rect.2) << 32) | u64::from(rect.3));
        }
        mix(&mut h, sh.tables.len() as u64);
        for t in &sh.tables {
            mix(&mut h, (u64::from(t.range.0) << 32) | u64::from(t.range.1));
            mix(&mut h, (u64::from(t.range.2) << 32) | u64::from(t.range.3));
            mix(
                &mut h,
                u64::from(t.header_row) | (u64::from(t.totals_row) << 1),
            );
        }
        if let Some(f) = &sh.filter {
            mix(&mut h, (u64::from(f.range.0) << 32) | u64::from(f.range.1));
            mix(&mut h, (u64::from(f.range.2) << 32) | u64::from(f.range.3));
            mix(
                &mut h,
                (f.allows.len() as u64)
                    ^ ((f.criteria.len() as u64) << 16)
                    ^ ((f.date_groups.len() as u64) << 32)
                    ^ ((f.color_filters.len() as u64) << 48),
            );
        }
        if let Some(p) = &sh.protection {
            use sheetcore::protection::ProtOp;
            let pbits: u64 = u64::from(p.sheet)
                | (u64::from(p.can(ProtOp::InsertRows)) << 1)
                | (u64::from(p.can(ProtOp::DeleteRows)) << 2)
                | (u64::from(p.can(ProtOp::InsertColumns)) << 3)
                | (u64::from(p.can(ProtOp::DeleteColumns)) << 4)
                | (u64::from(p.can(ProtOp::Sort)) << 5)
                | (u64::from(p.can(ProtOp::FormatCells)) << 6)
                | (u64::from(p.can(ProtOp::FormatColumns)) << 7)
                | (u64::from(p.can(ProtOp::EditObjects)) << 8);
            mix(&mut h, pbits);
        }
        mix(&mut h, sh.cf.blocks.len() as u64);
        mix(&mut h, sh.dv.len() as u64);
        mix(&mut h, sh.charts.len() as u64);
        mix(&mut h, sh.pictures.len() as u64);
        mix(&mut h, sh.textboxes.len() as u64);
        mix(&mut h, sh.sparklines.len() as u64);
        mix(&mut h, sh.foreign_anchors.len() as u64);
        mix(&mut h, sh.display_shapes.len() as u64);
        mix(&mut h, sh.scenarios.len() as u64);
        mix(&mut h, sh.protected_ranges.len() as u64);
        if let Some((fr, fc)) = sh.freeze {
            mix(&mut h, (1u64 << 63) | (u64::from(fr) << 32) | u64::from(fc));
        } else {
            mix(&mut h, 0);
        }
        let flags: u64 = u64::from(sh.edited)
            | (u64::from(sh.styles_dirty) << 1)
            | (u64::from(sh.col_styles_dirty) << 2)
            | (u64::from(sh.row_styles_dirty) << 3)
            | (u64::from(sh.merges_dirty) << 4)
            | (u64::from(sh.cf_dirty) << 5)
            | (u64::from(sh.dv_dirty) << 6)
            | (u64::from(sh.notes_dirty) << 7)
            | (u64::from(sh.threads_dirty) << 8)
            | (u64::from(sh.rich_dirty) << 9)
            | (u64::from(sh.hyperlinks_dirty) << 10)
            | (u64::from(sh.layout_dirty) << 11)
            | (u64::from(sh.filter_dirty) << 12)
            | (u64::from(sh.filter.is_some()) << 13)
            | (u64::from(sh.protection.is_some()) << 14)
            | (u64::from(sh.protect_dirty) << 15)
            | (u64::from(sh.protected_ranges_dirty) << 16)
            | (u64::from(sh.tables_dirty) << 17)
            | (u64::from(sh.charts_dirty) << 18)
            | (u64::from(sh.pictures_dirty) << 19)
            | (u64::from(sh.textboxes_dirty) << 20)
            | (u64::from(sh.sparklines_dirty) << 21)
            | (u64::from(sh.foreign_anchors_dirty) << 22)
            | (u64::from(sh.scenarios_dirty) << 23)
            | (u64::from(sh.page_dirty) << 24)
            | (u64::from(sh.freeze_dirty) << 25)
            | (u64::from(sh.ignored_errors_dirty) << 26)
            | (u64::from(sh.outline_summary_below) << 27)
            | (u64::from(sh.outline_summary_right) << 28)
            | (u64::from(sh.outline_pr_dirty) << 29);
        mix(&mut h, flags);
    }
    h
}

/// Single-slot Host-local cache for a just-prepared or just-validated `RoomTxPatch`
/// (`AxisStructural` Forward/Undo/Redo and `ConditionalPaste` Forward/Undo/Redo),
/// stored per-document inside `ShiftIntro` (M9 bounded = 1 slot per doc).
///
/// Reused only when the immediate loopback `NetEvent::CheckRoomTx` (or inline
/// `queue_room_paste` self-check) comes from the same site and phase with the exact
/// same `Arc<RoomTxPatch>` instance and matching `doc_uid`, `doc_gen`, `coord_epoch`,
/// and `sheet_revs_fingerprint`, proving `wb` is bit-identical to when the patch was
/// just prepared/validated. Live locks and `deps_pending` are ALWAYS re-checked.
pub(crate) struct HostValidatedRoomTxCache {
    pub(crate) tx_id: u64,
    pub(crate) site: u32,
    pub(crate) phase: sheetcore::sync::CellShiftPhase,
    pub(crate) doc_uid: u64,
    pub(crate) doc_gen: u64,
    pub(crate) coord_epoch: u64,
    pub(crate) sheet_revs_fingerprint: u64,
    pub(crate) patch: std::sync::Arc<sheetcore::tx::RoomTxPatch>,
}

impl HostValidatedRoomTxCache {
    pub(crate) fn matches_request(
        &self,
        site: u32,
        phase: sheetcore::sync::CellShiftPhase,
        doc_uid: u64,
        doc_gen: u64,
        coord_epoch: u64,
        sheet_revs_fingerprint: u64,
        incoming: &std::sync::Arc<sheetcore::tx::RoomTxPatch>,
    ) -> bool {
        self.tx_id != 0
            && self.site == site
            && self.phase == phase
            && self.doc_uid == doc_uid
            && self.doc_gen == doc_gen
            && self.coord_epoch == coord_epoch
            && self.sheet_revs_fingerprint == sheet_revs_fingerprint
            && std::sync::Arc::ptr_eq(&self.patch, incoming)
    }

    pub(crate) fn matches_ptr(
        &self,
        site: u32,
        phase: sheetcore::sync::CellShiftPhase,
        doc_uid: u64,
        doc_gen: u64,
        coord_epoch: u64,
        sheet_revs_fingerprint: u64,
        incoming: &sheetcore::tx::RoomTxPatch,
    ) -> bool {
        self.tx_id != 0
            && self.site == site
            && self.phase == phase
            && self.doc_uid == doc_uid
            && self.doc_gen == doc_gen
            && self.coord_epoch == coord_epoch
            && self.sheet_revs_fingerprint == sheet_revs_fingerprint
            && std::ptr::eq(
                std::sync::Arc::as_ptr(&self.patch),
                incoming as *const sheetcore::tx::RoomTxPatch,
            )
    }
}

/// 启动独立的 CELLAN 进程窗口（不带文件参数时 `single_instance` 自动进入 `Role::Standalone`，
/// 方便用户双窗并排对照或同时打开不同工作区）。
pub(crate) fn spawn_new_window() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("无法获取程序路径：{e}"))?;
    std::process::Command::new(exe)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("启动新窗口失败：{e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doc_session::{DocCore, DocState};

    #[test]
    fn tab_collab_badge_distinguishes_hosting_guest_and_disconnected() {
        assert_eq!(tab_collab_badge(None, false, 0), TabCollabBadge::None);
        assert_eq!(tab_collab_badge(None, true, 0), TabCollabBadge::Disconnected);
        assert_eq!(
            TabCollabBadge::Hosting { peers: 3 }.tooltip_suffix(false).as_deref(),
            Some("正在共享 · 3 人在线")
        );
        assert_eq!(
            TabCollabBadge::Guest { peers: 2 }.tooltip_suffix(true).as_deref(),
            Some("Collaborating · 2 online")
        );
        assert_eq!(
            TabCollabBadge::Disconnected.tooltip_suffix(false).as_deref(),
            Some("协作已断开")
        );
    }

    #[test]
    fn parked_tab_delegated_save_and_failover_predicates_work_on_doc_session() {
        let mut wb = Workbook::new_blank();
        let path = PathBuf::from(r"\\server\share\budget.xlsx");
        wb.path = Some(path.clone());
        let mut state = DocState::new_for_blank(&wb);
        state.collab.shared_client_source = Some((42, path));
        state.collab.room_lost = true;
        state.collab.auto_share = true;
        let mut doc = DocSession {
            title: "budget.xlsx".into(),
            core: DocCore {
                wb,
                undo: sheetcore::undo::UndoStack::new(),
                sheet_idx: 0,
                sel: (0, 0),
                sel_end: (0, 0),
                doc_gen: 1,
                doc_uid: 42,
                tasks: Box::default(),
                net: None,
            },
            state: Box::new(state),
        };
        assert!(!parked_tab_needs_repaint(&doc));
        doc.state.collab.failover_retry_at =
            Some(std::time::Instant::now() + std::time::Duration::from_millis(200));
        assert!(parked_tab_needs_repaint(&doc));
        doc.state.collab.failover_retry_at = None;
        assert!(doc_shared_source_requires_host(
            doc.core.doc_uid,
            doc.core.wb.path.as_ref(),
            doc.core.net.as_ref(),
            &doc.core.tasks,
            &doc.state.collab,
        ));
        assert!(!parked_tab_needs_failover_monitor(&doc));
        // L1: parked tab that lost its host lease (host_resume = Some) MUST stay monitored
        // until it resumes or confirms disk_changed.
        doc.state.collab.room_lost = false;
        let resume_path = doc.core.wb.path.clone().unwrap();
        doc.state.collab.host_resume = Some(crate::doc_session::HostResume::new(resume_path));
        assert!(parked_tab_awaits_host_resume(&doc));
        assert!(parked_tab_needs_failover_monitor(&doc));
        doc.state.collab.host_resume.as_mut().unwrap().disk_changed = true;
        assert!(!parked_tab_awaits_host_resume(&doc));
        assert!(!parked_tab_needs_failover_monitor(&doc));
    }

    #[test]
    fn shared_record_metadata_and_axis_styles_keep_granular_unsynced_isolation() {
        let mut wb = Workbook::new_blank();
        wb.dirty = true;
        let doc_uid = 77u64;
        let doc_gen = 5u64;
        let mut collab = DocCollabState::new_blank();
        preserve_shared_cell_generation(doc_uid, doc_gen, &mut collab);

        // 1. Unsynced local deletion-to-empty of hyperlinks (`hyperlinks_dirty == true`, empty map):
        //    a subsequent synced remote Note MUST NOT mask the unsynced hyperlink deletion.
        wb.sheets[0].hyperlinks_dirty = true;
        let (notes_ok, _, hyperlinks_ok) =
            sheet_record_metadata_covered(doc_uid, &wb.sheets[0], &collab);
        assert!(notes_ok);
        assert!(!hyperlinks_ok);

        wb.sheets[0].notes.insert(
            sheetcore::CellRef::new(0, 0),
            sheetcore::notes::Note {
                r: 0,
                c: 0,
                author: "Host".into(),
                text: "synced-note".into(),
            },
        );
        wb.sheets[0].notes_dirty = true;
        mark_sheet_notes_synced(doc_uid, &wb.sheets[0], &mut collab, notes_ok);
        assert!(
            !doc_host_receipt_covers_workbook(doc_uid, doc_gen, &wb, &collab),
            "syncing notes must never mask an unsynced local hyperlink deletion"
        );

        // Once hyperlinks are also synced, coverage succeeds.
        mark_sheet_hyperlinks_synced(doc_uid, &wb.sheets[0], &mut collab, true);
        assert!(doc_host_receipt_covers_workbook(doc_uid, doc_gen, &wb, &collab));

        // 2. Unsynced local row style MUST NOT be masked by a subsequent synced column style.
        let bold = wb.styles.intern(sheetcore::style::CellStyle {
            bold: true,
            ..Default::default()
        });
        let italic = wb.styles.intern(sheetcore::style::CellStyle {
            italic: true,
            ..Default::default()
        });
        wb.sheets[0].set_row_style(2, bold);
        let (row_ok, col_ok) = sheet_axis_styles_covered(doc_uid, &wb.sheets[0], &collab);
        assert!(!row_ok);
        assert!(col_ok);

        wb.sheets[0].set_col_style(1, italic);
        mark_sheet_axis_styles_synced(doc_uid, &wb.sheets[0], &mut collab, row_ok, col_ok);
        assert!(
            !doc_host_receipt_covers_workbook(doc_uid, doc_gen, &wb, &collab),
            "syncing col_styles must never mask an unsynced local row_styles edit"
        );
        mark_sheet_axis_styles_synced(doc_uid, &wb.sheets[0], &mut collab, true, col_ok);
        assert!(doc_host_receipt_covers_workbook(doc_uid, doc_gen, &wb, &collab));
    }

    #[test]
    fn guest_waiting_for_welcome_does_not_busy_spin_active_or_parked_outbox_repaint() {
        use std::time::{Duration, Instant};

        let _env = crate::test_env::TestEnv::new("guest-waiting-welcome-no-spin");
        let ctx = eframe::egui::Context::default();

        let mut host = crate::SheetApp::new_with_context(&ctx, None);
        host.workspace.show_start = false;
        host.workspace.has_open_workbook = true;
        host.app.autosave = false;
        host.app.prefs.autosave = false;
        host.app.prefs.autorecover = false;
        let (host_net, port) = crate::net::host_for_test(1, "Host", "welcome.xlsx", "pw");
        host_net.set_wake_ctx(&ctx);
        host.net = Some(host_net);
        host.doc.collab.peer = Some(sheetcore::sync::Peer::new(1));

        let mut guest = crate::SheetApp::new_with_context(&ctx, None);
        guest.workspace.show_start = false;
        guest.workspace.has_open_workbook = true;
        guest.app.autosave = false;
        guest.app.prefs.autosave = false;
        guest.app.prefs.autorecover = false;
        let guest_net = crate::net::join(
            2,
            "Guest".into(),
            "welcome.xlsx".into(),
            &format!("127.0.0.1:{port}"),
            "pw".into(),
        )
        .unwrap();
        guest_net.set_wake_ctx(&ctx);
        guest.net = Some(guest_net);
        guest.doc.collab.peer = Some(sheetcore::sync::Peer::new(2));

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            host.poll_net();
            guest.poll_net();
            if guest.doc.collab.joined_doc
                && !guest.doc.collab.in_snapshot
                && guest.net.as_ref().is_some_and(|n| n.is_live())
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(guest.doc.collab.joined_doc && !guest.doc.collab.in_snapshot);

        // Simulate Guest reconnecting with queued outbox edits from an earlier session while
        // still waiting for the Host's `Welcome` on the new connection (`waiting_for_welcome == true`).
        let old_session = "guest:prior-epoch-before-reconnect";
        let coord = crate::cell_shift::OutboxCoord::default();
        guest
            .doc
            .collab
            .outbox
            .begin_guest_session(guest.doc_uid, old_session, &coord);
        let op = guest
            .doc
            .collab
            .peer
            .as_mut()
            .unwrap()
            .local_set_shared(
                0,
                0,
                0,
                &sheetcore::Cell {
                    value: sheetcore::Value::Number(123.0),
                    formula: None,
                },
            );
        guest
            .doc
            .collab
            .outbox
            .enqueue_cells(guest.doc_uid, old_session, vec![op.clone()]);
        let live_sid = guest.net.as_ref().unwrap().outbox_session_id();
        assert!(
            guest.doc.collab.outbox.waiting_for_welcome(&live_sid),
            "precondition: guest outbox must be waiting for Welcome on the new session"
        );

        // 1. Active tab predicate must return false -> Phase 2 must NOT request 0ms repaint.
        assert!(
            !has_drainable_pending_outbox(guest.net.as_ref(), &guest.doc.collab),
            "active guest awaiting Welcome must not trigger drainable-outbox busy spin"
        );
        let screen = eframe::egui::Rect::from_min_size(
            eframe::egui::Pos2::ZERO,
            eframe::egui::Vec2::new(800.0, 600.0),
        );
        let mut active_delay = Duration::ZERO;
        for _ in 0..3 {
            let out = ctx.run(
                eframe::egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| {
                    crate::frame_pipeline::update_phase2_floating_dialogs_and_popups(
                        &mut *guest,
                        ctx,
                    );
                },
            );
            active_delay = out.viewport_output[&eframe::egui::ViewportId::ROOT].repaint_delay;
        }
        assert_eq!(
            active_delay,
            Duration::MAX,
            "Phase 2 must not schedule 0ms busy-spin repaint while active guest waits for Welcome"
        );

        // 2. Parked tab predicate must ALSO return false -> Phase 2 must NOT busy-spin.
        guest.open_in_new_tab(PathBuf::new());
        assert_eq!(guest.workspace.tabs.len(), 2);
        let parked_pending = match &guest.workspace.tabs[0] {
            crate::doc_session::TabSlot::Parked(doc) => parked_tab_has_pending_outbox(doc),
            crate::doc_session::TabSlot::Active => panic!("tab 0 should be parked"),
        };
        assert!(
            !parked_pending,
            "parked guest awaiting Welcome must not trigger drainable-outbox busy spin"
        );
        let mut parked_delay = Duration::ZERO;
        for _ in 0..3 {
            let out = ctx.run(
                eframe::egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| {
                    crate::frame_pipeline::update_phase2_floating_dialogs_and_popups(
                        &mut *guest,
                        ctx,
                    );
                },
            );
            parked_delay = out.viewport_output[&eframe::egui::ViewportId::ROOT].repaint_delay;
        }
        assert_eq!(
            parked_delay,
            Duration::MAX,
            "Phase 2 must not schedule 0ms busy-spin repaint while parked guest waits for Welcome"
        );

        // 3. Once Welcome aligns the session, both active and parked tabs report drainable = true
        //    and Phase 2 schedules an immediate `Duration::ZERO` repaint when ops exceed one frame budget.
        let multi_frame_ops: Vec<_> = (0..=crate::collab_outbox::COLLAB_OUTBOX_FRAME_BUDGET)
            .map(|i| {
                let mut item = (*op).clone();
                item.ts += 1 + i as u64;
                std::sync::Arc::new(item)
            })
            .collect();
        if let crate::doc_session::TabSlot::Parked(doc) = &mut guest.workspace.tabs[0] {
            doc.state
                .collab
                .outbox
                .begin_guest_session(doc.core.doc_uid, &live_sid, &coord);
            doc.state
                .collab
                .outbox
                .enqueue_cells(doc.core.doc_uid, &live_sid, multi_frame_ops);
            assert!(!doc.state.collab.outbox.waiting_for_welcome(&live_sid));
            assert!(
                parked_tab_has_pending_outbox(doc),
                "parked guest with aligned session and pending outbox must drain immediately"
            );
        } else {
            panic!("tab 0 should be parked");
        }
        let parked_ready_out = ctx.run(
            eframe::egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                crate::frame_pipeline::update_phase2_floating_dialogs_and_popups(&mut *guest, ctx);
            },
        );
        assert_eq!(
            parked_ready_out.viewport_output[&eframe::egui::ViewportId::ROOT].repaint_delay,
            Duration::ZERO,
            "Phase 2 must immediately wake to drain a parked guest tab once Welcome aligns the session"
        );

        guest.switch_tab(0);
        guest
            .doc
            .collab
            .outbox
            .begin_guest_session(guest.doc_uid, &live_sid, &coord);
        guest
            .doc
            .collab
            .outbox
            .enqueue_cells(guest.doc_uid, &live_sid, vec![op.clone()]);
        assert!(!guest.doc.collab.outbox.waiting_for_welcome(&live_sid));
        assert!(has_drainable_pending_outbox(
            guest.net.as_ref(),
            &guest.doc.collab
        ));

        // 4. Host with pending outbox always drains immediately (never blocked by waiting_for_welcome).
        let host_sid = host.net.as_ref().unwrap().outbox_session_id();
        host.doc
            .collab
            .outbox
            .enqueue_cells(host.doc_uid, &host_sid, vec![op]);
        assert!(has_drainable_pending_outbox(
            host.net.as_ref(),
            &host.doc.collab
        ));

        guest.leave_session();
        host.leave_session();
    }
}
