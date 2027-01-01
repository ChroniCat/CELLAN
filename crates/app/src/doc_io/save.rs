//! 文档保存、后台保存轮询、自动保存、退出保存队列与宿主保存回执（M2-4b）。

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use eframe::egui;
use sheetcore::Workbook;

use crate::audit_ui;
use crate::doc_session::TabSlot;
use crate::document_sign_ui;
use crate::document_tasks::{DocumentTasks, JoinStep, MemberJoin, PictureCopy, SaveCalcAdoption};
use crate::recovery;
use crate::session_lock;
use crate::single_instance;
use crate::version_history;
use crate::{NoticeAction, NoticeBanner, NoticeLevel};

use super::pictures::PictureState;
use super::{DocIoHost, sheet_layout_revs, tabs};

/// A successful save invalidates both the open-time digest and any delayed
/// response from that reader. Reuse the save receipt, never reread the path.
fn saved_base_hash(wb: &Workbook, biff: Option<&sheetcore::sync::Biff8SaveReceipt>) -> String {
    biff.map(|receipt| receipt.new_source)
        .or_else(|| wb.shared_disk_digest_for_current_path())
        .map(hex::encode)
        .unwrap_or_default()
}

fn shared_revision(previous: Option<[u8; 32]>, wb: &Workbook) -> Option<sheetcore::sync::OoxmlSaveRevision> {
    if wb.biff8_source.is_some() {
        return None;
    }
    Some(sheetcore::sync::OoxmlSaveRevision {
        previous: previous?,
        saved: wb.shared_disk_digest_for_current_path()?,
    })
}

fn doc_awaiting_collab_discovery(
    wb_path: Option<&PathBuf>,
    net: Option<&crate::net::Net>,
    collab: &crate::doc_session::DocCollabState,
) -> bool {
    wb_path.is_some()
        && net.is_none()
        && collab.auto_share
        && (collab.awaiting_initial_discovery || collab.pending_host_start.is_some())
}

#[cfg(test)]
pub(crate) fn receive_host_save(host: &mut impl DocIoHost, clock: u64) {
    receive_host_save_with_watermark(host, clock, None);
}

#[allow(dead_code)]
pub(crate) fn receive_host_save_with_biff8(
    host: &mut impl DocIoHost,
    clock: u64,
    watermark_seq: Option<u64>,
    biff8_receipt: Option<sheetcore::sync::Biff8SaveReceipt>,
) {
    let acked = host.io_ref().0.net.as_ref().map_or(0, |net| net.acked_op_ts());
    receive_host_save_with_receipts(host, acked, clock, watermark_seq, biff8_receipt, None);
}

pub(crate) fn receive_host_save_with_receipts(
    host: &mut impl DocIoHost,
    acked_op_ts: u64,
    clock: u64,
    watermark_seq: Option<u64>,
    biff8_receipt: Option<sheetcore::sync::Biff8SaveReceipt>,
    ooxml_charts: Option<sheetcore::sync::OoxmlChartSaveReceipt>,
) {
    let mut confirmed_digest = None;
    // Phase A: Keep shared-file BIFF8 peers aligned with the host's updated on-disk `.xls`
    // digest and rebase committed `biff8_row_ops` even when concurrent post-save edits keep
    // `wb.dirty == true` or `wm_ok == false`.
    if host.is_delegated_collab_client()
        && let Some(biff8) = biff8_receipt.as_ref()
    {
        let (c, _) = host.io_mut();
        if !c.tasks.adopting_save_in_flight() && c.wb.biff8_source.is_some() {
            let matches_prev = match biff8.prev_source {
                Some(prev) => c.wb.biff8_source == Some(prev),
                None => c.wb.biff8_source != Some(biff8.new_source),
            };
            if matches_prev {
                let prev_pivots_synced = c.doc.collab.shift_intro.synced_pivots_digest
                    == Some(sheetcore::pivot_sync::pivots_digest(c.wb));
                let committed_ops = biff8.committed_ops();
                sheetcore::model::rebase_biff8_row_ops(
                    &mut c.wb.biff8_row_ops,
                    &committed_ops,
                );
                if !committed_ops.is_empty() {
                    let committed_shifts = sheetcore::model::biff8_row_ops_to_pivot_shifts(
                        &c.wb.sheets,
                        &committed_ops,
                    );
                    sheetcore::model::rebase_pivot_shifts(
                        &mut c.wb.pivot_shifts,
                        &committed_shifts,
                    );
                    let new_pd = sheetcore::pivot_sync::pivots_digest(c.wb);
                    if prev_pivots_synced {
                        c.doc.collab.shift_intro.synced_pivots_digest = Some(new_pd);
                    }
                    c.doc.collab.shift_intro.last_known_pivots_digest = Some(new_pd);
                }
                if c.wb.dirty { confirmed_digest = Some(biff8.new_source); }
                c.wb.biff8_source = Some(biff8.new_source);
                c.doc.collab.wb_base_hash = hex::encode(biff8.new_source);
                c.tasks.autosave_paused_for_format = None;
            } else if c.wb.biff8_source == Some(biff8.new_source)
                && c.doc.collab.wb_base_hash.is_empty()
            {
                c.doc.collab.wb_base_hash = hex::encode(biff8.new_source);
            }
        }
    }
    if host.io_ref().0.doc.collab.outbox.batch_ack_satisfied(acked_op_ts) {
        receive_host_save_with_watermark(host, clock, watermark_seq);
        if let Some(digest) = confirmed_digest {
            // The watermark handler clears dirty only for a covered snapshot.
            host.io_mut().0.wb.confirm_biff8_saved_tabs(digest);
        }
    }
    answer_requested_save(host, acked_op_ts, clock, watermark_seq);
    // Phase B: After host receipt coverage has been checked and dirty flags cleared,
    // stamp persisted OOXML chart `(part, drawing)` and purge `deleted_charts` on guests
    // so subsequent guest edits/deletes/undos and failover takeovers match the saved `.xlsx`.
    // Only clear `content_dirty` when the save watermark actually covered this guest's current
    // state so concurrent post-save edits are never dropped on guest failover.
    // An independent local package owns its chart parts and pending deletions.
    // A receipt for the shared original cannot assign or remove them.
    if let Some(ooxml) = ooxml_charts.as_ref()
        && (host.is_delegated_collab_client() || host.io_ref().0.wb.path.is_none())
    {
        let save_covered = !host.io_ref().0.wb.dirty
            && !host.io_ref().0.tasks.adopting_save_in_flight();
        let (c, _) = host.io_mut();
        if !c.tasks.adopting_save_in_flight() && c.net.as_ref().is_some_and(|n| !n.hosting) {
            let doc_uid = *c.doc_uid;
            let pre_covered: Vec<(u64, bool)> = c
                .wb
                .sheets
                .iter()
                .map(|sh| {
                    let ok = !sh.charts_dirty
                        || c.doc
                            .collab
                            .synced_structural_meta
                            .get(&(doc_uid, sh.identity))
                            .is_some_and(|m| m.covers_charts(sh));
                    (sh.identity, ok)
                })
                .collect();
            if c.wb.apply_ooxml_chart_save_receipt(ooxml, save_covered) {
                for sh in &c.wb.sheets {
                    if sh.charts_dirty
                        && pre_covered
                            .iter()
                            .any(|&(id, ok)| id == sh.identity && ok)
                    {
                        c.doc
                            .collab
                            .synced_structural_meta
                            .entry((doc_uid, sh.identity))
                            .or_default()
                            .charts = Some(sh.charts.clone());
                    }
                }
            }
        }
    }
}

/// Complete the shared save independently of a local copy or newer edits.
fn answer_requested_save(
    host: &mut impl DocIoHost,
    acked_op_ts: u64,
    clock: u64,
    watermark_seq: Option<u64>,
) {
    {
        let (c, _) = host.io_ref();
        let (need_clock, need_wm, need_ack) = c.doc.collab.delegated_save_covers;
        let answered = c.doc.collab.delegated_save_pending.is_some_and(|(uid, _)| uid == c.doc_uid)
            && clock >= need_clock
            && acked_op_ts >= need_ack
            && watermark_seq.unwrap_or(0) >= need_wm.max(
                c.net.as_ref().map_or(0, |n| n.requested_save_watermark()),
            );
        if !answered {
            return;
        }
        if c.wb.path.is_some() && !host.is_delegated_collab_client() {
            // Both orders are possible. A local write may already have cleared
            // dirty, or may still fail. Never adopt the original's state here.
            if !crate::collab_session::is_live_collab_guest_session(c.net.as_ref(), &c.doc.collab) {
                return;
            }
            let (c, _) = host.io_mut();
            c.doc.collab.delegated_save_pending = None;
            c.doc.collab.last_host_saved_hhmm = Some(crate::app_state::local_now_hhmm());
            c.doc.load.clear_notice_tag("shared_original_unsaved");
            if c.tasks.saving.is_none() && !c.wb.dirty {
                *c.status = "原文件已同步保存".into();
            }
            return;
        }
        if !c.wb.dirty || c.tasks.adopting_save_in_flight() {
            return;
        }
    }
    let shared = host.host_receipt_covers_workbook();
    let (c, _) = host.io_mut();
    c.doc.collab.delegated_save_pending = None;
    *c.status = if shared {
        "共享原件已保存，之后的改动尚未保存".into()
    } else {
        "共享原件已保存，本机仍有未同步的改动，请使用「另存为」保留副本".into()
    };
}

pub(crate) fn receive_host_save_with_watermark(
    host: &mut impl DocIoHost,
    clock: u64,
    watermark_seq: Option<u64>,
) {
    let delegated = host.is_delegated_collab_client();
    let uncommitted = host.has_uncommitted_save_input();
    let (c, _) = host.io_ref();
    let was_waiting = c
        .doc
        .collab
        .delegated_save_pending
        .is_some_and(|(uid, _)| uid == c.doc_uid);
    let wm_ok = c
        .net
        .as_ref()
        .is_none_or(|n| n.save_watermark_satisfied(watermark_seq));
    let remote_guest = c.net.as_ref().is_some_and(|n| !n.hosting)
        && !c.doc.collab.room_lost
        && c.doc.collab.joined_doc
        && c.wb.path.is_none();
    let remote_request = remote_guest && was_waiting;
    let peer_covered = c.doc.collab.required_save_clock().is_some_and(|required| required <= clock);
    let receipt_base_ok = wm_ok
        && !c.tasks.adopting_save_in_flight()
        && c.wb.biff8_row_ops.is_empty()
        && peer_covered;
    // An invitation without a local file has no second save destination.
    // A covering receipt from *any* member confirms the same shared original.
    let candidate = (delegated || remote_guest)
        && receipt_base_ok
        && (c.wb.dirty || was_waiting);
    let timestamp_only = !candidate && (delegated || remote_guest) && receipt_base_ok;
    // Skip metadata and pivot comparisons for receipts that cannot affect this
    // guest. An outstanding remote request still needs the negative response.
    if !candidate && !timestamp_only && !(remote_request && wm_ok) {
        return;
    }
    let covers = if timestamp_only && !c.wb.dirty {
        true
    } else {
        host.host_receipt_covers_workbook()
    };
    let (c, _) = host.io_mut();
    if candidate && covers {
        if let Some(net) = c.net.as_ref() {
            net.clear_saved_watermark(watermark_seq);
        }
        let doc_uid = *c.doc_uid;
        for sh in &mut c.wb.sheets {
            if sh.layout_dirty
                && c.doc
                    .collab
                    .synced_layout_revs
                    .get(&(doc_uid, sh.identity))
                    .is_some_and(|&rev| rev == sheet_layout_revs(sh))
            {
                sh.layout_dirty = false;
            }
            if sh.dv_dirty
                && c.doc
                    .collab
                    .synced_validations
                    .get(&(doc_uid, sh.identity))
                    .is_some_and(|dv| *dv == sh.dv)
            {
                sh.dv_dirty = false;
            }
            if sh.cf_dirty
                && c.doc
                    .collab
                    .synced_cf
                    .get(&(doc_uid, sh.identity))
                    .is_some_and(|cf| *cf == sh.cf)
            {
                sh.cf_dirty = false;
            }
            if (sh.tables_dirty || sh.filter_dirty)
                && c.doc
                    .collab
                    .synced_tables
                    .get(&(doc_uid, sh.identity))
                    .is_some_and(|(tables, filter, hidden)| {
                        *tables == sh.tables
                            && *filter == sh.filter
                            && *hidden == sh.hidden_rows
                    })
            {
                sh.tables_dirty = false;
                sh.filter_dirty = false;
            }
            if (sh.notes_dirty || sh.rich_dirty || sh.hyperlinks_dirty)
                && c.doc
                    .collab
                    .synced_record_metadata
                    .get(&(doc_uid, sh.identity))
                    .is_some_and(|m| m.covers(sh))
            {
                sh.notes_dirty = false;
                sh.rich_dirty = false;
                sh.hyperlinks_dirty = false;
            }
            if let Some(sm) = c.doc.collab.synced_structural_meta.get(&(doc_uid, sh.identity)) {
                if sh.row_styles_dirty && sm.covers_row_styles(sh) {
                    sh.row_styles_dirty = false;
                }
                if sh.col_styles_dirty && sm.covers_col_styles(sh) {
                    sh.col_styles_dirty = false;
                }
                if sh.freeze_dirty && sm.covers_freeze(sh) {
                    sh.freeze_dirty = false;
                }
                if sh.page_dirty && sm.covers_page(sh) {
                    sh.page_dirty = false;
                }
                if sh.ignored_errors_dirty && sm.covers_ignored_errors(sh) {
                    sh.ignored_errors_dirty = false;
                }
                if sh.charts_dirty && sm.covers_charts(sh) {
                    sh.charts_dirty = false;
                }
                if sh.sparklines_dirty && sm.covers_sparklines(sh) {
                    sh.sparklines_dirty = false;
                }
                if sh.pictures_dirty && sm.covers_pictures(sh) {
                    sh.pictures_dirty = false;
                }
                if sh.textboxes_dirty && sm.covers_textboxes(sh) {
                    sh.textboxes_dirty = false;
                }
                if sh.foreign_anchors_dirty && sm.covers_foreign_anchors(sh) {
                    sh.foreign_anchors_dirty = false;
                }
                if sh.hidden_dirty && sm.covers_visibility(sh) {
                    sh.hidden_dirty = false;
                }
                if sh.tab_color_dirty && sm.covers_tab_color(sh) {
                    sh.tab_color_dirty = false;
                }
                if sh.protect_dirty && sm.covers_protection(sh) {
                    sh.protect_dirty = false;
                }
                if sh.protected_ranges_dirty && sm.covers_protected_ranges(sh) {
                    sh.protected_ranges_dirty = false;
                }
                if sh.scenarios_dirty && sm.covers_scenarios(sh) {
                    sh.scenarios_dirty = false;
                }
                if sh.view_dirty && sm.covers_sheet_view(sh) {
                    sh.view_dirty = false;
                }
                if sh.outline_pr_dirty && sm.covers_outline_pr(sh) {
                    sh.outline_pr_dirty = false;
                }
            }
        }
        if c.wb.names_dirty
            && c.doc
                .collab
                .synced_names
                .as_ref()
                .is_some_and(|(uid, names, hidden)| {
                    *uid == doc_uid
                        && *names == c.wb.names
                        && *hidden == c.wb.hidden_names
                })
        {
            c.wb.names_dirty = false;
        }
        c.doc
            .collab
            .synced_layout_revs
            .retain(|&(uid, _), _| uid != doc_uid);
        c.doc
            .collab
            .synced_validations
            .retain(|&(uid, _), _| uid != doc_uid);
        c.doc
            .collab
            .synced_cf
            .retain(|&(uid, _), _| uid != doc_uid);
        c.doc
            .collab
            .synced_tables
            .retain(|&(uid, _), _| uid != doc_uid);
        c.doc
            .collab
            .synced_record_metadata
            .retain(|&(uid, _), _| uid != doc_uid);
        c.doc
            .collab
            .synced_structural_meta
            .retain(|&(uid, _), _| uid != doc_uid);
        if (c.wb.protection_dirty || c.wb.file_sharing_dirty)
            && c.doc
                .collab
                .synced_wb_protection
                .as_deref()
                .is_some_and(|(uid, prot, sharing)| {
                    *uid == doc_uid
                        && *prot == c.wb.protection
                        && sheetcore::file_sharing::FileSharing::same_policy_opt(
                            c.wb.file_sharing.as_ref(),
                            sharing.as_ref(),
                        )
                })
        {
            c.wb.protection_dirty = false;
            c.wb.file_sharing_dirty = false;
        }
        if c.wb.encryption.is_none()
            && c.doc.collab.synced_open_password_cleared == Some(doc_uid)
        {
            c.wb.source_encryption = None;
        }
        if c.doc
            .collab
            .synced_wb_protection
            .as_deref()
            .is_some_and(|(uid, _, _)| *uid == doc_uid)
        {
            c.doc.collab.synced_wb_protection = None;
        }
        if c.doc
            .collab
            .synced_calc_settings
            .as_ref()
            .is_some_and(|(uid, _)| *uid == doc_uid)
        {
            c.doc.collab.synced_calc_settings = None;
        }
        if c.doc.collab.synced_open_password_cleared == Some(doc_uid) {
            c.doc.collab.synced_open_password_cleared = None;
        }
        if c.doc
            .collab
            .synced_names
            .as_ref()
            .is_some_and(|(uid, _, _)| *uid == doc_uid)
        {
            c.doc.collab.synced_names = None;
        }
        // A delegated save can replace the disk file without giving this
        // guest its new OOXML digest. Do not re-host under the old file hash.
        c.tasks.base_hash_rx = None;
        if c.wb.biff8_source.is_none() {
            c.doc.collab.wb_base_hash.clear();
        }
        c.wb.dirty = false;
        c.doc.collab.outbox.confirm_saved_batches();
        c.doc.collab.shared_cell_generation = Some((*c.doc_uid, *c.doc_gen));
        c.doc.collab.last_host_saved_hhmm = Some(crate::app_state::local_now_hhmm());
        c.doc.load.clear_notice_tag("shared_original_unsaved");
        if was_waiting {
            c.doc.collab.delegated_save_pending = None;
            *c.status = if uncommitted {
                "共享原件已保存，正在输入的内容还没有保存".into()
            } else if delegated {
                "原文件已同步保存".into()
            } else {
                "共享原件已保存".into()
            };
        }
    } else if timestamp_only && covers {
        c.doc.collab.last_host_saved_hhmm = Some(crate::app_state::local_now_hhmm());
    } else if remote_request && wm_ok && !covers {
        c.doc.collab.delegated_save_pending = None;
        *c.status =
            "共享原件已保存，本机仍有未同步的改动，请使用「另存为」保留副本"
                .into();
    }
}

// RetrySave invokes save(false) on the document. After Save As failed that
// still names the source, so retrying would write to the wrong workbook.
fn save_failure_actions(must_choose_path: bool, foreign_host: bool) -> Vec<(String, NoticeAction)> {
    let mut actions = Vec::new();
    if foreign_host {
        actions.push(("打开协作面板".into(), NoticeAction::ReconnectCollab));
    } else if !must_choose_path {
        actions.push(("重试".into(), NoticeAction::RetrySave));
    }
    actions.push(("另存为".into(), NoticeAction::SaveAs));
    actions
}

fn has_specific_collab_block_banner(load: &crate::doc_session::DocLoadState) -> bool {
    const ROOT_CAUSE_TAGS: &[&str] = &[
        "collab_join_blocked_dirty",
        "collab_fw_blocked",
        "collab_join_denied",
        "collab_lease_lost",
        "collab_conflict",
        "collab_protocol_upgrade",
    ];
    let matches_tag = |banner: &NoticeBanner| {
        banner.tag.is_some_and(|tag| ROOT_CAUSE_TAGS.contains(&tag))
    };
    load.notice.as_ref().is_some_and(matches_tag)
        || load.notice_queue.iter().any(matches_tag)
}

pub(crate) fn format_save_error_detail(wb: &Workbook, error: String) -> String {
    let humanized = crate::document_tasks::humanize_save_error_text(&error);
    let biff_ceiling = error.contains("原包写回只接受")
        || error.contains("原包结构写回只接受")
        || error.contains("工作簿的保护、设置或对象已改变")
        || error.contains("原包无损写回范围")
        || error.contains("外部链接或缓存已改变")
        || error.contains("修改权限设置已改变")
        || error.contains("旧版 .xls 原包写回不支持")
        || error.contains("当前 .xls 原包写回不支持")
        || error.contains("无法原包写回旧版 .xls")
        || error.contains("暂不支持在旧版 .xls")
        || error.contains("超出 BIFF8");
    let already_itemized = error.contains("修改了")
        || error.contains("外部链接")
        || error.contains("定义名称")
        || error.contains("修改权限设置已改变")
        || error.contains("工作表数量已改变")
        || error.contains("计算模式")
        || error.contains("单元格内嵌图片")
        || error.contains("图表属性修改")
        || error.contains("自动筛选")
        || error.contains("超链接")
        || error.contains("超出 BIFF8");
    let mut out = if biff_ceiling && !already_itemized {
        let mut hints: Vec<&'static str> = Vec::new();
        if wb.sheets.iter().any(|sh| sh.filter_dirty) {
            hints.push("自动筛选");
        }
        if wb.sheets.iter().any(|sh| sh.dv_dirty) {
            hints.push("数据验证");
        }
        if wb.sheets.iter().any(|sh| sh.cf_dirty) {
            hints.push("条件格式");
        }
        if wb.sheets.iter().any(|sh| sh.hyperlinks_dirty) {
            hints.push("超链接");
        }
        if wb.sheets.iter().any(|sh| sh.rich_dirty) {
            hints.push("单元格局部富文本");
        }
        if wb.sheets.iter().any(|sh| sh.tab_color_dirty) {
            hints.push("工作表标签颜色");
        }
        if wb.names_dirty {
            hints.push("定义名称");
        }
        if hints.is_empty() {
            format!(
                "{humanized}\n当前操作（如插删列、局部单元格移位或未建模格式/结构修改）超出旧版 .xls 原包写回范围；请点击「另存为」保存为 .xlsx 副本（或按 Ctrl+Z 撤销后重试）。"
            )
        } else {
            format!(
                "{humanized}\n当前 .xls 兼容模式下修改了{}，无法原位写回旧版 .xls；请点击「另存为」保存为 .xlsx 副本（或按 Ctrl+Z 撤销后重试）。",
                hints.join("、")
            )
        }
    } else {
        humanized
    };
    if biff_ceiling && wb.has_biff8_unmodeled_objects() {
        let objs = wb.biff8_unmodeled_objects.join("、");
        if sheetcore::xlsx::has_biff8_only_vba(wb) {
            out.push_str(&format!(
                "\n提示：原 .xls 含有{objs}；旧版二进制 VBA 宏无法直接转存为 .xlsx/.xlsm，如需保留宏请撤销超出 .xls 原包写回范围的改动后直接保存或另存为 .xls。"
            ));
        } else {
            out.push_str(&format!(
                "\n提示：原 .xls 含有{objs}；另存为 .xlsx 仅导出单元格、公式、样式与已建模规则，上述原包对象不会写入新副本（原 .xls 文件不受影响）。"
            ));
        }
    }
    out
}

pub(crate) fn unconfirmed_original_notice(uid: u64, detail: String) -> NoticeBanner {
    NoticeBanner {
        level: NoticeLevel::Warn,
        title: crate::i18n::pick("共享原件尚未确认保存", "Shared original save unconfirmed").into(),
        detail,
        tag: Some("shared_original_unsaved"),
        actions: Vec::new(),
        target_doc_uid: Some(uid),
    }
}

/// Save the shared original from any connected member. The room writer runs
/// the save automatically, in order after edits. Only its receipt means success.
pub(crate) fn request_host_save<H: DocIoHost>(host: &mut H) -> bool {
    let should_drain = {
        let (c, _) = host.io_ref();
        crate::collab_session::is_live_collab_guest_session(c.net.as_ref(), &c.doc.collab)
            && !c.doc.collab.outbox.is_empty()
    };
    if should_drain {
        host.drain_collab_outbox_all();
    }
    let covers = host.host_receipt_covers_workbook();
    let doc_uid = {
        let (c, _) = host.io_mut();
        let Some(net) = c.net.as_ref() else {
            *c.status = "当前未连接协作会话".into();
            return false;
        };
        if net.hosting {
            *c.status = "当前已是协作主持人，请直接按 Ctrl+S 保存".into();
            return false;
        }
        if !crate::collab_session::is_live_collab_guest_session(Some(net), &c.doc.collab) {
            *c.status = "协作连接尚未就绪，原文件未保存。请重连后保存或使用「另存为」保留副本".into();
            return false;
        }
        if !covers || !c.doc.collab.outbox.is_empty() {
            *c.status =
                "当前工作簿含有主持人无法确认的本地改动，请使用「另存为」保留副本".into();
            return false;
        }
        *c.doc_uid
    };
    host.guest_send_audit_attest_before_save();
    let uncommitted = host.has_uncommitted_save_input();
    let (c, _) = host.io_mut();
    if let Some(net) = c.net.as_ref()
        && c.doc.collab.request_host_save(doc_uid, net)
    {
        *c.status = if uncommitted {
            "正在保存共享原件，仅包含已提交的内容，正在输入的内容不会写入"
        } else {
            "正在保存共享原件…"
        }
        .into();
        return true;
    }
    *c.status = "协作连接尚未就绪，原文件未保存。请重连后保存或使用「另存为」保留副本".into();
    false
}

// Copies chosen before a dialog or media fetch must still use a committed
// layout when the writer takes its snapshot. Do not retain the old target.
fn check_copy_layout(host: &mut impl DocIoHost) -> Result<(), String> {
    if !super::open::pivot_action_pending(host) { return Ok(()) }
    let msg = crate::i18n::pick(
        "透视表更改尚未完成，完成后请重新另存副本",
        "A PivotTable change is pending. Save the copy again after it finishes.",
    ).to_owned();
    *host.io_mut().0.status = msg.clone();
    Err(msg)
}

/// 当本机存在未保存改动且原共享文件正由他人主持协作时，引导用户先将本机改动异步另存为本地副本，
/// 副本保存成功后再自动重新加载原文件并加入目标主持人会话（全流程异步不卡 UI，且绝不覆盖原文件）。
pub(crate) fn save_copy_and_join_host<H: DocIoHost>(host: &mut H, addr: String) {
    let owner = host.io_ref().0.doc_uid;
    if host.has_pending_join_input() || !host.finish_pending_edit() || host.io_ref().0.doc_uid != owner {
        return;
    }
    let Some(orig_path) = host.io_ref().0.wb.path.clone() else {
        return;
    };
    if host.io_ref().0.tasks.saving.is_some() {
        *host.io_mut().0.status = "上一次保存还没完成…".into();
        return;
    }
    if host.io_ref().0.tasks.open_rx.is_some() {
        *host.io_mut().0.status = "正在加载或重算，完成后再保存".into();
        return;
    }
    if check_copy_layout(host).is_err() { return }
    let picked = {
        let (c, _) = host.io_ref();
        pick_rescue_copy_path(c.wb, &orig_path)
    };
    let copy_path = match picked {
        Ok(Some(path)) => path,
        Ok(None) => {
            *host.io_mut().0.status = "已取消保存".into();
            return;
        }
        Err(message) => {
            *host.io_mut().0.status = message;
            return;
        }
    };
    if single_instance::same_path_text(&copy_path, &orig_path)
        || sheetcore::xlsx::same_file(&copy_path, &orig_path)
    {
        *host.io_mut().0.status =
            "本地副本不能覆盖正在协作的原文件，请另选其他文件名".into();
        return;
    }
    let confirmed_target = {
        let (c, _) = host.io_ref();
        match sheetcore::xlsx::SaveTarget::prepare_deferred(c.wb, &copy_path) {
            Ok(target) => confirm_bound_export(target)
                .and_then(|t| confirm_biff8_unmodeled_export(c.wb, t)),
            Err(e) => {
                *host.io_mut().0.status = format!("{e:#}");
                return;
            }
        }
    };
    let Some(target) = confirmed_target else {
        *host.io_mut().0.status = "已取消保存".into();
        return;
    };
    let _ = start_rescue_copy_and_join(host, orig_path, target, addr);
}

/// 无需系统原生保存弹窗的测试/直调入口：将当前工作簿异步另存到 `copy_path`，
/// 完成后自动重新加载原文件并加入 `addr` 主持的实时协作会话。
pub(crate) fn save_copy_to_path_and_join_host<H: DocIoHost>(
    host: &mut H,
    copy_path: PathBuf,
    addr: String,
) -> Result<(), String> {
    let owner = host.io_ref().0.doc_uid;
    if host.has_pending_join_input() || !host.finish_pending_edit() || host.io_ref().0.doc_uid != owner {
        return Err("请先完成当前单元格编辑".into());
    }
    let Some(orig_path) = host.io_ref().0.wb.path.clone() else {
        let msg = "当前工作簿尚未保存到原文件".to_string();
        *host.io_mut().0.status = msg.clone();
        return Err(msg);
    };
    if single_instance::same_path_text(&copy_path, &orig_path)
        || sheetcore::xlsx::same_file(&copy_path, &orig_path)
    {
        let msg = "本地副本不能覆盖正在协作的原文件，请另选其他文件名".to_string();
        *host.io_mut().0.status = msg.clone();
        return Err(msg);
    }
    let target = sheetcore::xlsx::SaveTarget::prepare_deferred(host.io_ref().0.wb, &copy_path)
        .map_err(|e| {
            let msg = format!("{e:#}");
            *host.io_mut().0.status = msg.clone();
            msg
        })?;
    start_rescue_copy_and_join(host, orig_path, target, addr)
}

fn pick_rescue_copy_path(wb: &Workbook, orig_path: &Path) -> Result<Option<PathBuf>, String> {
    if let Ok(path) = std::env::var("SC_SAVE_AS")
        && !path.trim().is_empty()
    {
        return Ok(Some(PathBuf::from(path)));
    }
    let biff8_vba = sheetcore::xlsx::has_biff8_only_vba(wb);
    let dialog = crate::native_dialog::FileDialog::new().set_title(crate::i18n::pick(
        "另存本地副本并加入协作",
        "Save Local Copy & Join Collaboration",
    ));
    let dialog = if biff8_vba {
        dialog
            .add_filter("Excel 97-2003 工作簿（保留原宏与对象）", &["xls"])
            .add_filter("Excel 启用宏的工作簿", &["xlsm"])
            .add_filter("Excel 工作簿", &["xlsx"])
    } else if wb.has_vba {
        dialog
            .add_filter("Excel 启用宏的工作簿", &["xlsm"])
            .add_filter("Excel 工作簿", &["xlsx"])
            .add_filter("Excel 97-2003 工作簿", &["xls"])
    } else {
        dialog
            .add_filter("Excel 工作簿", &["xlsx"])
            .add_filter("Excel 启用宏的工作簿", &["xlsm"])
            .add_filter("Excel 97-2003 工作簿", &["xls"])
    };
    let stem = wb.save_file_stem();
    let default_ext = if biff8_vba {
        "xls"
    } else if wb.has_vba {
        "xlsm"
    } else {
        orig_path
            .extension()
            .and_then(|e| e.to_str())
            .filter(|e| {
                e.eq_ignore_ascii_case("xlsx")
                    || e.eq_ignore_ascii_case("xlsm")
                    || e.eq_ignore_ascii_case("xls")
            })
            .unwrap_or("xlsx")
    };
    Ok(dialog
        .set_file_name(format!("{stem}_本地副本.{default_ext}"))
        .save_file())
}

fn start_rescue_copy_and_join<H: DocIoHost>(
    host: &mut H,
    orig_path: PathBuf,
    target: sheetcore::xlsx::SaveTarget,
    addr: String,
) -> Result<(), String> {
    check_copy_layout(host)?;
    let copy = target.path().to_path_buf();
    if host.io_ref().0.tasks.open_rx.is_some() || host.io_ref().0.tasks.saving.is_some()
        || super::open::join_draft_pending(host)
    {
        return Err("请先完成当前编辑、打开或保存".into());
    }
    let active_tab = host.io_ref().0.workspace.active_tab;
    let mut other_paths = other_document_paths(host, active_tab);
    other_paths.push(orig_path.clone());
    if let Some((_, shared_src)) = host.io_ref().0.doc.collab.shared_client_source.as_ref() {
        other_paths.push(shared_src.clone());
    }
    if other_paths
        .iter()
        .any(|p| single_instance::same_path_text(target.path(), p))
    {
        let msg = if single_instance::same_path_text(target.path(), &orig_path) {
            "本地副本不能覆盖正在协作的原文件，请另选其他文件名".to_string()
        } else {
            format!(
                "{} 已由其他标签页打开或正在保存，请选择其他目标",
                target.path().display()
            )
        };
        *host.io_mut().0.status = msg.clone();
        return Err(msg);
    }
    {
        let (c, _) = host.io_mut();
        if media_known_missing(c.wb, c.tasks, &c.doc.collab.media) {
            let msg = "仍有远端图片未同步完成或拉取失败，暂无法另存副本".to_string();
            *host.io_mut().0.status = msg.clone();
            return Err(msg);
        }
    }
    let deps_for_save = host.fresh_deps_for_worker();
    let revision_barrier = host.revision_barrier();
    let (c, a) = host.io_mut();
    H::sync_audit_undo_steps(
        c.wb,
        c.undo,
        &mut c.doc.audit.audit_state,
        a.my_name,
        a.audit_keypair.as_ref(),
    );
    H::prepare_audit_save_ctx(
        c.wb,
        &c.doc.audit.audit_state,
        c.tasks,
        c.net.as_ref(),
        a.my_name,
        a.audit_keypair,
        c.doc.audit.rev.len(),
    );
    c.tasks.revision_barrier = revision_barrier;
    c.tasks.save_backup_prefs = Some(crate::document_tasks::SaveBackupPrefs::from_prefs(a.prefs));
    c.tasks.save_in_room = c.net.is_some();
    if c.net.is_none() && !c.doc.collab.joined_doc {
        c.wb.sync_active_sheet_for_save(*c.sheet_idx);
    }
    match start_document_save_to(
        c.wb,
        c.tasks,
        c.doc.load.load_diag.as_ref(),
        true,
        &other_paths,
        None,
        *c.doc_gen,
        deps_for_save,
        Some(target),
        None,
    ) {
        Ok(msg) => {
            let mut join = MemberJoin::new(
                *c.doc_uid, *c.doc_gen, c.doc, orig_path, Some(copy), addr, JoinStep::Saving,
            );
            c.tasks.manual_save_queued = false;
            c.tasks.save_after_recalc = false;
            c.doc.collab.media.clear_deferred_save();
            *c.status = msg;
            join.submitted_password = host.take_member_password(&join.addr);
            host.io_mut().0.tasks.member_join = Some(join);
            Ok(())
        }
        Err(msg) => {
            *c.status = msg.clone();
            Err(msg)
        }
    }
}

pub(crate) fn save<H: DocIoHost>(host: &mut H, force_dialog: bool) {
    save_with_certificate(host, force_dialog, None);
}

/// Save a Copy exports the committed snapshot. It never changes this tab's
/// identity, clears edits, or sends a receipt for the shared original.
pub(crate) fn save_standalone_copy<H: DocIoHost>(host: &mut H) {
    if !host.finish_pending_edit() || check_copy_layout(host).is_err() {
        return;
    }
    let (c, _) = host.io_mut();
    if c.tasks.saving.is_some() || c.tasks.open_rx.is_some()
        || c.doc.collab.in_snapshot || c.doc.collab.media.has_pending()
        || c.doc.collab.media.failed_count() > 0
    {
        *c.status = crate::i18n::pick("正在同步或保存，请完成后再保存副本", "Wait for sync or saving to finish before saving a copy.").into();
        return;
    }
    let target = match pick_save_path(c.wb, false) {
        Ok(Some(target)) => target,
        Ok(None) => return,
        Err(e) => { *c.status = e; return; }
    };
    if c.wb.lacks_local_open_password() {
        let dlg = super::dialogs::EncryptDialog::export_copy(*c.doc_uid, target);
        *host.security_dialogs_mut().2 = Some(dlg);
    } else {
        export_snapshot(host, target, None);
    }
}

pub(super) fn export_snapshot<H: DocIoHost>(
    host: &mut H,
    target: sheetcore::xlsx::SaveTarget,
    password: Option<String>,
) {
    let (c, _) = host.io_mut();
    if c.tasks.saving.is_some() || c.tasks.open_rx.is_some() {
        *c.status = "正在保存或加载，请稍后再试".into();
        return;
    }
    c.tasks.exporting_copy = true;
    save_guest_copy(host, true, target, password);
    let (c, _) = host.io_mut();
    if c.tasks.saving.is_none() {
        c.tasks.exporting_copy = false;
    }
}

pub(crate) fn save_with_certificate<H: DocIoHost>(
    host: &mut H,
    force_dialog: bool,
    certificate: Option<document_sign_ui::SignatureChoice>,
) {
    if !host.finish_pending_edit() {
        return;
    }
    save_committed(host, force_dialog, certificate);
}

/// Ctrl+S already finished the edit that was active at the time of the request.
/// Recheck saving conditions on resume without committing a newer draft.
pub(crate) fn save_committed<H: DocIoHost>(
    host: &mut H,
    force_dialog: bool,
    certificate: Option<document_sign_ui::SignatureChoice>,
) {
    // A queued Ctrl+S may also resume from a pivot refresh. The close queue now
    // owns this save and must ask for the copy's location before any write.
    let (c, _) = host.io_ref();
    if !force_dialog && c.tasks.close_save_as_uid == Some(c.doc_uid) {
        return;
    }
    if !force_dialog && certificate.is_none() {
        // An in-flight Save As owns the next Ctrl+S. It will retry against
        // the adopted file, or be discarded if switching destinations fails.
        // A standalone export never switches destinations.
        let (c, _) = host.io_mut();
        if !c.tasks.exporting_copy && c.tasks.saving.as_ref()
            .is_some_and(|pending| pending.changes_path(c.wb.path.as_deref()))
        {
            if c.wb.document_signature_source.is_some() {
                *c.status = "正在保存签名工作簿，新改动可在完成后再次签署".into();
            } else {
                c.tasks.manual_save_queued |= c.wb.dirty;
            }
            return;
        }
    }
    // A pending destination change takes precedence over a refresh or undo
    // queue, which would otherwise retry a failed Save As on the old file.
    let undo_first = host.undo_goes_before_save();
    if undo_first || host.pivot_bg_running() {
        let uid = *host.io_mut().0.doc_uid;
        host.set_pivot_save_after_refresh(uid, force_dialog, certificate);
        *host.io_mut().0.status = if host.pivot_bg_running() {
            "正在刷新透视表，完成后将自动保存"
        } else {
            "结束当前输入后，将先撤销再自动保存"
        }
        .into();
        return;
    }
    let shared_requires_host = host.shared_source_requires_host();
    if !force_dialog && certificate.is_none() {
        let (c, _) = host.io_ref();
        let delegated = host.is_delegated_collab_client();
        // Joining by invite normally opens a new tab without a local path.
        // Save the room's file directly, never enter the local path picker.
        if delegated || (c.wb.path.is_none() && c.net.as_ref().is_some_and(|n| !n.hosting)) {
            if request_host_save(host) && delegated {
                host.io_mut().0.tasks.autosave_after_detach = Some(false);
            }
            return;
        }
        // An in-place join can also own a separate local file. Send the
        // shared save before dispatching the local worker (which clears dirty).
        // The two saves have independent receipts, including after a tab switch.
        if !shared_requires_host && c.wb.path.is_some()
            && crate::collab_session::is_live_collab_guest_session(c.net.as_ref(), &c.doc.collab)
            // A calculation can resume this function in a different tab.
            // Dispatch both writes there once the snapshot is ready.
            && (c.tasks.saving.is_some() || !c.wb.dirty || !active_calculation_in_flight(host))
            && !request_host_save(host)
        {
            let (c, _) = host.io_mut();
            // An earlier write can still finish. Its receipt must not dismiss
            // the warning for this newer edit when only the local copy saves.
            c.doc.collab.delegated_save_pending = None;
            let detail = c.status.clone();
            let uid = *c.doc_uid;
            host.set_notice(unconfirmed_original_notice(uid, detail));
        }
    }
    let (force_dialog, needs_modify_pw) = {
        let (c, _) = host.io_mut();
        if !force_dialog && c.tasks.saving.is_some() {
            if c.wb.document_signature_source.is_some() {
                *c.status = "正在保存签名工作簿，新改动可在完成后再次签署".into();
            } else {
                c.tasks.manual_save_queued |= c.wb.dirty;
            }
            return;
        }
        let force_dialog = force_dialog
            || c.wb
                .path
                .as_deref()
                .is_some_and(|p| !sheetcore::xlsx::can_save_document_to(c.wb, p));
        let needs_modify_pw = !force_dialog
            && c.wb.file_sharing.as_ref().is_some_and(|f| f.requires_password());
        (force_dialog, needs_modify_pw.then_some(*c.doc_uid))
    };
    if let Some(uid) = needs_modify_pw {
        *host.security_dialogs_mut().0 = Some((uid, String::new(), false));
        return;
    }
    let active_tab = host.io_mut().0.workspace.active_tab;
    let mut other_paths = other_document_paths(host, active_tab);
    let awaiting_discovery = {
        let (c, _) = host.io_ref();
        doc_awaiting_collab_discovery(c.wb.path.as_ref(), c.net.as_ref(), &c.doc.collab)
    };
    if shared_requires_host {
        if !force_dialog {
            *host.io_mut().0.status = "请重新连接协作主持人后保存，或另存为副本。".into();
            return;
        }
        let (c, _) = host.io_ref();
        other_paths.extend(c.wb.path.clone());
        other_paths.extend(c.doc.collab.shared_client_source.as_ref().map(|(_, p)| p.clone()));
    }
    if awaiting_discovery {
        if !force_dialog {
            let (c, _) = host.io_mut();
            // Autosave resumes a queued save once discovery ends. A signed file needs its
            // certificate chosen again, so ask the user to retry instead.
            if c.wb.dirty && c.wb.document_signature_source.is_none() {
                c.tasks.manual_save_queued = true;
                *c.status = "正在检测共享协作状态，完成后将自动保存".into();
            } else {
                *c.status = "正在检测共享协作状态，请稍候再保存或使用「另存为」".into();
            }
            return;
        }
        let wb_path = host.io_ref().0.wb.path.clone();
        other_paths.extend(wb_path);
    }
    if !force_dialog
        && host.io_mut().0.wb.document_signature_source.is_some()
        && certificate.is_none()
    {
        host.open_resign_dialog();
        return;
    }
    if !force_dialog && certificate.is_none()
        && host.io_ref().0.wb.path.is_some() && active_calculation_in_flight(host)
    {
        // Saving now would recalculate the snapshot the worker is already calculating, and the
        // in-flight result could not be adopted until that duplicate finished.
        let (c, _) = host.io_mut();
        c.tasks.save_after_recalc = true;
        *c.status = crate::i18n::pick(
            "正在完成公式计算，完成后自动保存…",
            "Finishing formula calculation; saving right after…",
        )
        .into();
        return;
    }
    let mut chosen = {
        let (mut c, _) = host.io_mut();
        if force_dialog || c.wb.path.is_none() {
            let selection = match pick_save_path(c.wb, true) {
                Ok(Some(selection)) => selection,
                Ok(None) => {
                    *c.status = "已取消保存".into();
                    return;
                }
                Err(message) => {
                    *c.status = message;
                    return;
                }
            };
            let path = selection.path();
            let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("");
            if ext.eq_ignore_ascii_case("csv") || ext.eq_ignore_ascii_case("tsv") {
                let delim = if ext.eq_ignore_ascii_case("tsv") { '\t' } else { ',' };
                if let Err(message) = start_csv_export(
                    &mut c, selection, &other_paths, delim, sheetcore::csv::Encoding::Utf8, true,
                ) {
                    *c.status = message;
                }
                return;
            }
            Some(selection)
        } else {
            None
        }
    };
    if let Some(target) = chosen.as_ref() {
        // The save worker repeats this check with resolved paths before writing.
        let matches = |p: &Path| single_instance::same_save_spelling(target.path(), p);
        if other_paths.iter().any(|p| matches(p)) {
            let (c, _) = host.io_mut();
            *c.status = if shared_requires_host
                && (c.wb.path.as_deref().is_some_and(matches)
                    || c.doc
                        .collab
                        .shared_client_source
                        .as_ref()
                        .is_some_and(|(_, p)| matches(p)))
            {
                "共享原文件须由协作主持人保存，请另选其他文件名保存副本".into()
            } else if awaiting_discovery
                && c.wb.path.as_deref().is_some_and(matches)
            {
                "正在检测共享协作状态，另存副本不能覆盖当前原文件，请另选其他路径".into()
            } else {
                format!(
                    "{} 已由其他标签页打开或正在保存，请选择其他目标",
                    target.path().display()
                )
            };
            return;
        }
    }
    let media_block: Option<String> = {
        let (c, _) = host.io_mut();
        let has_pending = c.doc.collab.media.has_pending();
        let has_failed = c.doc.collab.media.failed_count() > 0;
        // While this is still being looked up, the save starts and its worker decides.
        let has_unhydrated_remote = c.tasks.pictures.known(c.wb) == PictureState::Missing
            || c.doc.collab.media.has_unhydrated_remote_dispimg(c.wb);
        if has_pending || has_failed || has_unhydrated_remote {
            let live_guest = c
                .net
                .as_ref()
                .is_some_and(|n| !n.hosting && n.is_live() && n.supports_media_channel())
                && !c.doc.collab.room_lost;
            if has_pending && !has_failed && live_guest {
                let uid = *c.doc_uid;
                c.doc
                    .collab
                    .media
                    .queue_save_after_media(uid, force_dialog, chosen.take());
                let pending_n = c.doc.collab.media.pending_count();
                if let Some(net) = c.net.as_ref() {
                    let reqs = c.doc.collab.media.next_requests_to_dispatch(
                        Instant::now(),
                        crate::collab_media::GUEST_MAX_IN_FLIGHT_DIGESTS,
                    );
                    for req in reqs {
                        net.request_media(req.req_id, req.sha256, req.priority);
                    }
                }
                Some(format!(
                    "正在优先同步剩余 {pending_n} 项图片，同步完成后将自动继续另存…"
                ))
            } else {
                Some(
                    "仍有远端图片尚未同步完成、拉取失败或连接已断开，已阻止保存不完整工作簿；请重新连接后重试"
                        .into(),
                )
            }
        } else {
            None
        }
    };
    if let Some(msg) = media_block {
        // Outside a room nobody sends the missing pictures any more.
        let (c, _) = host.io_ref();
        let (left_room, doc_uid) = (c.net.is_none(), c.doc_uid);
        if left_room {
            host.set_notice(missing_pictures_notice(doc_uid, false));
        }
        *host.io_mut().0.status = msg;
        return;
    }
    if ask_guest_copy_password(host, force_dialog, &mut chosen) {
        return;
    }
    let same_as_current = {
        let (c, _) = host.io_ref();
        match chosen.as_ref() {
            None => c.wb.path.is_some(),
            Some(t) => c
                .wb
                .path
                .as_deref()
                .is_some_and(|p| single_instance::same_save_spelling(p, t.path())),
        }
    };
    if same_as_current {
        for _ in 0..2 {
            let pending = host
                .io_ref()
                .0
                .net
                .as_ref()
                .is_some_and(|n| n.hosting && n.has_pending_host_writes());
            if !pending {
                break;
            }
            host.poll_pending_host_writes();
        }
    }
    let save_host_info = save_host(host);
    if same_as_current
        && save_host_info.as_ref().is_some_and(|(_, _, cursor)| cursor.is_none())
    {
        let (c, _) = host.io_mut();
        if c.wb.path.is_some() {
            if certificate.is_some() || c.wb.document_signature_source.is_some() {
                *c.status = crate::i18n::pick(
                    "正在同步协作成员编辑，请稍候重新确认签名并保存",
                    "Syncing collaborator edits; please confirm signing and save again shortly",
                )
                .into();
            } else {
                c.tasks.manual_save_queued = true;
                *c.status = crate::i18n::pick(
                    "正在同步协作成员编辑，完成后将自动保存…",
                    "Syncing collaborator edits; saving right after…",
                )
                .into();
            }
            return;
        }
    }
    let started = start_committed_save(host, force_dialog, &other_paths, save_host_info, chosen, certificate);
    *host.io_mut().0.status = started.unwrap_or_else(|message| message);
}

/// Local Ctrl+S and an online member's Ctrl+S use the same audit, backup,
/// calculation and revision checks. The caller has already chosen the target
/// and captured the room cursor. Do not commit the writer's current draft.
pub(crate) fn start_committed_save<H: DocIoHost>(
    host: &mut H,
    force_dialog: bool,
    other_paths: &[PathBuf],
    save_host_info: Option<(String, u64, Option<(u64, usize)>)>,
    chosen: Option<sheetcore::xlsx::SaveTarget>,
    certificate: Option<document_sign_ui::SignatureChoice>,
) -> Result<String, String> {
    let deps_for_save = host.fresh_deps_for_worker();
    let revision_barrier = host.revision_barrier();
    let (c, a) = host.io_mut();
    H::sync_audit_undo_steps(
        c.wb,
        c.undo,
        &mut c.doc.audit.audit_state,
        a.my_name,
        a.audit_keypair.as_ref(),
    );
    H::prepare_audit_save_ctx(
        c.wb,
        &c.doc.audit.audit_state,
        c.tasks,
        c.net.as_ref(),
        a.my_name,
        a.audit_keypair,
        c.doc.audit.rev.len(),
    );
    c.tasks.revision_barrier = revision_barrier;
    c.tasks.save_backup_prefs = Some(crate::document_tasks::SaveBackupPrefs::from_prefs(a.prefs));
    if c.net.is_none() && !c.doc.collab.joined_doc {
        c.wb.sync_active_sheet_for_save(*c.sheet_idx);
    }
    c.tasks.save_in_room = c.net.is_some();
    let started = start_document_save_to(
        c.wb,
        c.tasks,
        c.doc.load.load_diag.as_ref(),
        force_dialog,
        other_paths,
        save_host_info,
        *c.doc_gen,
        deps_for_save,
        chosen,
        certificate,
    );
    // An explicit save can win the race with a previously deferred Ctrl+S. Its
    // snapshot fulfils both requests. Never apply the old request to the next edit.
    if started.is_ok() {
        c.tasks.manual_save_queued = false;
        c.tasks.save_after_recalc = false;
        c.doc.collab.media.clear_deferred_save();
    }
    started
}

/// 主持人的原文件有打开密码，而密码不会发给受邀者。另存到本机前先问副本要不要加密，
/// 位置保留在对话框里，答完接着存。返回真表示已经在问。
fn ask_guest_copy_password(
    host: &mut impl DocIoHost,
    force_dialog: bool,
    chosen: &mut Option<sheetcore::xlsx::SaveTarget>,
) -> bool {
    let (c, _) = host.io_ref();
    if !c.wb.host_has_open_password || c.wb.has_open_password() {
        return false;
    }
    let uid = c.doc_uid;
    let Some(target) = chosen.take() else { return false };
    let dialog = super::dialogs::EncryptDialog::guest_copy(uid, force_dialog, target, None);
    *host.security_dialogs_mut().2 = Some(dialog);
    true
}

/// 用户答完副本要不要加密，按选好的位置保存。密码只在异步保存真正成功后才写入活动工作簿，
/// 避免保存失败或被拒时把未落盘密码残留在内存状态里。
pub(crate) fn save_guest_copy(
    host: &mut impl DocIoHost,
    force_dialog: bool,
    target: sheetcore::xlsx::SaveTarget,
    password: Option<String>,
) {
    save_guest_copy_with_pictures(host, force_dialog, target, password, None);
}

pub(super) fn save_guest_copy_with_pictures(
    host: &mut impl DocIoHost,
    force_dialog: bool,
    target: sheetcore::xlsx::SaveTarget,
    password: Option<String>,
    picture_copy: Option<Box<PictureCopy>>,
) {
    host.io_mut().0.tasks.next_save_encryption_override =
        password.map(sheetcore::crypto::EncryptionSettings::new);
    save_after_media(host, force_dialog, Some(target), picture_copy);
    // Clear any unconsumed override if `save_after_media` returned early before starting a save.
    host.io_mut().0.tasks.next_save_encryption_override = None;
}

/// Resume a local Save-As that was deferred until remote media backfill finished.
pub(crate) fn resume_deferred_media_save<H: DocIoHost>(
    host: &mut H,
    force_dialog: bool,
    mut chosen: Option<sheetcore::xlsx::SaveTarget>,
) {
    if check_copy_layout(host).is_err() { return }
    if !ask_guest_copy_password(host, force_dialog, &mut chosen) {
        save_after_media(host, force_dialog, chosen, None);
    }
}

fn save_after_media<H: DocIoHost>(
    host: &mut H,
    force_dialog: bool,
    chosen: Option<sheetcore::xlsx::SaveTarget>,
    mut picture_copy: Option<Box<PictureCopy>>,
) {
    if check_copy_layout(host).is_err() { return }
    let active_tab = host.io_ref().0.workspace.active_tab;
    let mut other_paths = other_document_paths(host, active_tab);
    let (c, _) = host.io_ref();
    if c.tasks.exporting_copy {
        other_paths.extend(c.wb.path.clone());
        other_paths.extend(c.doc.collab.shared_client_source.as_ref().map(|(_, p)| p.clone()));
    }
    if let Some(copy) = &mut picture_copy {
        let (c, _) = host.io_mut();
        if !force_dialog || chosen.is_none() || c.net.is_some()
            || !copy.check_session(*c.doc_uid, *c.doc_gen, &c.doc.collab.media)
            || !copy.matches_pictures(c.wb)
        {
            *c.status = "工作簿或协作状态已变化，请重新确认要另存的副本".into();
            return;
        }
        // Even after leaving a room, an explicitly incomplete copy must never
        // replace its source. The worker checks aliases of both paths as well.
        other_paths.extend(c.wb.path.clone());
        other_paths.extend(c.doc.collab.shared_client_source.as_ref().map(|(_, p)| p.clone()));
    }
    let shared_requires_host = host.shared_source_requires_host();
    let awaiting_discovery = {
        let (c, _) = host.io_ref();
        doc_awaiting_collab_discovery(c.wb.path.as_ref(), c.net.as_ref(), &c.doc.collab)
    };
    if shared_requires_host {
        if !force_dialog {
            *host.io_mut().0.status = "请重新连接协作主持人后保存，或另存为副本。".into();
            return;
        }
        let (c, _) = host.io_ref();
        other_paths.extend(c.wb.path.clone());
        other_paths.extend(c.doc.collab.shared_client_source.as_ref().map(|(_, p)| p.clone()));
    }
    if awaiting_discovery {
        if !force_dialog {
            let (c, _) = host.io_mut();
            // Autosave resumes a queued save once discovery ends. A signed file needs its
            // certificate chosen again, so ask the user to retry instead.
            if c.wb.dirty && c.wb.document_signature_source.is_none() {
                c.tasks.manual_save_queued = true;
                *c.status = "正在检测共享协作状态，完成后将自动保存".into();
            } else {
                *c.status = "正在检测共享协作状态，请稍候再保存或使用「另存为」".into();
            }
            return;
        }
        let wb_path = host.io_ref().0.wb.path.clone();
        other_paths.extend(wb_path);
    }
    if let Some(target) = chosen.as_ref() {
        // The save worker repeats this check with resolved paths before writing.
        let matches = |p: &Path| single_instance::same_save_spelling(target.path(), p);
        if other_paths.iter().any(|p| matches(p)) {
            let (c, _) = host.io_mut();
            *c.status = if shared_requires_host
                && (c.wb.path.as_deref().is_some_and(matches)
                    || c.doc
                        .collab
                        .shared_client_source
                        .as_ref()
                        .is_some_and(|(_, p)| matches(p)))
            {
                "共享原文件须由协作主持人保存，请另选其他文件名保存副本".into()
            } else if awaiting_discovery
                && c.wb.path.as_deref().is_some_and(matches)
            {
                "正在检测共享协作状态，另存副本不能覆盖当前原文件，请另选其他路径".into()
            } else {
                format!(
                    "{} 已由其他标签页打开或正在保存，请选择其他目标",
                    target.path().display()
                )
            };
            return;
        }
    }
    let same_as_current = {
        let (c, _) = host.io_ref();
        match chosen.as_ref() {
            None => c.wb.path.is_some(),
            Some(t) => c
                .wb
                .path
                .as_deref()
                .is_some_and(|p| single_instance::same_save_spelling(p, t.path())),
        }
    };
    if same_as_current {
        for _ in 0..2 {
            let pending = host
                .io_ref()
                .0
                .net
                .as_ref()
                .is_some_and(|n| n.hosting && n.has_pending_host_writes());
            if !pending {
                break;
            }
            host.poll_pending_host_writes();
        }
    }
    let save_host_info = save_host(host);
    if same_as_current && save_host_info.as_ref().is_some_and(|(_, _, cursor)| cursor.is_none()) {
        let (c, _) = host.io_mut();
        if c.wb.path.is_some() {
            c.tasks.manual_save_queued = true;
            *c.status = crate::i18n::pick(
                "正在同步协作成员编辑，完成后将自动保存…",
                "Syncing collaborator edits; saving right after…",
            )
            .into();
            return;
        }
    }
    let deps_for_save = host.fresh_deps_for_worker();
    let revision_barrier = host.revision_barrier();
    let (c, a) = host.io_mut();
    if c.tasks.saving.is_some() {
        *c.status = "上一次保存还没完成…".into();
        return;
    }
    if picture_copy.is_none() && media_known_missing(c.wb, c.tasks, &c.doc.collab.media) {
        *c.status = "仍有远端图片未同步完成或拉取失败，已取消自动另存".into();
        return;
    }
    H::sync_audit_undo_steps(
        c.wb,
        c.undo,
        &mut c.doc.audit.audit_state,
        a.my_name,
        a.audit_keypair.as_ref(),
    );
    H::prepare_audit_save_ctx(
        c.wb,
        &c.doc.audit.audit_state,
        c.tasks,
        c.net.as_ref(),
        a.my_name,
        a.audit_keypair,
        c.doc.audit.rev.len(),
    );
    c.tasks.revision_barrier = revision_barrier;
    c.tasks.save_backup_prefs = Some(crate::document_tasks::SaveBackupPrefs::from_prefs(a.prefs));
    if c.net.is_none() && !c.doc.collab.joined_doc {
        c.wb.sync_active_sheet_for_save(*c.sheet_idx);
    }
    // From here until the receipt this exception belongs only to this document's
    // one in-flight save. A refused dispatch must not affect the next Ctrl+S.
    c.tasks.picture_copy = picture_copy;
    c.tasks.save_in_room = c.net.is_some();
    let started = start_document_save_to(
        c.wb,
        c.tasks,
        c.doc.load.load_diag.as_ref(),
        force_dialog,
        &other_paths,
        save_host_info,
        *c.doc_gen,
        deps_for_save,
        chosen,
        None,
    );
    if started.is_ok() && !c.tasks.exporting_copy {
        c.tasks.manual_save_queued = false;
        c.tasks.save_after_recalc = false;
    } else {
        c.tasks.picture_copy = None;
    }
    *c.status = started.unwrap_or_else(|message| message);
}

pub(crate) fn save_host(host: &impl DocIoHost) -> Option<(String, u64, Option<(u64, usize)>)> {
    let (c, _) = host.io_ref();
    crate::collab_session::doc_save_host_info(c.net.as_ref(), &c.doc.collab)
}

pub(crate) fn save_host_for_tab(
    host: &impl DocIoHost,
    idx: usize,
) -> Option<(String, u64, Option<(u64, usize)>)> {
    let (c, _) = host.io_ref();
    match c.workspace.tabs.get(idx)? {
        TabSlot::Active => crate::collab_session::doc_save_host_info(c.net.as_ref(), &c.doc.collab),
        TabSlot::Parked(doc) => {
            crate::collab_session::doc_save_host_info(doc.core.net.as_ref(), &doc.state.collab)
        }
    }
}

pub(crate) fn check_save_host(path: &Path, my_session: Option<&str>) -> Option<String> {
    match session_lock::foreign_save_host(path, my_session) {
        Err(message) => Some(message),
        Ok(None) => None,
        Ok(Some(info)) => {
            let who = if info.user.is_empty() {
                info.machine.as_str()
            } else {
                info.user.as_str()
            };
            Some(format!(
                "检测到 {who}（{}）正在主持此文件的实时协作，已阻止直接覆盖原文件；请先加入会话或使用「另存为」保存副本",
                info.host
            ))
        }
    }
}

pub(crate) fn other_document_paths(host: &impl DocIoHost, owner: usize) -> Vec<PathBuf> {
    let (c, _) = host.io_ref();
    let mut paths = Vec::new();
    for (index, tab) in c.workspace.tabs.iter().enumerate() {
        if index == owner {
            continue;
        }
        let (wb, tasks, collab) = match tab {
            TabSlot::Active => (c.wb, c.tasks, &c.doc.collab),
            TabSlot::Parked(doc) => (&doc.core.wb, doc.core.tasks.as_ref(), &doc.state.collab),
        };
        paths.extend(wb.path.iter().chain(tasks.open_path.iter()).cloned());
        paths.extend(collab.shared_client_source.as_ref().map(|(_, p)| p.clone()));
        paths.extend(tasks.saving.iter().map(|save| save.target.clone()));
        paths.extend(tasks.csv_export.iter().map(|job| job.target.clone()));
    }
    paths
}

/// Both text export commands capture the selected sheet and approved destination
/// together. The worker never reads the live workbook or rebinds the target.
pub(super) fn start_csv_export(
    c: &mut super::DocIoCore<'_>,
    target: sheetcore::xlsx::SaveTarget,
    other_paths: &[PathBuf],
    delim: char,
    encoding: sheetcore::csv::Encoding,
    bom: bool,
) -> Result<(), String> {
    if c.tasks.csv_export.is_some() {
        return Err(crate::i18n::pick("当前工作簿正在导出文本，请稍候", "A text export is already in progress").into());
    }
    if c.workspace.save_all_before_exit || c.workspace.tab_close_confirm == Some(*c.doc_uid)
        || c.workspace.pending_tab_closes.contains(c.doc_uid)
    {
        return Err(crate::i18n::pick("工作簿正在关闭，请先取消关闭再导出", "Cancel closing the workbook before exporting.").into());
    }
    let path = target.path().to_owned();
    let protected: Vec<_> = other_paths.iter().chain(c.wb.path.iter()).chain(c.tasks.open_path.iter())
        .chain(c.tasks.saving.iter().map(|save| &save.target))
        .cloned().collect();
    let in_use = crate::i18n::pick("目标文件正在工作簿中使用，请选择其他路径", "The destination is in use. Choose another file.");
    if protected.contains(&path) {
        return Err(in_use.into());
    }
    let session = c.net.as_ref().map(|n| n.session_id.clone());
    let snapshot = sheetcore::csv::CsvExportSnapshot::capture(
        c.wb, *c.sheet_idx,
        !c.doc.calc.manual_calc && c.tasks.has_pending_calculation(c.doc.calc.deps_pending),
    );
    let (tx, rx) = std::sync::mpsc::channel();
    crate::recalc_sched::save_worker_pool().submit(move || {
        // Check aliases before any write. The approved target is the original
        // selection, never a fresh digest read after waiting for this worker.
        let probe = single_instance::PathComparison::new(target.path());
        let result = if protected.iter().any(|p| probe.matches(p)) {
            Err(in_use.to_owned())
        } else if let Some(message) = check_save_host(target.path(), session.as_deref()) {
            Err(message)
        } else {
            target
                .resolve()
                .and_then(|resolved| {
                    snapshot
                        .write_to_target(&resolved, delim, encoding, bom)
                        .map_err(anyhow::Error::from)
                })
                .map_err(|e| format!("{e:#}"))
        };
        let _ = tx.send(result);
    }).map_err(|e| format!("无法启动后台 CSV 导出线程：{e}"))?;
    c.tasks.csv_export = Some(crate::document_tasks::PendingCsvExport { target: path, rx });
    *c.status = crate::i18n::pick("正在导出 CSV…", "Exporting CSV…").into();
    Ok(())
}

/// Bind the current version before asking to replace it. A file picker may
/// return after another process has created or changed the displayed path.
pub(crate) fn confirm_export_path(
    path: &Path,
) -> anyhow::Result<Option<sheetcore::xlsx::SaveTarget>> {
    let target = sheetcore::xlsx::SaveTarget::capture_deferred(path)?;
    Ok(confirm_bound_export(target))
}

pub(crate) fn confirm_bound_export(
    target: sheetcore::xlsx::SaveTarget,
) -> Option<sheetcore::xlsx::SaveTarget> {
    if !cfg!(test) && target.exists_at_selection() {
        let answer = crate::native_dialog::MessageDialog::new()
            .set_title("确认替换文件")
            .set_description(format!(
                "替换以下文件的当前版本？\n{}",
                target.path().display()
            ))
            .set_buttons(crate::native_dialog::MessageButtons::YesNo)
            .show();
        if answer != crate::native_dialog::MessageDialogResult::Yes {
            return None;
        }
    }
    Some(target)
}

pub(crate) fn biff8_unmodeled_loss_prompt(wb: &Workbook, target: &Path) -> Option<String> {
    let ext = target.extension().and_then(|e| e.to_str()).unwrap_or("");
    if ext.eq_ignore_ascii_case("csv") || ext.eq_ignore_ascii_case("tsv") {
        return None;
    }
    if !wb.has_biff8_unmodeled_objects() || sheetcore::xlsx::will_preserve_biff8_container(wb, target) {
        return None;
    }
    let objs = wb.biff8_unmodeled_objects.join("、");
    if ext.eq_ignore_ascii_case("xls") {
        if sheetcore::xlsx::has_biff8_only_vba(wb) {
            return None;
        }
        Some(format!(
            "当前工作簿包含超出旧版 .xls 原包增量写回范围的改动，另存为新 .xls 将从内存模型重建文件。\n\n原 .xls 中的以下未建模对象不会写入新副本（原 .xls 文件本身不受影响）：\n• {objs}\n\n是否继续另存？"
        ))
    } else {
        Some(format!(
            "原 .xls 文件包含以下暂未建模的二进制对象：\n• {objs}\n\n另存为 .{ext} 仅导出单元格、公式、样式与已建模规则，上述原包对象不会写入新副本（原 .xls 文件本身不受影响；若仅做常规表格编辑，另存为 .xls 可保留原包对象）。\n\n是否继续另存？"
        ))
    }
}

fn confirm_biff8_unmodeled_export(
    wb: &Workbook,
    target: sheetcore::xlsx::SaveTarget,
) -> Option<sheetcore::xlsx::SaveTarget> {
    if !cfg!(test)
        && std::env::var_os("SC_SAVE_AS").is_none()
        && let Some(desc) = biff8_unmodeled_loss_prompt(wb, target.path())
    {
        let answer = crate::native_dialog::MessageDialog::new()
            .set_title("另存格式兼容确认")
            .set_description(desc)
            .set_buttons(crate::native_dialog::MessageButtons::YesNo)
            .show();
        if answer != crate::native_dialog::MessageDialogResult::Yes {
            return None;
        }
    }
    Some(target)
}

pub(crate) fn pick_save_path(
    wb: &Workbook,
    offer_text: bool,
) -> Result<Option<sheetcore::xlsx::SaveTarget>, String> {
    let biff8_vba = sheetcore::xlsx::has_biff8_only_vba(wb);
    let bind = |path: PathBuf| {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if biff8_vba {
            if ext == "xlsx" {
                return Err(
                    "此 .xls 工作簿含旧版二进制 VBA 宏，另存为 .xlsx 会丢失宏；请在另存为窗口选择 .xls 文件名以完整保留宏。"
                        .into(),
                );
            }
            if ext == "xlsm" {
                return Err(
                    "暂不支持在本地直接将旧版 .xls 的二进制 VBA 宏转换为 .xlsm；请在另存为窗口选择 .xls 文件名以完整保留宏与原包对象（如需转为 .xlsm 请使用 Excel 另存）。"
                        .into(),
                );
            }
        } else if wb.has_vba && ext == "xlsx" {
            return Err("此工作簿含宏，请在另存为窗口选择 .xlsm 文件名以保留宏。".into());
        }
        sheetcore::xlsx::SaveTarget::prepare_deferred(wb, &path).map_err(|e| format!("{e:#}"))
    };
    if let Ok(path) = std::env::var("SC_SAVE_AS")
        && !path.trim().is_empty()
    {
        #[cfg(test)]
        if path == "<cancel>" {
            return Ok(None);
        }
        return bind(PathBuf::from(path)).map(Some);
    }
    let dialog = crate::native_dialog::FileDialog::new();
    let mut dialog = if biff8_vba {
        dialog
            .add_filter("Excel 97-2003 工作簿（保留原宏与对象）", &["xls"])
            .add_filter("Excel 启用宏的工作簿", &["xlsm"])
            .add_filter("Excel 工作簿", &["xlsx"])
    } else if wb.has_vba {
        dialog
            .add_filter("Excel 启用宏的工作簿", &["xlsm"])
            .add_filter("Excel 工作簿", &["xlsx"])
            .add_filter("Excel 97-2003 工作簿", &["xls"])
    } else {
        dialog
            .add_filter("Excel 工作簿", &["xlsx"])
            .add_filter("Excel 启用宏的工作簿", &["xlsm"])
            .add_filter("Excel 97-2003 工作簿", &["xls"])
    }
    .add_filter("Excel 二进制工作簿", &["xlsb"])
    .add_filter("WPS 表格", &["et"])
    .add_filter("WPS 表格模板", &["ett"]);
    if offer_text {
        dialog = dialog
            .add_filter("CSV（当前工作表，UTF-8）", &["csv"])
            .add_filter("TSV（当前工作表，UTF-8）", &["tsv"]);
    }
    let stem = wb.save_file_stem();
    let suffix = if wb.document_signature_source.is_some() {
        dialog = dialog.set_title("另存未签名副本，请使用新文件名");
        "-未签名副本"
    } else {
        ""
    };
    let default_ext = if biff8_vba {
        "xls"
    } else if wb.has_vba {
        "xlsm"
    } else {
        "xlsx"
    };
    let extension = wb
        .document_signature_source
        .and_then(|_| wb.path.as_ref()?.extension()?.to_str())
        .unwrap_or(default_ext);
    let Some(path) = dialog
        .set_file_name(format!("{stem}{suffix}.{extension}"))
        .save_file()
    else {
        return Ok(None);
    };
    let target = bind(path)?;
    if wb
        .path
        .as_deref()
        .is_some_and(|source| sheetcore::xlsx::same_file(source, target.path()))
    {
        Ok(Some(target))
    } else {
        Ok(confirm_bound_export(target).and_then(|t| confirm_biff8_unmodeled_export(wb, t)))
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn start_document_save(
    wb: &mut Workbook,
    tasks: &mut DocumentTasks,
    diagnostic: Option<&sheetcore::xlsx::LoadDiag>,
    force_dialog: bool,
    other_paths: &[PathBuf],
    host: Option<(String, u64, Option<(u64, usize)>)>,
    generation: u64,
    deps: Option<std::sync::Arc<sheetcore::formula::deps::Deps>>,
) -> Result<String, String> {
    start_document_save_to(
        wb,
        tasks,
        diagnostic,
        force_dialog,
        other_paths,
        host,
        generation,
        deps,
        None,
        None,
    )
}

/// Return unhydrated remote floating picture parts, excluding Excel's built-in lost-picture
/// placeholder target (`NULL` / `*/NULL`, explicitly preserved by `pic_write.rs`) so offline
/// local workbooks containing lost-picture relationships can still save cleanly.
/// Opens the package here and now. Only for giving up the missing pictures on request or when
/// taking over a room; everything else asks [`super::pictures::PictureCheck`].
pub(crate) fn unhydrated_remote_picture_parts(wb: &Workbook) -> Vec<String> {
    wb.unhydrated_picture_parts()
        .into_iter()
        .filter(|part| !super::pictures::is_lost_picture(part))
        .collect()
}

const MISSING_PICTURES_TAG: &str = "collab_missing_pictures";

pub(crate) fn checking_pictures_text() -> &'static str {
    crate::i18n::pick(
        "正在核对工作簿中的图片，完成后继续保存…",
        "Checking the pictures in this workbook; saving right after…",
    )
}

/// Autosave stops while pictures are missing, so the document has to say so and offer a way on.
fn missing_pictures_notice(doc_uid: u64, in_room: bool) -> NoticeBanner {
    let (detail, actions) = if in_room {
        (
            "图片同步完成前，自动保存已暂停，改动还没有写入文件。请等待图片同步完成或重新连接协作；也可以先离开协作，再另存一份不含这些图片的副本。",
            Vec::new(),
        )
    } else {
        (
            "已离开协作，这些图片不会再继续下载，自动保存也已暂停。可重新加入协作后再保存，或另存一份不含这些图片的副本。",
            vec![("不含缺失图片另存".into(), NoticeAction::SaveWithoutMissingPictures)],
        )
    };
    NoticeBanner {
        level: NoticeLevel::Warn,
        title: "部分远端图片没有同步完成".into(),
        detail: detail.into(),
        actions,
        tag: Some(MISSING_PICTURES_TAG),
        target_doc_uid: Some(doc_uid),
    }
}

/// Whether a due autosave of this tab has to wait for missing pictures. Looking for them opens
/// the source file on a worker, so this runs only when a save is about to start, and after
/// finding some it runs again no sooner than the retry time. The user is told once until the
/// pictures arrive.
fn autosave_waits_for_pictures<H: DocIoHost>(host: &mut H, index: usize, ctx: Option<&egui::Context>) -> bool {
    const RETRY: Duration = Duration::from_secs(15);
    let title = tabs::tab_title(host, index);
    let (c, _) = host.io_mut();
    let (pictures, uid, in_room, tasks, load) = match &mut c.workspace.tabs[index] {
        TabSlot::Active => (
            media_state(c.wb, c.tasks, &c.doc.collab.media),
            *c.doc_uid,
            c.net.is_some(),
            &mut *c.tasks,
            &mut c.doc.load,
        ),
        TabSlot::Parked(doc) => (
            media_state(&doc.core.wb, &mut doc.core.tasks, &doc.state.collab.media),
            doc.core.doc_uid,
            doc.core.net.is_some(),
            &mut doc.core.tasks,
            &mut doc.state.load,
        ),
    };
    if pictures == PictureState::Checking {
        if let Some(ctx) = ctx {
            ctx.request_repaint_after(PICTURE_POLL);
        }
        return true;
    }
    if pictures == PictureState::Complete {
        if std::mem::take(&mut tasks.autosave_missing_pictures_told) {
            load.clear_notice_tag(MISSING_PICTURES_TAG);
        }
        return false;
    }
    let asked = std::mem::take(&mut tasks.manual_save_queued);
    tasks.autosave_retry_at = Some(Instant::now() + RETRY);
    if !std::mem::replace(&mut tasks.autosave_missing_pictures_told, true) || asked {
        let notice = missing_pictures_notice(uid, in_room);
        *c.status = format!("「{title}」{}：{}", notice.title, notice.detail);
        load.push_notice(notice);
    }
    if let Some(ctx) = ctx {
        ctx.request_repaint_after(RETRY);
    }
    true
}

/// How soon to look again while a worker checks the pictures of a document.
pub(crate) const PICTURE_POLL: Duration = Duration::from_millis(30);

/// [`PictureState::Missing`] when remote collaboration pictures or `DISPIMG` cell images are still
/// pending, failed to download, or missing local bytes on this workbook.
pub(crate) fn media_state(
    wb: &Workbook,
    tasks: &mut DocumentTasks,
    media: &crate::collab_media::GuestMediaState,
) -> PictureState {
    if media.has_pending() || media.failed_count() > 0 || media.has_unhydrated_remote_dispimg(wb) {
        PictureState::Missing
    } else {
        tasks.pictures.state(wb)
    }
}

/// For work that starts now and whose worker looks for the pictures before writing.
pub(crate) fn media_known_missing(
    wb: &Workbook,
    tasks: &mut DocumentTasks,
    media: &crate::collab_media::GuestMediaState,
) -> bool {
    media.has_pending()
        || media.failed_count() > 0
        || media.has_unhydrated_remote_dispimg(wb)
        || tasks.pictures.known(wb) == PictureState::Missing
}

/// [`media_state`] for something on screen: stays at "missing" while that is looked up again.
pub(crate) fn shown_media_state(
    wb: &Workbook,
    tasks: &mut DocumentTasks,
    media: &crate::collab_media::GuestMediaState,
) -> PictureState {
    match media_state(wb, tasks, media) {
        PictureState::Checking => tasks.pictures.shown_state(wb),
        known => known,
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn start_document_save_to(
    wb: &mut Workbook,
    tasks: &mut DocumentTasks,
    diagnostic: Option<&sheetcore::xlsx::LoadDiag>,
    force_dialog: bool,
    other_paths: &[PathBuf],
    host: Option<(String, u64, Option<(u64, usize)>)>,
    generation: u64,
    deps: Option<std::sync::Arc<sheetcore::formula::deps::Deps>>,
    chosen: Option<sheetcore::xlsx::SaveTarget>,
    certificate: Option<document_sign_ui::SignatureChoice>,
) -> Result<String, String> {
    if !force_dialog && wb.path.is_some() {
        if let Some(d) = diagnostic
            .filter(|d| d.has_fatal() && !sheetcore::xlsx::can_save_compat_diagnostics(wb, d))
        {
            return Err(format!(
                "打开不完整，已禁止覆盖保存：{}。请用「另存为」保存抢救副本",
                d.summary()
            ));
        }
    }
    if tasks.saving.is_some() {
        return Err("上一次保存还没完成…".into());
    }
    if tasks.open_rx.is_some() {
        return Err("正在加载或重算，完成后再保存".into());
    }
    const PICTURES_MISSING: &str = "仍有远端图片正在同步或缺失图片数据，请等待图片同步完成后再另存为工作簿";
    if tasks.picture_copy.is_none() && tasks.pictures.known(wb) == PictureState::Missing {
        return Err(PICTURES_MISSING.into());
    }
    let selection = match (chosen, &wb.path, force_dialog) {
        (Some(selection), _, _) => selection,
        (_, Some(path), false) => {
            sheetcore::xlsx::SaveTarget::prepare_deferred(wb, path).map_err(|e| format!("{e:#}"))?
        }
        _ => pick_save_path(wb, false)?.ok_or_else(|| "已取消保存".to_string())?,
    };
    let path = selection.path().to_owned();
    let export_path = tasks.csv_export.as_ref().map(|job| job.target.clone());
    if export_path
        .as_deref()
        .is_some_and(|p| single_instance::same_save_spelling(p, &path))
    {
        return Err("此路径正在导出 CSV，请选择其他目标".into());
    }
    if !sheetcore::xlsx::can_save_document_to(wb, &path) {
        return Err("此格式仅支持导入，请另存为 .xlsx、.xlsm 或 .xls 工作簿".into());
    }

    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if sheetcore::xlsx::has_biff8_only_vba(wb) {
        if ext == "xlsx" {
            return Err("此 .xls 工作簿含旧版二进制 VBA 宏，请另存为 .xls 文件以完整保留宏。".into());
        }
        if ext == "xlsm" {
            return Err("暂不支持在本地直接将旧版 .xls 的二进制 VBA 宏转换为 .xlsm，请另存为 .xls 副本以完整保留宏（或使用 Excel 转换）。".into());
        }
    } else if wb.has_vba && ext == "xlsx" {
        return Err("此工作簿含宏，请另存为 .xlsm 文件以保留宏。".into());
    }
    if other_paths
        .iter()
        .any(|p| single_instance::same_save_spelling(p, &path))
    {
        return Err(format!(
            "{} 已由其他标签页打开或正在保存，请选择其他目标",
            path.display()
        ));
    }
    let same_as_current = wb
        .path
        .as_deref()
        .is_some_and(|p| single_instance::same_save_spelling(p, &path));
    // A host overwriting its own file through another spelling would skip the save receipt.
    let hosted_source = (host.is_some() && !same_as_current)
        .then(|| wb.path.clone())
        .flatten();
    let source = wb.path.clone().filter(|_| same_as_current);
    let original = !force_dialog && same_as_current;
    // Saving over the original file keeps its container or fails; it never rebuilds the file.
    let preserving_biff = tasks.next_save_encryption_override.is_none()
        && ((same_as_current && wb.biff8_source.is_some())
            || sheetcore::xlsx::will_preserve_biff8_container(wb, &path));
    let biff_unmodeled_warns = if !preserving_biff
        && wb.has_biff8_unmodeled_objects()
        && !tasks.automatic_history_save
    {
        wb.biff8_unmodeled_objects.clone()
    } else {
        Vec::new()
    };
    let xls_warns = if ext == "xls" && !preserving_biff && !tasks.automatic_history_save {
        sheetcore::xls_write::compatibility_warnings(wb)
    } else {
        Vec::new()
    };
    let session = host.as_ref().map(|(session, _, _)| session.clone());
    let others = other_paths.to_vec();
    let resigning = certificate.is_some();
    if resigning && (!original || wb.document_signature_source.is_none()) {
        return Err("工作簿来源已变化，请重新选择要签署的文件".into());
    }
    tasks.history_root = version_history::storage_root();
    let pictures = tasks.picture_copy.is_none().then(|| tasks.pictures.gate(wb));
    tasks.start_save_bound(
        wb,
        path,
        Ok(selection),
        deps,
        Some(generation),
        certificate,
        move |target| {
            if pictures.is_some_and(|gate| gate.has_missing()) {
                return Some(PICTURES_MISSING.into());
            }
            let probe = single_instance::PathComparison::new(target);
            if export_path.as_ref().is_some_and(|p| probe.matches(p)) {
                return Some("此路径正在导出 CSV，请选择其他目标".into());
            }
            if others.iter().any(|p| probe.matches(p)) {
                return Some(format!(
                    "{} 已由其他标签页打开或正在保存，请选择其他目标",
                    target.display()
                ));
            }
            if hosted_source.as_ref().is_some_and(|p| probe.matches(p)) {
                return Some("所选位置就是当前共享的原文件，请直接按 Ctrl+S 保存".into());
            }
            check_save_host(target, session.as_deref())
        },
    );
    if same_as_current && let Some(pending) = &mut tasks.saving {
        pending.host = host;
        pending.original = source;
    }
    if resigning {
        Ok("正在保存，并使用所选证书重新签署工作簿…".into())
    } else if preserving_biff {
        Ok("正在核验并保存原格式工作簿…".into())
    } else if !biff_unmodeled_warns.is_empty() {
        let dropped = biff_unmodeled_warns.join("、");
        if !xls_warns.is_empty() {
            Ok(format!(
                "正在保存 .xls（兼容提示：原 .xls 中的{dropped}不会写入新副本；{}）…",
                xls_warns.join("；")
            ))
        } else {
            Ok(format!(
                "正在保存（兼容提示：原 .xls 中的{dropped}不会写入新副本，原文件已保留）…"
            ))
        }
    } else if !xls_warns.is_empty() {
        Ok(format!(
            "正在保存 .xls（兼容提示：{}）…",
            xls_warns.join("；")
        ))
    } else {
        Ok("正在保存…".into())
    }
}

/// The export dialog closes at dispatch. Report failures on the owning
/// document, including parked tabs, and keep the window open on failure.
fn poll_csv_export(
    tasks: &mut DocumentTasks,
    doc: &mut crate::doc_session::DocState,
    uid: u64,
    status: &mut String,
    export_failed: &mut bool,
) {
    let Some(job) = tasks.csv_export.as_ref() else { return };
    let result = match job.rx.try_recv() {
        Ok(result) => result,
        Err(std::sync::mpsc::TryRecvError::Empty) => return,
        Err(std::sync::mpsc::TryRecvError::Disconnected) =>
            Err(crate::i18n::pick("后台导出任务意外中止", "The export worker stopped unexpectedly").into()),
    };
    let path = job.target.display();
    match result {
        Ok(()) => {
            doc.load.clear_notice_tag("csv_export_error");
            *status = format!("{} {path}", crate::i18n::pick("已导出 CSV", "Exported CSV"));
        }
        Err(error) => {
            *export_failed = true;
            let title = crate::i18n::pick("CSV 导出失败", "CSV export failed");
            *status = format!("{title} {path} · {error}");
            doc.load.push_notice(NoticeBanner {
                level: NoticeLevel::Error,
                title: title.into(),
                detail: format!("{path} · {error}"),
                actions: Vec::new(),
                tag: Some("csv_export_error"),
                target_doc_uid: Some(uid),
            });
        }
    }
    tasks.csv_export = None;
}

fn biff8_report_notice(wb: &Workbook, uid: u64) -> Option<NoticeBanner> {
    if wb.biff8_source.is_none() || wb.dirty { return None; }
    let count = sheetcore::xlsx::biff8_grid_report_count(wb);
    let detail = if count > 0 {
        format!("其中 {count} 张透视表在 Excel 和 WPS 中只显示计算结果。请使用 CELLAN 编辑和刷新，在其他软件中重新保存可能丢失这些透视表的设置。")
    } else if wb.pivots.iter().any(|m| !m.options.slicers.is_empty()
        || !m.options.slicer_filters.is_empty()
        || m.options.row_ext.iter().chain(&m.options.col_ext).any(|e|
            e.label_filter.is_some() || e.date_filter.is_some() || e.value_filter.is_some())) {
        "Excel 和 WPS 可读取当前筛选结果。切片器和动态条件请在 CELLAN 中使用，其他软件重新保存时可能移除这些设置。".into()
    } else {
        return None;
    };
    Some(NoticeBanner {
        level: NoticeLevel::Warn,
        title: "已保存 .xls，部分透视表功能需要 CELLAN".into(),
        detail, actions: Vec::new(), tag: Some("biff8_report_compat"), target_doc_uid: Some(uid),
    })
}

fn describe_remaining_dirty_flags(wb: &Workbook) -> String {
    let mut parts: Vec<String> = Vec::new();
    if wb.names_dirty {
        parts.push("names".into());
    }
    if wb.protection_dirty {
        parts.push("protection".into());
    }
    if wb.file_sharing_dirty {
        parts.push("file_sharing".into());
    }
    if !wb.pivots_removed_parts.is_empty() {
        parts.push("pivots_removed".into());
    }
    if wb.pivots.iter().any(|p| p.modified || p.needs_rebuild(wb)) {
        parts.push("pivots".into());
    }
    let mut dirty_sheets = 0usize;
    for sh in &wb.sheets {
        let mut flags: Vec<&'static str> = Vec::new();
        if sh.edited {
            flags.push("edited");
        }
        if !sh.cleared.is_empty() {
            flags.push("cleared");
        }
        if sh.styles_dirty
            || sh.row_styles_dirty
            || sh.col_styles_dirty
            || !sh.style_edits.is_empty()
        {
            flags.push("styles");
        }
        if sh.charts_dirty {
            flags.push("charts");
        }
        if sh.pictures_dirty {
            flags.push("pictures");
        }
        if sh.textboxes_dirty {
            flags.push("textboxes");
        }
        if sh.page_dirty {
            flags.push("page");
        }
        if sh.cf_dirty {
            flags.push("cf");
        }
        if sh.dv_dirty {
            flags.push("dv");
        }
        if sh.layout_dirty {
            flags.push("layout");
        }
        if sh.filter_dirty || sh.tables_dirty {
            flags.push("filter/tables");
        }
        if sh.merges_dirty
            || sh.notes_dirty
            || sh.threads_dirty
            || sh.freeze_dirty
            || sh.hyperlinks_dirty
            || sh.rich_dirty
            || sh.sparklines_dirty
            || sh.protect_dirty
            || sh.protected_ranges_dirty
            || sh.view_dirty
            || sh.tab_color_dirty
            || sh.outline_pr_dirty
            || sh.scenarios_dirty
            || sh.ignored_errors_dirty
            || sh.hidden_dirty
            || sh.foreign_anchors_dirty
        {
            flags.push("meta");
        }
        if !flags.is_empty() {
            dirty_sheets += 1;
            if dirty_sheets <= 4 {
                parts.push(format!("{}[{}]", sh.name, flags.join(",")));
            }
        }
    }
    if dirty_sheets > 4 {
        parts.push(format!("等共 {dirty_sheets} 张工作表"));
    }
    if parts.is_empty() {
        "文件已写入磁盘，但保存回执未能消除未保存标记，已停止自动重试。可点击「另存为」保留副本，或「重试」/「不保存」关闭。".into()
    } else {
        format!(
            "文件已写入磁盘，但保存回执未能消除未保存标记（残留：{}），已停止自动重试。可点击「另存为」保留副本，或「重试」/「不保存」关闭。",
            parts.join("；")
        )
    }
}

/// Circuit breaker for close-time saves that succeed on disk yet fail to clear `wb.dirty` after
/// receipt adoption with no concurrent user edit. Returns a user-facing diagnostic when tripped.
fn check_close_save_convergence(
    wb: &Workbook,
    tasks: &mut DocumentTasks,
    doc_gen_before_poll: u64,
    is_closing: bool,
    receipt_check: Option<crate::document_tasks::SaveReceiptCheck>,
) -> Option<String> {
    if !wb.dirty {
        tasks.close_save_stall_count = 0;
        return None;
    }
    let Some(check) = receipt_check else {
        tasks.close_save_stall_count = 0;
        return None;
    };
    if check.dirty_before_adopt || !is_closing {
        tasks.close_save_stall_count = 0;
        return None;
    }
    // Zero edits and zero background recalculation adoptions occurred while this save ran,
    // yet receipt adoption still marked `wb.dirty = true`: deterministic non-convergence -> trip immediately.
    let gen_unchanged = check.bg_adopted_gen_bumps == 0
        && check
            .save_start_gen
            .is_some_and(|start| start == doc_gen_before_poll);
    tasks.close_save_stall_count = tasks.close_save_stall_count.saturating_add(1);
    let stall_limit = if gen_unchanged { 1 } else { 2 };
    if tasks.close_save_stall_count >= stall_limit {
        tasks.close_save_stall_count = 0;
        Some(describe_remaining_dirty_flags(wb))
    } else {
        None
    }
}

/// Recheck the session before accepting a copy, even after the tab was parked.
/// The more expensive picture comparison runs only when the receipt arrives.
fn check_picture_copy(
    tasks: &mut DocumentTasks,
    doc: &crate::doc_session::DocState,
    uid: u64,
    generation: u64,
) -> bool {
    let Some(copy) = &mut tasks.picture_copy else { return false };
    copy.check_session(uid, generation, &doc.collab.media);
    true
}

fn finish_picture_copy(doc: &mut crate::doc_session::DocState) {
    doc.collab.media.clear();
    doc.load.clear_notice_tag(MISSING_PICTURES_TAG);
}

const SEPARATE_COPY: &str = "副本已另存。工作簿或协作状态已变化，当前文档仍保留在原位置。";

/// Poll each save against the workbook that owns its channel, even off-screen.
pub(crate) fn poll_save<H: DocIoHost>(host: &mut H) {
    host.poll_history_warnings();
    // Close and mandatory update handle their own timeout and retry prompts.
    {
        let (c, _) = host.io_mut();
        if !c.workspace.save_all_before_exit && c.workspace.tab_close_confirm.is_none()
            && c.workspace.pending_tab_closes.is_empty()
        {
            crate::mandatory_update::expire_unconfirmed_saves(
                *c.doc_uid, &mut c.doc.collab, &mut c.doc.load, &mut c.workspace.tabs, c.status,
            );
        }
    }
    if host.io_ref().0.tasks.saving.is_some()
        && !host.io_ref().0.doc.calc.pending_dep_updates.is_empty()
    {
        let _ = host.flush_pending_dep_updates();
    }
    let mut close_failure: Option<(u64, String)> = None;
    let mut leave_source: Option<Option<PathBuf>> = None;
    let mut active_applied = false;
    let mut active_partial_adopted = false;
    let mut active_cancel_stale_bg = false;
    let mut active_recalc_prev_gen: Option<u64> = None;
    let mut clear_load_incomplete = false;
    let mut clear_save_converge_err = false;
    let mut clear_save_err = false;
    let mut clear_biff8_struct_ceiling = false;
    let mut clear_xls_bounds_limit = false;
    let mut clear_collab_join_notices = false;
    let mut prefill_join_addr: Option<String> = None;
    let mut active_rescue_rejoin = false;
    let mut parked_rescue_rejoin = None;
    let mut notices_to_set: Vec<NoticeBanner> = Vec::new();
    let mut quiet_notices_to_set: Vec<NoticeBanner> = Vec::new();
    let mut backup_saved: Vec<(u64, Option<PathBuf>, PathBuf)> = Vec::new();
    let mut saved_positions = Vec::new();
    let mut first_paths = Vec::new();
    {
        let (mut c, a) = host.io_mut();
        let mut export_failed = false;
        poll_csv_export(c.tasks, c.doc, *c.doc_uid, c.status, &mut export_failed);
        let pending_quiet = c.tasks.saving.as_ref().is_some_and(|s| s.quiet);
        let quiet = pending_quiet && c.tasks.autosave_retry_at.is_none();
        let saved_host = c
            .tasks
            .saving
            .as_ref()
            .and_then(|s| s.host.as_ref())
            .filter(|(id, _, _)| c.net.as_ref().is_some_and(|n| n.hosting && n.session_id == *id))
            .map(|(_, clock, cursor)| (*clock, *cursor));
        let new_path =
            c.tasks.saving.as_ref().is_some_and(|s| s.changes_path(c.wb.path.as_deref()));
        // A host naming an untitled room for the first time keeps sharing.
        // Save As to a different file detaches either role only on success.
        let previous_room = (new_path && c.net.as_ref().is_some_and(|n| !n.hosting || c.wb.path.is_some()))
            .then(|| c.wb.path.clone());
        let used_dirty_graph = c.tasks.saving.as_ref().is_some_and(|s| s.used_dirty_graph);
        if c.tasks.saving.is_some()
            && c.wb.dirty
            && c.doc.calc.deps_built
            && c.doc.calc.pending_dep_updates.is_empty()
        {
            c.tasks.save_poll_deps = Some(c.doc.calc.deps.clone());
        }
        let prev_path_for_backup = c.wb.path.clone();
        let prev_biff8_unmodeled = c.wb.biff8_unmodeled_objects.clone();
        let uid_for_backup = *c.doc_uid;
        let active_doc_gen_before_poll = *c.doc_gen;
        let previous = saved_host
            .filter(|_| c.wb.biff8_source.is_none())
            .and_then(|_| c.wb.shared_disk_digest_for_current_path());
        let picture_copy = check_picture_copy(c.tasks, c.doc, *c.doc_uid, *c.doc_gen);
        c.tasks.save_in_room = c.net.is_some();
        let exporting = c.tasks.exporting_copy;
        let poll_res = c.tasks.poll_save(c.wb);
        if exporting && c.tasks.saving.is_none() && poll_res.is_none() {
            *c.status = crate::i18n::pick("副本已保存，当前工作簿保持不变", "Copy saved. The current workbook is unchanged.").into();
        }
        if matches!(&poll_res, Some(Ok(_)))
            && let Some(deps) = c.tasks.save_poll_deps.take()
        {
            crate::recalc_sched::replace_deps(&mut c.doc.calc.deps, deps);
        }
        if picture_copy && c.tasks.saving.is_none() {
            match &poll_res {
                Some(Ok(_)) => finish_picture_copy(c.doc),
                None => *c.status = SEPARATE_COPY.into(),
                Some(Err(_)) => {}
            }
        }
        c.tasks.save_poll_deps = None;
        if let Some(result) = poll_res {
            let save_requesters = std::mem::take(&mut c.tasks.pending_save_requesters);
            match result {
                Ok((path, applied)) => {
                    let rescue_rejoin = c.tasks.take_saving_join();
                    let is_rescue_rejoin = rescue_rejoin.is_some();
                    let source_matches = rescue_rejoin.as_ref().is_some_and(|join|
                        prev_path_for_backup.as_ref() == Some(&join.original));
                    let receipt_check = c.tasks.take_last_save_receipt_check();
                    if !is_rescue_rejoin && !picture_copy && let Some(entries) = a.xlink_ref_history.get_mut(&uid_for_backup) {
                        for e in entries {
                            e.mark_saved(receipt_check.and_then(|check| check.save_start_gen));
                        }
                    }
                    if new_path && !is_rescue_rejoin && !picture_copy
                        && prev_path_for_backup.is_none() && c.wb.path.as_ref() == Some(&path)
                    {
                        first_paths.push((uid_for_backup, path.clone()));
                    }
                    backup_saved.push((
                        uid_for_backup,
                        if is_rescue_rejoin {
                            None
                        } else {
                            prev_path_for_backup
                        },
                        path.clone(),
                    ));
                    if c.wb.path.as_ref() == Some(&path) {
                        crate::ui_prefs::refresh_views_after_save(c.wb, &mut c.doc.analysis.views, new_path);
                    }
                    c.doc.collab.clear_foreign_host_block();
                    clear_save_err = true;
                    if let Some(pos) = crate::open_positions::capture_from_doc(
                        c.wb,
                        *c.sheet_idx,
                        *c.sel,
                        c.doc.view.scroll,
                        &c.doc.view.sheet_views,
                        c.tasks.open_rx.is_some() || c.tasks.open_path.is_some(),
                    ) {
                        saved_positions.push(pos);
                    }
                    let partial = !applied
                        && c.tasks.last_save_adoption == SaveCalcAdoption::PartialAdopted;
                    if applied || partial {
                        if applied {
                            active_applied = true;
                            c.doc.calc.deps_built &= used_dirty_graph;
                        } else {
                            active_partial_adopted = true;
                            if !c.tasks.needs_full {
                                active_cancel_stale_bg = true;
                            }
                        }
                        active_recalc_prev_gen = Some(*c.doc_gen);
                        *c.doc_gen = c.doc_gen.wrapping_add(1);
                        c.doc.calc.note_recalc_gen_bump();
                    }
                    if new_path {
                        // A room hosts a particular file. Future saves of this
                        // copy must never acknowledge a write to the old path.
                        leave_source = previous_room;
                        c.doc.collab.delegated_save_pending = None;
                        c.tasks.queued_save_requesters.clear();
                        clear_collab_join_notices = true;
                        *a.recent_cache = None;
                        let uid = *c.doc_uid;
                        a.xlink_resolved.retain(|&(doc_uid, _), _| doc_uid != uid);
                        super::xlinks::clear_published_tab_bindings(
                            a.xlink_tab_uids, uid, &c.wb.links,
                        );
                        a.xlink_tab_gens.retain(|&(doc_uid, _), _| doc_uid != uid);
                        if !applied
                            && !c.wb.calc_manual
                            && !c.doc.calc.manual_calc
                            && crate::document_tasks::workbook_has_env_formula(c.wb)
                        {
                            c.tasks.needs_full = true;
                        }
                    }
                    // 另存成功后新文件是按当前已知内容完整写出的；诊断清掉，
                    // 后续对这份新文件的覆盖保存不再被旧文件的缺口挡住。
                    let biff8_receipt = c.tasks.last_biff8_save_receipt.take();
                    let ooxml_charts = c.tasks.last_ooxml_chart_save_receipt.take();
                    if let Some((before, after)) = c.tasks.last_save_pivots_rebase.take() {
                        c.doc.collab.shift_intro.rebase_pivots_after_save(before, after);
                    }
                    if c.wb
                        .path
                        .as_deref()
                        .is_some_and(|p| single_instance::same_save_spelling(p, &path))
                    {
                        if c.wb.xlsb_source.is_none() && c.wb.biff8_source.is_none() {
                            c.doc.load.load_diag = None;
                            c.doc.load.show_load_diag = false;
                            c.wb.load_incomplete = false;
                            clear_load_incomplete = true;
                        }
                        if !c.wb.dirty || c.wb.biff8_source.is_none() {
                            clear_biff8_struct_ceiling = true;
                        }
                        if !super::xls_bounds_guard::enforces_xls_grid_bounds(c.wb) {
                            clear_xls_bounds_limit = true;
                        }
                        c.tasks.base_hash_rx = None;
                        c.doc.collab.wb_base_hash = saved_base_hash(c.wb, biff8_receipt.as_ref());
                        if let (Some(net), Some((clock, cursor))) = (&*c.net, saved_host) {
                            net.invalidate_host_media_digest_cache();
                            net.notify_saved_receipt_with_digest(
                                clock,
                                cursor,
                                biff8_receipt,
                                ooxml_charts,
                                Some(c.doc.collab.wb_base_hash.clone()),
                                shared_revision(previous, c.wb),
                            );
                        }
                    }
                    let active_closing = c.workspace.save_all_before_exit
                        || c.workspace.pending_tab_closes.contains(c.doc_uid);
                    let convergence_err = check_close_save_convergence(
                        c.wb,
                        c.tasks,
                        active_doc_gen_before_poll,
                        active_closing,
                        receipt_check,
                    );
                    if !c.wb.dirty {
                        recovery::retire(a.recovery_worker, *c.doc_uid);
                        a.recovery_inflight_gen.remove(c.doc_uid);
                        a.recovery_saved_gen.remove(c.doc_uid);
                        c.workspace.close_confirmed_uids.remove(c.doc_uid);
                        clear_save_converge_err = true;
                    } else if let Some(ref detail) = convergence_err {
                        c.workspace.close_confirmed_uids.remove(c.doc_uid);
                        close_failure = Some((*c.doc_uid, detail.clone()));
                        notices_to_set.push(NoticeBanner {
                            level: NoticeLevel::Warn,
                            title: "保存后状态未收敛，已停止自动重试".into(),
                            detail: detail.clone(),
                            actions: save_failure_actions(false, false),
                            tag: Some("save_converge_err"),
                            target_doc_uid: Some(*c.doc_uid),
                        });
                    }
                    let my_pk = a.audit_keypair.as_ref().map(|k| k.pubkey_hex.clone());
                    let (audit_note, xls_dropped_audit) = H::on_audit_save_completed(
                        c.wb,
                        &mut c.doc.audit.audit_state,
                        c.tasks,
                        c.net.as_ref(),
                        &path,
                        my_pk.as_deref(),
                    );
                    if let Some(mut join) = rescue_rejoin {
                        join.step = JoinStep::AwaitingReload;
                        if source_matches && join.matches(*c.doc_uid, *c.doc_gen, c.doc, c.wb)
                            && join.accepts_copy(&path, receipt_check, active_doc_gen_before_poll)
                        {
                            active_rescue_rejoin = true;
                            c.tasks.member_join = Some(join);
                            clear_collab_join_notices = true;
                        } else {
                            *c.status = crate::i18n::pick(
                                "本地副本已保存，但保存期间有新改动，未自动重新加载原文件；请再次保存后再加入协作",
                                "Local copy saved, but new edits occurred during save; skipped auto-reload",
                            )
                            .into();
                        }
                    }
                    if !active_rescue_rejoin {
                        if xls_dropped_audit {
                            notices_to_set.push(NoticeBanner {
                                level: NoticeLevel::Warn,
                                title: "另存为 .xls 已停止编辑审计".into(),
                                detail: "旧版 .xls 格式不支持内嵌编辑审计记录，新保存的文件不含审计链；如需保留审计链请另存为 .xlsx。".into(),
                                actions: Vec::new(),
                                tag: Some("audit_xls_loss"),
                                target_doc_uid: Some(*c.doc_uid),
                            });
                        } else {
                            audit_ui::sync_audit_notice_for(
                                &mut c.doc.load.notice,
                                c.doc.audit.audit_state.verification.as_ref(),
                                *c.doc_uid,
                            );
                        }
                        if !prev_biff8_unmodeled.is_empty() && c.wb.biff8_source.is_none() {
                            let fname = path.file_name().unwrap_or_default().to_string_lossy();
                            notices_to_set.push(NoticeBanner {
                                level: NoticeLevel::Warn,
                                title: "新副本未包含原 .xls 中的未建模对象".into(),
                                detail: format!(
                                    "已另存至 {fname}；原 .xls 中的{}未写入此副本（原 .xls 文件本身仍完整保留）。",
                                    prev_biff8_unmodeled.join("、")
                                ),
                                actions: Vec::new(),
                                tag: Some("biff8_unmodeled_dropped"),
                                target_doc_uid: Some(*c.doc_uid),
                            });
                        } else if !xls_dropped_audit
                            && !quiet
                            && let Some(notice) = biff8_report_notice(c.wb, *c.doc_uid)
                        {
                            notices_to_set.push(notice);
                        }
                        if !quiet && !is_rescue_rejoin {
                            *c.status = if let Some(detail) = convergence_err {
                                detail
                            } else if let Some(note) = audit_note {
                                note
                            } else if c.wb.dirty {
                                "仍有新改动待保存".into()
                            } else if c.wb.document_signature_source.is_some() {
                                "已保存并重新签名".into()
                            } else if c.net.as_ref().is_some_and(|net| !net.hosting) {
                                crate::i18n::pick("本地副本已保存", "Local copy saved").into()
                            } else {
                                "已保存".into()
                            };
                        }
                    }
                }
                Err(error) => {
                    let foreign_host = !new_path && crate::document_tasks::is_foreign_host_save_error(&error);
                    let parsed_foreign = foreign_host
                        .then(|| crate::document_tasks::parse_foreign_host_save_error(&error))
                        .flatten();
                    let had_rescue_rejoin = c.tasks.take_saving_join().is_some();
                    if foreign_host
                        && let Some((user, host_addr)) = parsed_foreign
                    {
                        if let Some(wb_path) = c.wb.path.clone()
                            && c.doc.collab.foreign_host_for_path(Some(&wb_path)).is_none()
                        {
                            c.doc.collab.set_foreign_host_block(
                                wb_path,
                                host_addr.clone(),
                                user.clone(),
                                String::new(),
                                crate::doc_session::ForeignHostBlockReason::SaveIntercepted,
                            );
                        }
                        if c.doc.collab.remote_editor.is_none() && !user.is_empty() {
                            c.doc.collab.remote_editor = Some(user);
                        }
                        if !host_addr.is_empty() {
                            prefill_join_addr = Some(host_addr);
                        }
                    }
                    let detail = format_save_error_detail(c.wb, error);
                    let mut all_requesters = save_requesters;
                    for site in std::mem::take(&mut c.tasks.queued_save_requesters) {
                        if !all_requesters.contains(&site) {
                            all_requesters.push(site);
                        }
                    }
                    if !all_requesters.is_empty()
                        && let Some(net) = c.net.as_ref().filter(|n| n.hosting)
                    {
                        for site in all_requesters {
                            net.reject_save_request(site, format!("主持人保存失败：{detail}"));
                        }
                    }
                    if c.workspace.save_all_before_exit
                        || c.workspace.pending_tab_closes.contains(c.doc_uid)
                    {
                        close_failure = Some((*c.doc_uid, detail.clone()));
                    }
                    let suppress_generic_foreign_save_err = foreign_host
                        && pending_quiet
                        && !had_rescue_rejoin
                        && has_specific_collab_block_banner(&c.doc.load);
                    if !suppress_generic_foreign_save_err {
                        let banner = if c.tasks.pictures.take_refused() {
                            missing_pictures_notice(*c.doc_uid, c.net.is_some())
                        } else {
                            NoticeBanner {
                                level: NoticeLevel::Error,
                                title: "保存失败".into(),
                                detail,
                                actions: save_failure_actions(
                                    new_path || c.tasks.autosave_paused_for_format.is_some(),
                                    foreign_host,
                                ),
                                tag: Some("save_err"),
                                target_doc_uid: Some(*c.doc_uid),
                            }
                        };
                        if pending_quiet && !had_rescue_rejoin {
                            quiet_notices_to_set.push(banner);
                        } else {
                            notices_to_set.push(banner);
                        }
                    }
                }
            };
        }
        let mut parked_save_err: Option<(NoticeBanner, bool)> = None;
        for tab in &mut c.workspace.tabs {
            let TabSlot::Parked(doc) = tab else { continue };
            poll_csv_export(
                &mut doc.core.tasks, &mut doc.state, doc.core.doc_uid, c.status,
                &mut export_failed,
            );
            let parked_pending_quiet = doc.core.tasks.saving.as_ref().is_some_and(|s| s.quiet);
            let saved_host = doc
                .core
                .tasks
                .saving
                .as_ref()
                .and_then(|s| s.host.as_ref())
                .filter(|(id, _, _)| {
                    doc.core
                        .net
                        .as_ref()
                        .is_some_and(|n| n.hosting && n.session_id == *id)
                })
                .map(|(_, clock, cursor)| (*clock, *cursor));
            let new_path = doc
                .core
                .tasks
                .saving
                .as_ref()
                .is_some_and(|s| s.changes_path(doc.core.wb.path.as_deref()));
            let previous_room = (new_path && doc.core.net.as_ref().is_some_and(|n| !n.hosting || doc.core.wb.path.is_some()))
                .then(|| doc.core.wb.path.clone());
            let used_dirty_graph = doc
                .core
                .tasks
                .saving
                .as_ref()
                .is_some_and(|s| s.used_dirty_graph);
            if doc.core.tasks.saving.is_some()
                && doc.core.wb.dirty
                && doc.state.calc.deps_built
                && doc.state.calc.pending_dep_updates.is_empty()
            {
                doc.core.tasks.save_poll_deps = Some(doc.state.calc.deps.clone());
            }
            let parked_prev_path = doc.core.wb.path.clone();
            let parked_prev_unmodeled = doc.core.wb.biff8_unmodeled_objects.clone();
            let parked_uid = doc.core.doc_uid;
            let parked_doc_gen_before_poll = doc.core.doc_gen;
            let previous = saved_host
                .filter(|_| doc.core.wb.biff8_source.is_none())
                .and_then(|_| doc.core.wb.shared_disk_digest_for_current_path());
            let picture_copy = check_picture_copy(
                &mut doc.core.tasks, &doc.state, doc.core.doc_uid, doc.core.doc_gen,
            );
            doc.core.tasks.save_in_room = doc.core.net.is_some();
            let exporting = doc.core.tasks.exporting_copy;
            if let Some(result) = doc.core.tasks.poll_save(&mut doc.core.wb) {
                if result.is_ok() && let Some(deps) = doc.core.tasks.save_poll_deps.take() {
                    crate::recalc_sched::replace_deps(&mut doc.state.calc.deps, deps);
                }
                if picture_copy && result.is_ok() {
                    finish_picture_copy(&mut doc.state);
                }
                let save_requesters = std::mem::take(&mut doc.core.tasks.pending_save_requesters);
                match result {
                    Ok((path, applied)) => {
                        let rescue_rejoin = doc.core.tasks.take_saving_join();
                        let is_rescue_rejoin = rescue_rejoin.is_some();
                        let source_matches = rescue_rejoin.as_ref().is_some_and(|join|
                            parked_prev_path.as_ref() == Some(&join.original));
                        let receipt_check = doc.core.tasks.take_last_save_receipt_check();
                        if !is_rescue_rejoin && !picture_copy && let Some(entries) = a.xlink_ref_history.get_mut(&parked_uid) {
                            for e in entries {
                                e.mark_saved(receipt_check.and_then(|check| check.save_start_gen));
                            }
                        }
                        if new_path && !is_rescue_rejoin && !picture_copy
                            && parked_prev_path.is_none() && doc.core.wb.path.as_ref() == Some(&path)
                        {
                            first_paths.push((parked_uid, path.clone()));
                        }
                        backup_saved.push((
                            parked_uid,
                            if is_rescue_rejoin {
                                None
                            } else {
                                parked_prev_path
                            },
                            path.clone(),
                        ));
                        if doc.core.wb.path.as_ref() == Some(&path) {
                            crate::ui_prefs::refresh_views_after_save(
                                &doc.core.wb, &mut doc.state.analysis.views, new_path,
                            );
                        }
                        doc.state.collab.clear_foreign_host_block();
                        doc.state.load.clear_notice_tag("save_err");
                        if let Some(pos) = crate::open_positions::capture_from_doc(
                            &doc.core.wb,
                            doc.core.sheet_idx,
                            doc.core.sel,
                            doc.state.view.scroll,
                            &doc.state.view.sheet_views,
                            doc.core.tasks.open_rx.is_some() || doc.core.tasks.open_path.is_some(),
                        ) {
                            saved_positions.push(pos);
                        }
                        if new_path {
                            if let Some(source) = previous_room {
                                H::stop_parked_doc_session_at(doc, source.as_deref());
                                doc.core.tasks.shared_autosave = None;
                                doc.state.collab.shared_client_source = None;
                                doc.state.collab.room_password.clear();
                                doc.core.tasks.autosave_after_detach = None;
                                doc.core.wb.host_has_open_password = false;
                            }
                            doc.state.collab.delegated_save_pending = None;
                            doc.core.tasks.queued_save_requesters.clear();
                            doc.state.load.clear_notice_tag("collab_fw_blocked");
                            doc.state.load.clear_notice_tag("collab_join_blocked_dirty");
                            doc.state.load.clear_notice_tag("collab_join_denied");
                            doc.state.load.clear_notice_tag("collab_lease_lost");
                            doc.state.load.clear_notice_tag("collab_conflict");
                            *a.recent_cache = None;
                            let uid = doc.core.doc_uid;
                            a.xlink_resolved.retain(|&(doc_uid, _), _| doc_uid != uid);
                            super::xlinks::clear_published_tab_bindings(
                                a.xlink_tab_uids, uid, &doc.core.wb.links,
                            );
                            a.xlink_tab_gens.retain(|&(doc_uid, _), _| doc_uid != uid);
                        }
                        let partial = !applied
                            && doc.core.tasks.last_save_adoption
                                == SaveCalcAdoption::PartialAdopted;
                        if applied || partial {
                            if applied {
                                doc.state.calc.deps_built &= used_dirty_graph;
                            }
                            if applied || !doc.core.tasks.needs_full {
                                crate::recalc_sched::cancel_document_recalc(&mut doc.state.calc);
                            }
                            doc.core.doc_gen = doc.core.doc_gen.wrapping_add(1);
                            doc.state.calc.note_recalc_gen_bump();
                        }
                        doc.title = path
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .into_owned();
                        // 挂起的文档保存成功同样要解除旧诊断：否则切回来还会拿
                        // 已经修好的旧缺口挡住保存。
                        let biff8_receipt = doc.core.tasks.last_biff8_save_receipt.take();
                        let ooxml_charts = doc.core.tasks.last_ooxml_chart_save_receipt.take();
                        if let Some((before, after)) =
                            doc.core.tasks.last_save_pivots_rebase.take()
                        {
                            doc.state.collab.shift_intro.rebase_pivots_after_save(before, after);
                        }
                        if doc
                            .core
                            .wb
                            .path
                            .as_deref()
                            .is_some_and(|p| single_instance::same_save_spelling(p, &path))
                        {
                            if doc.core.wb.xlsb_source.is_none()
                                && doc.core.wb.biff8_source.is_none()
                            {
                                doc.state.load.load_diag = None;
                                doc.state.load.show_load_diag = false;
                                doc.core.wb.load_incomplete = false;
                                doc.state.load.clear_notice_tag("load_incomplete");
                            }
                            if !doc.core.wb.dirty || doc.core.wb.biff8_source.is_none() {
                                doc.state.load.clear_notice_tag("biff8_struct_ceiling");
                            }
                            if !super::xls_bounds_guard::enforces_xls_grid_bounds(&doc.core.wb) {
                                doc.state.load.clear_notice_tag("xls_bounds_limit");
                            }
                            doc.core.tasks.base_hash_rx = None;
                            doc.state.collab.wb_base_hash =
                                saved_base_hash(&doc.core.wb, biff8_receipt.as_ref());
                            if let (Some(net), Some((clock, cursor))) =
                                (doc.core.net.as_ref(), saved_host)
                            {
                                net.invalidate_host_media_digest_cache();
                                net.notify_saved_receipt_with_digest(
                                    clock,
                                    cursor,
                                    biff8_receipt,
                                    ooxml_charts,
                                    Some(doc.state.collab.wb_base_hash.clone()),
                                    shared_revision(previous, &doc.core.wb),
                                );
                            }
                        }
                        let parked_closing = c.workspace.save_all_before_exit
                            || c.workspace.pending_tab_closes.contains(&doc.core.doc_uid);
                        let parked_convergence_err = check_close_save_convergence(
                            &doc.core.wb,
                            &mut doc.core.tasks,
                            parked_doc_gen_before_poll,
                            parked_closing,
                            receipt_check,
                        );
                        if !doc.core.wb.dirty {
                            recovery::retire(a.recovery_worker, doc.core.doc_uid);
                            a.recovery_inflight_gen.remove(&doc.core.doc_uid);
                            a.recovery_saved_gen.remove(&doc.core.doc_uid);
                            c.workspace.close_confirmed_uids.remove(&doc.core.doc_uid);
                            doc.state.load.clear_notice_tag("save_converge_err");
                        } else if let Some(ref detail) = parked_convergence_err {
                            c.workspace.close_confirmed_uids.remove(&doc.core.doc_uid);
                            close_failure.get_or_insert((doc.core.doc_uid, detail.clone()));
                            let banner = NoticeBanner {
                                level: NoticeLevel::Warn,
                                title: format!("{} 保存后状态未收敛，已停止自动重试", doc.title),
                                detail: detail.clone(),
                                actions: save_failure_actions(false, false),
                                tag: Some("save_converge_err"),
                                target_doc_uid: Some(doc.core.doc_uid),
                            };
                            doc.state.load.push_notice(banner.clone());
                            notices_to_set.push(banner);
                        }
                        let my_pk = a.audit_keypair.as_ref().map(|k| k.pubkey_hex.clone());
                        let (_note, xls_dropped_audit) = H::on_audit_save_completed(
                            &doc.core.wb,
                            &mut doc.state.audit.audit_state,
                            &mut doc.core.tasks,
                            doc.core.net.as_ref(),
                            &path,
                            my_pk.as_deref(),
                        );
                        if let Some(mut join) = rescue_rejoin {
                            join.step = JoinStep::AwaitingReload;
                            if source_matches && join.matches(parked_uid, doc.core.doc_gen, &doc.state, &doc.core.wb)
                                && join.accepts_copy(&path, receipt_check, parked_doc_gen_before_poll)
                            {
                                // At most one automatic switch. Every other copy remains
                                // claimable on its own tab, independent of receipt order.
                                parked_rescue_rejoin.get_or_insert(parked_uid);
                                doc.core.tasks.member_join = Some(join);
                            }
                        }
                        if xls_dropped_audit {
                            doc.state.load.push_notice(NoticeBanner {
                                level: NoticeLevel::Warn,
                                title: "另存为 .xls 已停止编辑审计".into(),
                                detail: "旧版 .xls 格式不支持内嵌编辑审计记录，新保存的文件不含审计链；如需保留审计链请另存为 .xlsx。".into(),
                                actions: Vec::new(),
                                tag: Some("audit_xls_loss"),
                                target_doc_uid: Some(doc.core.doc_uid),
                            });
                        } else {
                            audit_ui::sync_audit_notice_for(
                                &mut doc.state.load.notice,
                                doc.state.audit.audit_state.verification.as_ref(),
                                doc.core.doc_uid,
                            );
                            if !parked_prev_unmodeled.is_empty()
                                && doc.core.wb.biff8_source.is_none()
                            {
                                let fname = path.file_name().unwrap_or_default().to_string_lossy();
                                doc.state.load.push_notice(NoticeBanner {
                                    level: NoticeLevel::Warn,
                                    title: "新副本未包含原 .xls 中的未建模对象".into(),
                                    detail: format!(
                                        "已另存至 {fname}；原 .xls 中的{}未写入此副本（原 .xls 文件本身仍完整保留）。",
                                        parked_prev_unmodeled.join("、")
                                    ),
                                    actions: Vec::new(),
                                    tag: Some("biff8_unmodeled_dropped"),
                                    target_doc_uid: Some(doc.core.doc_uid),
                                });
                            } else if doc.state.load.notice.is_none()
                                && let Some(report_notice) =
                                    biff8_report_notice(&doc.core.wb, doc.core.doc_uid)
                            {
                                doc.state.load.push_notice(report_notice);
                            }
                        }
                    }
                    Err(error) => {
                        let foreign_host =
                            !new_path && crate::document_tasks::is_foreign_host_save_error(&error);
                        let parsed_foreign = foreign_host
                            .then(|| crate::document_tasks::parse_foreign_host_save_error(&error))
                            .flatten();
                        let had_rescue_rejoin = doc.core.tasks.take_saving_join().is_some();
                        if foreign_host
                            && let Some((user, host_addr)) = parsed_foreign
                        {
                            if let Some(wb_path) = doc.core.wb.path.clone()
                                && doc
                                    .state
                                    .collab
                                    .foreign_host_for_path(Some(&wb_path))
                                    .is_none()
                            {
                                doc.state.collab.set_foreign_host_block(
                                    wb_path,
                                    host_addr,
                                    user.clone(),
                                    String::new(),
                                    crate::doc_session::ForeignHostBlockReason::SaveIntercepted,
                                );
                            }
                            if doc.state.collab.remote_editor.is_none() && !user.is_empty() {
                                doc.state.collab.remote_editor = Some(user);
                            }
                        }
                        let detail = format_save_error_detail(&doc.core.wb, error);
                        let mut all_requesters = save_requesters;
                        for site in std::mem::take(&mut doc.core.tasks.queued_save_requesters) {
                            if !all_requesters.contains(&site) {
                                all_requesters.push(site);
                            }
                        }
                        if !all_requesters.is_empty()
                            && let Some(net) = doc.core.net.as_ref().filter(|n| n.hosting)
                        {
                            for site in all_requesters {
                                net.reject_save_request(site, format!("主持人保存失败：{detail}"));
                            }
                        }
                        if c.workspace.save_all_before_exit
                            || c.workspace.pending_tab_closes.contains(&doc.core.doc_uid)
                        {
                            close_failure.get_or_insert((doc.core.doc_uid, detail.clone()));
                        }
                        let suppress_generic_foreign_save_err = foreign_host
                            && parked_pending_quiet
                            && !had_rescue_rejoin
                            && has_specific_collab_block_banner(&doc.state.load);
                        if !suppress_generic_foreign_save_err {
                            // Keep the same destination and choices on the originating
                            // tab and on the failure forwarded to the visible tab.
                            let banner = NoticeBanner {
                                level: NoticeLevel::Error,
                                title: format!("{} 保存失败", doc.title),
                                detail,
                                actions: save_failure_actions(
                                    new_path || doc.core.tasks.autosave_paused_for_format.is_some(),
                                    foreign_host,
                                ),
                                tag: Some("save_err"),
                                target_doc_uid: Some(doc.core.doc_uid),
                            };
                            doc.state.load.push_notice(if doc.core.tasks.pictures.take_refused() {
                                missing_pictures_notice(doc.core.doc_uid, doc.core.net.is_some())
                            } else {
                                banner.clone()
                            });
                            parked_save_err = Some((banner, parked_pending_quiet && !had_rescue_rejoin));
                        }
                    }
                }
            } else if exporting && doc.core.tasks.saving.is_none() {
                *c.status = crate::i18n::pick("副本已保存，当前工作簿保持不变", "Copy saved. The current workbook is unchanged.").into();
            } else if picture_copy && doc.core.tasks.saving.is_none() {
                *c.status = SEPARATE_COPY.into();
            }
            doc.core.tasks.save_poll_deps = None;
        }
        if export_failed {
            abort_exit(&mut c);
        }
        if let Some((banner, quiet_parked)) = parked_save_err {
            if quiet_parked {
                quiet_notices_to_set.push(banner);
            } else {
                notices_to_set.push(banner);
            }
        }
    }
    // Take the cross-process position lock and reload the store just once for
    // all successful saves in this poll, in the original active/parked order.
    crate::open_positions::save_positions(&saved_positions);
    if active_applied || active_cancel_stale_bg {
        host.cancel_silent_recalc();
    }
    if active_applied || active_partial_adopted {
        host.invalidate_cf_stats();
    }
    if let Some(prev_gen) = active_recalc_prev_gen {
        host.ai_recalculated(prev_gen);
    }
    if let Some(source) = leave_source {
        host.leave_session_at(source.as_deref());
        let (c, _) = host.io_mut();
        c.doc.collab.shared_client_source = None;
        c.doc.collab.room_password.clear();
        c.tasks.autosave_after_detach = None;
        c.wb.host_has_open_password = false;
        *c.status = crate::i18n::pick("已另存为独立文件，后续编辑不会同步到原工作簿", "Saved as a separate file. Further edits will not sync to the original.").into();
    }
    if let Some(addr) = prefill_join_addr {
        host.set_join_addr_if_empty(addr);
    }
    if clear_load_incomplete {
        host.clear_notice_tag("load_incomplete");
    }
    if clear_save_converge_err {
        host.clear_notice_tag("save_converge_err");
    }
    if clear_save_err {
        host.clear_notice_tag("save_err");
    }
    if clear_biff8_struct_ceiling {
        host.clear_notice_tag("biff8_struct_ceiling");
    }
    if clear_xls_bounds_limit {
        host.clear_notice_tag("xls_bounds_limit");
    }
    if clear_collab_join_notices {
        host.clear_notice_tag("collab_fw_blocked");
        host.clear_notice_tag("collab_join_blocked_dirty");
        host.clear_notice_tag("collab_join_denied");
        host.clear_notice_tag("collab_lease_lost");
        host.clear_notice_tag("collab_conflict");
    }
    for notice in notices_to_set {
        host.set_notice(notice);
    }
    for notice in quiet_notices_to_set {
        host.set_notice_quiet(notice);
    }
    for (uid, old_path, new_path) in backup_saved {
        host.on_backup_doc_saved(uid, old_path, new_path);
    }
    for (uid, path) in first_paths {
        host.on_first_source_path(uid, &path);
    }
    super::open::resume_saved_member_join(host, parked_rescue_rejoin);
    let no_confirm = host.io_mut().0.workspace.tab_close_confirm.is_none();
    if let Some((uid, error)) = close_failure.filter(|_| no_confirm) {
        pause_close(host, uid, Some(error));
    }
}

pub(crate) fn has_pending_save(host: &impl DocIoHost) -> bool {
    if host.pivot_has_save_after_refresh() {
        return true;
    }
    let (c, _) = host.io_ref();
    c.tasks.saving.is_some() || c.tasks.csv_export.is_some()
        || c.net.as_ref().is_some_and(|n| n.has_pending_host_writes())
        || c.workspace
            .tabs
            .iter()
            .any(|tab| matches!(tab, TabSlot::Parked(doc) if doc.core.tasks.saving.is_some()
                || doc.core.tasks.csv_export.is_some()
                || doc.core.net.as_ref().is_some_and(|n| n.has_pending_host_writes())
                || doc.state.calc.parked_pivot.as_ref().is_some_and(|p| p.has_pending_save())))
}

pub(crate) fn guest_can_save_local_copy(host: &impl DocIoHost) -> bool {
    let delegated = host.is_delegated_collab_client();
    let (c, _) = host.io_ref();
    c.doc.collab.joined_doc
        && !c.doc.collab.room_lost
        && c.tasks.autosave_after_detach != Some(false)
        && !delegated
}

pub(crate) fn closing_document(host: &impl DocIoHost, uid: u64) -> bool {
    let (c, _) = host.io_ref();
    c.workspace.save_all_before_exit
        || c.workspace.tab_close_confirm == Some(uid)
        || c.workspace.pending_tab_closes.contains(&uid)
}

/// Per-window pacing only. Pending work stays on its document and is rechecked
/// after every tab switch, permission change or close request.
#[derive(Default)]
pub(crate) struct AutosavePace {
    priority: Option<crate::recalc_sched::ThreadPriorityGuard>,
    not_before: Option<Instant>,
    waiting_since: Option<Instant>,
    dispatch_seq: u64,
    last_dispatched_index: Option<usize>,
    last_dispatch_order: std::collections::HashMap<u64, u64>,
}

impl AutosavePace {
    const GAP: Duration = Duration::from_millis(500);
    const MAX_TRACKED_UIDS: usize = 64;

    // Switching back to normal after every frame can cost an entire Windows
    // scheduling quantum under contention. Hold only while the save competes.
    pub(crate) fn prioritize_window(&mut self, competing: bool) {
        if !competing {
            self.priority = None;
        } else if self.priority.is_none() {
            self.priority = crate::recalc_sched::ThreadPriorityGuard::shared_autosave();
        }
    }

    pub(crate) fn note_slow_frame(&mut self, now: Instant) {
        self.not_before = Some(now + Self::GAP);
    }

    fn defer(&mut self, now: Instant, first: Instant, pressure: bool) -> bool {
        // Never let repeated slow frames indefinitely postpone the next eligible
        // book. A running large save owns its slot until its receipt (including
        // failure) is consumed.
        if pressure || self.not_before.is_some_and(|until| now < until) {
            let waiting = *self.waiting_since.get_or_insert(now);
            if now.saturating_duration_since(waiting) < Duration::from_secs(2)
                && now.saturating_duration_since(first) < Duration::from_secs(60)
            {
                return true;
            }
        }
        self.waiting_since = None;
        self.not_before = Some(now + Self::GAP);
        false
    }

    fn defer_wait(&self, now: Instant) -> Duration {
        self.not_before
            .and_then(|until| until.checked_duration_since(now))
            .map(|rem| rem.clamp(Duration::from_millis(20), Duration::from_millis(250)))
            .unwrap_or(Duration::from_millis(100))
    }

    /// Pick the fairest due large tab:
    /// 1. Oldest `autosave_dirty_since` first (no parked tab starved while active tab edits);
    /// 2. Lowest `last_dispatch_order` on ties (never-dispatched / least-recently-dispatched first);
    /// 3. Round-robin tab index rotation past `last_dispatched_index` on full ties.
    fn pick_next_large(
        &self,
        candidates: &[(usize, u64, Instant)],
        tab_count: usize,
    ) -> Option<(usize, u64, Instant)> {
        if candidates.is_empty() {
            return None;
        }
        let n = tab_count.max(1);
        let rr_start = self
            .last_dispatched_index
            .map_or(0, |last| (last + 1) % n);
        candidates
            .iter()
            .copied()
            .min_by_key(|&(index, uid, first)| {
                let order = self.last_dispatch_order.get(&uid).copied().unwrap_or(0);
                let rr = (index + n - (rr_start % n)) % n;
                (first, order, rr)
            })
    }

    fn record_large_dispatch(&mut self, index: usize, uid: u64) {
        self.dispatch_seq = self.dispatch_seq.wrapping_add(1).max(1);
        self.last_dispatched_index = Some(index);
        if self.last_dispatch_order.len() >= Self::MAX_TRACKED_UIDS
            && !self.last_dispatch_order.contains_key(&uid)
            && let Some(oldest_uid) = self
                .last_dispatch_order
                .iter()
                .min_by_key(|(_, seq)| **seq)
                .map(|(k, _)| *k)
        {
            self.last_dispatch_order.remove(&oldest_uid);
        }
        self.last_dispatch_order.insert(uid, self.dispatch_seq);
    }
}

#[test]
fn autosave_pacing_bounds_contention_and_respects_the_dirty_deadline() {
    let mut pace = AutosavePace::default();
    let now = Instant::now();
    let dirty = now - Duration::from_secs(5);
    assert!(!pace.defer(now, dirty, false));
    assert!(pace.defer(now + Duration::from_millis(499), dirty, false));
    assert!(!pace.defer(now + Duration::from_millis(500), dirty, false));
    let next = now + Duration::from_secs(1);
    pace.note_slow_frame(next);
    assert!(pace.defer(next, dirty, false));
    assert!(pace.defer(next + Duration::from_secs(1), dirty, true));
    assert!(!pace.defer(next + Duration::from_secs(2), dirty, true));
    assert!(!pace.defer(next + Duration::from_secs(3), now - Duration::from_secs(60), true));
}

#[cfg(test)]
mod p2_sched_tests {
    use super::*;

    #[test]
    fn autosave_pace_round_robin_fairness_and_no_starvation_under_continuous_edits() {
        let mut pace = AutosavePace::default();
        let now = Instant::now();

        // 1. Equal dirty timestamps across 5 large tabs round-robin fairly across all 5 tabs.
        let same_first = now - Duration::from_secs(10);
        let cands: Vec<(usize, u64, Instant)> =
            (0..5).map(|i| (i, 100 + i as u64, same_first)).collect();
        let mut order = Vec::new();
        for _ in 0..10 {
            let (idx, uid, _) = pace.pick_next_large(&cands, 5).unwrap();
            pace.record_large_dispatch(idx, uid);
            order.push(idx);
        }
        assert_eq!(order, vec![0, 1, 2, 3, 4, 0, 1, 2, 3, 4]);

        // 2. Active tab 0 continuously receives new edits (newer `first_dirty` after saving),
        //    while parked tabs 1..4 remain waiting: parked tabs 1..4 MUST all drain before tab 0
        //    gets a second slot (zero starvation).
        let mut pace2 = AutosavePace::default();
        let mut tab_first = [
            now - Duration::from_secs(30),
            now - Duration::from_secs(29),
            now - Duration::from_secs(28),
            now - Duration::from_secs(27),
            now - Duration::from_secs(26),
        ];
        let mut served = Vec::new();
        for step in 0..5u64 {
            let cands: Vec<(usize, u64, Instant)> = (0..5)
                .map(|i| (i, 200 + i as u64, tab_first[i]))
                .collect();
            let (idx, uid, _) = pace2.pick_next_large(&cands, 5).unwrap();
            pace2.record_large_dispatch(idx, uid);
            served.push(idx);
            // Simulate tab 0 immediately becoming dirty again after saving!
            tab_first[idx] = now + Duration::from_millis(10 * (step + 1));
        }
        assert_eq!(
            served,
            vec![0, 1, 2, 3, 4],
            "all 4 parked tabs must be served before re-edited active tab 0 gets a second slot"
        );

        // 3. Bounded tracking map (M9 memory bound across many closed/reopened tabs).
        for uid in 1..=120u64 {
            pace2.record_large_dispatch((uid as usize) % 5, uid);
        }
        assert!(pace2.last_dispatch_order.len() <= AutosavePace::MAX_TRACKED_UIDS);
    }

    #[test]
    fn check_save_host_skips_probes_for_active_host_caches_stale_dead_and_blocks_external_takeover()
    {
        let env = crate::test_env::TestEnv::new("p2-check-save-host");
        let path = env.path("shared_ledger.xlsx");
        let other_path = env.path("unrelated_tab.xlsx");
        std::fs::write(&path, b"dummy").unwrap();
        std::fs::write(&other_path, b"dummy").unwrap();

        session_lock::reset_save_check_probe_calls_for_test();

        // 1. Active host owns the `.lock` card: `check_save_host` returns `None` with 0 TCP probes.
        session_lock::write_session(&path, "127.0.0.1:49999", "host-a", "sess-host-a", 100)
            .unwrap();
        assert_eq!(check_save_host(&path, Some("sess-host-a")), None);
        assert_eq!(
            session_lock::save_check_probe_calls_for_test(),
            0,
            "live host owning .lock must never run a TCP self-probe"
        );

        // 2. Unrelated tab's async lock write must not break or stall this file's check.
        session_lock::enqueue_write_session_full(
            other_path.clone(),
            "127.0.0.1:49998".into(),
            vec!["127.0.0.1:49998".into()],
            "host-b".into(),
            "sess-host-b".into(),
            200,
            String::new(),
            Some(2),
            false,
        );
        assert_eq!(check_save_host(&path, Some("sess-host-a")), None);
        assert_eq!(session_lock::save_check_probe_calls_for_test(), 0);
        session_lock::flush_io_queue();

        // 3. Stale dead leftover `.lock` from a crashed host: probes once, then hits dead cache
        //    on repeated saves instead of re-probing every autosave.
        let closed_port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let card = session_lock::lock_path(&path);
        let stale_beat = session_lock::now_secs().saturating_sub(session_lock::STALE_SECS + 120);
        let stale_body = format!(
            "version=2\nfile=shared_ledger.xlsx\nhost=127.0.0.1:{closed_port}\nuser=dead-host\nmachine=DEADBOX\npid=99999\nbeat={stale_beat}\nsession=sess-dead-old\nstarted_ms=50\n"
        );
        std::fs::write(&card, stale_body).unwrap();
        let old_mtime =
            std::time::SystemTime::now() - Duration::from_secs(session_lock::STALE_SECS + 120);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&card)
            .unwrap()
            .set_modified(old_mtime)
            .unwrap();

        assert_eq!(check_save_host(&path, Some("sess-host-a")), None);
        assert_eq!(
            session_lock::save_check_probe_calls_for_test(),
            1,
            "first save against stale dead lock must probe once"
        );
        assert_eq!(
            session_lock::save_check_fs_age_calls_for_test(),
            1,
            "first stale dead lock miss must verify filesystem staleness before caching"
        );
        assert_eq!(check_save_host(&path, Some("sess-host-a")), None);
        assert_eq!(
            session_lock::save_check_probe_calls_for_test(),
            1,
            "unchanged stale dead lock must hit dead-probe cache without re-probing"
        );
        assert_eq!(
            session_lock::save_check_fs_age_calls_for_test(),
            1,
            "dead-probe cache hit must perform zero fs_file_age_secs temp-file writes"
        );

        // 4. Clock-skewed live foreign host (stale beat, live TCP listener): must NEVER run
        //    extra fs_file_age_secs temp-file probes in `probe_host_for_save_check` and must
        //    immediately block overwrite!
        let takeover_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let takeover_addr = takeover_listener.local_addr().unwrap().to_string();
        takeover_listener.set_nonblocking(true).unwrap();
        let skewed_body = format!(
            "version=2\nfile=shared_ledger.xlsx\nhost={takeover_addr}\nuser=external-host\nmachine=OTHERBOX\npid=88888\nbeat={stale_beat}\nsession=sess-external-takeover\nstarted_ms=300\n"
        );
        std::fs::write(&card, skewed_body).unwrap();
        let blocked = check_save_host(&path, Some("sess-host-a"));
        assert!(
            blocked
                .as_deref()
                .is_some_and(|m| m.contains("external-host") && m.contains("已阻止直接覆盖")),
            "external host takeover must be detected and block overwrite immediately, got {blocked:?}"
        );
        assert_eq!(
            session_lock::save_check_probe_calls_for_test(),
            2,
            "external takeover must bypass dead cache and probe live foreign host"
        );
        assert_eq!(
            session_lock::save_check_fs_age_calls_for_test(),
            1,
            "live reachable clock-skewed foreign host must not trigger dead-cache fs_file_age_secs write"
        );
        assert!(
            takeover_listener.accept().is_ok(),
            "takeover listener must have received the live probe connection"
        );
    }
}

/// Write committed edits from every eligible workbook. An in-cell draft remains
/// in the editor until committed, including while its workbook is saving.
pub(crate) fn tick_autosave<H: DocIoHost>(host: &mut H, ctx: Option<&egui::Context>) {
    {
        let (c, _) = host.io_mut();
        if c.net.as_ref().is_some_and(|n| n.hosting) {
            c.tasks.autosave_after_detach = None;
        }
    }
    let now = Instant::now();
    let guest_copy_ok = guest_can_save_local_copy(host);
    let pivot_running = host.pivot_bg_running();
    let is_editing = host.is_editing()
        || host.is_note_editing()
        || ctx.is_some_and(|c| c.wants_keyboard_input());
    let (tab_count, dirty_large_tabs) = {
        let (c, _) = host.io_ref();
        let count = c.workspace.tabs.len();
        let dirty_large = c
            .workspace
            .tabs
            .iter()
            .filter(|tab| match tab {
                TabSlot::Active => {
                    c.wb.dirty
                        && !c.tasks.manual_save_queued
                        && !c.net.as_ref().is_some_and(|n| !n.hosting)
                        && DocumentTasks::large_for_autosave(c.wb)
                }
                TabSlot::Parked(doc) => {
                    doc.core.wb.dirty
                        && !doc.core.tasks.manual_save_queued
                        && !doc.core.net.as_ref().is_some_and(|n| !n.hosting)
                        && DocumentTasks::large_for_autosave(&doc.core.wb)
                }
            })
            .count();
        (count, dirty_large)
    };
    let mut large_candidates: Vec<(usize, u64, Instant)> = Vec::new();
    let mut ready = Vec::new();
    let mut large_running = false;
    let mut other_saving = false;
    let mut host_writes_pending = false;
    let mut media_hydration_pending = false;
    for index in 0..tab_count {
        let active = {
            let (c, a) = host.io_mut();
            let active = index == c.workspace.active_tab;
            let tasks = match &c.workspace.tabs[index] {
                TabSlot::Active => &*c.tasks,
                TabSlot::Parked(doc) => &doc.core.tasks,
            };
            large_running |= tasks.large_autosave_running;
            other_saving |= tasks.saving.is_some() || (active && tasks.save_after_recalc);
            let (uid, enabled, media_downloading) = match &c.workspace.tabs[index] {
                TabSlot::Active => {
                    let enabled = a.autosave || c.tasks.manual_save_queued;
                    let allowed = match &*c.net {
                        Some(n) if n.hosting => {
                            if n.has_pending_host_writes() {
                                host_writes_pending = true;
                                false
                            } else {
                                c.tasks.manual_save_queued
                                    || n.room_autosave().or(c.tasks.shared_autosave).unwrap_or(a.autosave)
                            }
                        }
                        Some(_) => enabled && c.wb.dirty && guest_copy_ok,
                        None => {
                            if crate::collab_session::doc_shared_source_requires_host(
                                *c.doc_uid,
                                c.wb.path.as_ref(),
                                c.net.as_ref(),
                                c.tasks,
                                &c.doc.collab,
                            ) || doc_awaiting_collab_discovery(
                                c.wb.path.as_ref(),
                                c.net.as_ref(),
                                &c.doc.collab,
                            ) || (!c.tasks.manual_save_queued
                                && crate::collab_session::doc_foreign_host_blocks_direct_save(
                                    c.wb.path.as_ref(),
                                    c.net.as_ref(),
                                    c.tasks,
                                    &c.doc.collab,
                                )) {
                                false
                            } else {
                                c.tasks.autosave_after_detach.unwrap_or(
                                    c.tasks.manual_save_queued
                                        || c.tasks.shared_autosave.unwrap_or(a.autosave),
                                )
                            }
                        }
                    };
                    (
                        *c.doc_uid,
                        allowed,
                        c.doc.collab.media.has_pending(),
                    )
                }
                TabSlot::Parked(doc) => {
                    if doc.state.calc.parked_pivot.is_some() { continue; }
                    let allowed = match &doc.core.net {
                        Some(n) if n.hosting => {
                            if n.has_pending_host_writes() {
                                host_writes_pending = true;
                                false
                            } else {
                                doc.core.tasks.manual_save_queued
                                    || n.room_autosave().or(doc.core.tasks.shared_autosave).unwrap_or(a.autosave)
                            }
                        }
                    // A distinct local file keeps its own AutoSave policy after switching tabs.
                    Some(_) => (doc.core.tasks.manual_save_queued || a.autosave)
                        && doc.core.wb.path.is_some()
                            && doc.state.collab.joined_doc
                            && !doc.state.collab.in_snapshot
                            && !doc.state.collab.room_lost
                            && !crate::collab_session::doc_shared_source_requires_host(
                                doc.core.doc_uid,
                                doc.core.wb.path.as_ref(),
                                doc.core.net.as_ref(),
                                &doc.core.tasks,
                                &doc.state.collab,
                            ),
                        None => {
                            if crate::collab_session::doc_shared_source_requires_host(
                                doc.core.doc_uid,
                                doc.core.wb.path.as_ref(),
                                doc.core.net.as_ref(),
                                &doc.core.tasks,
                                &doc.state.collab,
                            ) || doc_awaiting_collab_discovery(
                                doc.core.wb.path.as_ref(),
                                doc.core.net.as_ref(),
                                &doc.state.collab,
                            ) || (!doc.core.tasks.manual_save_queued
                                && crate::collab_session::doc_foreign_host_blocks_direct_save(
                                    doc.core.wb.path.as_ref(),
                                    doc.core.net.as_ref(),
                                    &doc.core.tasks,
                                    &doc.state.collab,
                                )) {
                                false
                            } else {
                                doc.core.tasks.autosave_after_detach.unwrap_or(
                                    doc.core.tasks.manual_save_queued
                                        || doc.core.tasks.shared_autosave.unwrap_or(a.autosave),
                                )
                            }
                        }
                    };
                    (
                        doc.core.doc_uid,
                        allowed,
                        doc.state.collab.media.has_pending(),
                    )
                }
            };
            let is_closing = c.workspace.save_all_before_exit
                || c.workspace.tab_close_confirm == Some(uid)
                || tasks.close_save_as_uid == Some(uid)
                || c.workspace.pending_tab_closes.contains(&uid);
            // A deferred Ctrl+S already owns this document's next save.
            let deferred_manual = active && c.tasks.save_after_recalc;
            if !enabled || is_closing || deferred_manual || (active && pivot_running) {
                continue;
            }
            if media_downloading {
                media_hydration_pending = true;
                continue;
            }
            let last_typing = a.last_typing_input;
            let active_bg_recalc = c.doc.calc.bg_recalc_rx.is_some();
            // Counting peers takes the room roster lock. Only the large-file
            // debounce policy needs it, and only for the tab being considered.
            let has_peers = |net: Option<&crate::net::Net>| {
                net.and_then(|n| n.host_peer_count()).is_some_and(|count| count > 1)
            };
            let due = match &mut c.workspace.tabs[index] {
                TabSlot::Active => c.tasks.autosave_due_for_doc_with_ctx(
                    c.wb,
                    c.doc.load.load_diag.as_ref(),
                    Some(*c.doc_gen),
                    ctx,
                    crate::document_tasks::AutosaveContext {
                        shared_active_peers: Some(&|| has_peers(c.net.as_ref())),
                        dirty_large_tabs,
                        is_editing,
                        last_typing_input: last_typing,
                        bg_recalc_active: active_bg_recalc,
                    },
                ),
                TabSlot::Parked(doc) => {
                    doc.core.tasks.autosave_due_for_doc_with_ctx(
                        &doc.core.wb,
                        doc.state.load.load_diag.as_ref(),
                        Some(doc.core.doc_gen),
                        ctx,
                        crate::document_tasks::AutosaveContext {
                            shared_active_peers: Some(&|| has_peers(doc.core.net.as_ref())),
                            dirty_large_tabs,
                            is_editing,
                            last_typing_input: last_typing,
                            bg_recalc_active: doc.state.calc.bg_recalc_rx.is_some(),
                        },
                    )
                }
            };
            if !due {
                continue;
            }
            let (wb, tasks) = match &c.workspace.tabs[index] {
                TabSlot::Active => (&*c.wb, &*c.tasks),
                TabSlot::Parked(doc) => (&doc.core.wb, &doc.core.tasks),
            };
            if !tasks.manual_save_queued && DocumentTasks::large_for_autosave(wb) {
                // Do not prepare snapshots, audit state or room cursors for waiting tabs.
                let first = tasks.autosave_dirty_since.unwrap_or(now);
                large_candidates.push((index, uid, first));
                continue;
            }
            active
        };
        ready.push((index, active));
    }

    // Manual requests and small documents retain their normal dispatch. No
    // snapshot or mutable document reference survives the eligibility pass.
    // Phase 1 BackupCenter runs below-normal priority with <=2 workers and coalesced
    // queues, so do not let background backup jobs impose a 2s AutosavePace stall.
    let _ = host.backup_busy();
    let pressure = !ready.is_empty() || other_saving;
    let (c, _) = host.io_mut();
    if let Some((index, uid, first)) = c
        .workspace
        .autosave_pace
        .pick_next_large(&large_candidates, tab_count)
    {
        if large_running || c.workspace.autosave_pace.defer(now, first, pressure) {
            if let Some(ctx) = ctx {
                let wait = if large_running {
                    Duration::from_millis(100)
                } else {
                    c.workspace.autosave_pace.defer_wait(now)
                };
                ctx.request_repaint_after(wait);
            }
        } else {
            c.workspace.autosave_pace.record_large_dispatch(index, uid);
            ready.push((index, index == c.workspace.active_tab));
        }
    } else {
        c.workspace.autosave_pace.waiting_since = None;
    }

    if host_writes_pending && let Some(ctx) = ctx {
        ctx.request_repaint_after(Duration::from_millis(16));
    } else if media_hydration_pending && let Some(ctx) = ctx {
        ctx.request_repaint_after(Duration::from_millis(200));
    }

    for (index, active) in ready {
        let other_paths = other_document_paths(host, index);
        let save_host_info = save_host_for_tab(host, index);
        if save_host_info.as_ref().is_some_and(|(_, _, cursor)| cursor.is_none()) {
            if let Some(ctx) = ctx {
                ctx.request_repaint_after(Duration::from_millis(16));
            }
            continue;
        }
        if autosave_waits_for_pictures(host, index, ctx) {
            continue;
        }
        let active_deps_for_save = if active {
            host.fresh_deps_for_worker()
        } else {
            None
        };
        let revision_barrier = host.revision_barrier();
        let (c, a) = host.io_mut();
        let my_name = a.my_name.to_string();
        let mut kp_cache = a.audit_keypair.clone();
        let (wb, tasks, net, diagnostic, generation, deps) = match &mut c.workspace.tabs[index] {
            TabSlot::Active => {
                H::sync_audit_undo_steps(
                    c.wb,
                    c.undo,
                    &mut c.doc.audit.audit_state,
                    &my_name,
                    kp_cache.as_ref(),
                );
                H::prepare_audit_save_ctx(
                    c.wb,
                    &c.doc.audit.audit_state,
                    c.tasks,
                    c.net.as_ref(),
                    &my_name,
                    &mut kp_cache,
                    c.doc.audit.rev.len(),
                );
                if c.net.is_none() && !c.doc.collab.joined_doc {
                    c.wb.sync_active_sheet_for_save(*c.sheet_idx);
                }
                (
                    &mut *c.wb,
                    &mut *c.tasks,
                    c.net.as_ref(),
                    c.doc.load.load_diag.as_ref(),
                    *c.doc_gen,
                    active_deps_for_save,
                )
            }
            TabSlot::Parked(doc) => {
                H::sync_audit_undo_steps(
                    &doc.core.wb,
                    &doc.core.undo,
                    &mut doc.state.audit.audit_state,
                    &my_name,
                    kp_cache.as_ref(),
                );
                H::prepare_audit_save_ctx(
                    &doc.core.wb,
                    &doc.state.audit.audit_state,
                    &mut doc.core.tasks,
                    doc.core.net.as_ref(),
                    &my_name,
                    &mut kp_cache,
                    doc.state.audit.rev.len(),
                );
                if doc.core.net.is_none() && !doc.state.collab.joined_doc {
                    doc.core.wb.sync_active_sheet_for_save(doc.core.sheet_idx);
                }
                let parked_deps = fresh_parked_deps(doc);
                (
                    &mut doc.core.wb,
                    &mut doc.core.tasks,
                    doc.core.net.as_ref(),
                    doc.state.load.load_diag.as_ref(),
                    doc.core.doc_gen,
                    parked_deps,
                )
            }
        };
        if a.audit_keypair.is_none() && kp_cache.is_some() {
            *a.audit_keypair = kp_cache;
        }
        if !tasks.manual_save_queued
            && net.is_some_and(|n| n.hosting && n.room_autosave() == Some(false))
        {
            continue;
        }
        tasks.revision_barrier = revision_barrier;
        tasks.save_backup_prefs = Some(crate::document_tasks::SaveBackupPrefs::from_prefs(a.prefs));
        tasks.automatic_history_save = !tasks.manual_save_queued;
        let save_result = start_document_save(
            wb,
            tasks,
            diagnostic,
            false,
            &other_paths,
            save_host_info,
            generation,
            deps,
        );
        tasks.automatic_history_save = false;
        match save_result {
            Ok(_) => {
                if let Some(pending) = &mut tasks.saving {
                    pending.quiet = !tasks.manual_save_queued;
                }
                tasks.manual_save_queued = false;
            }
            Err(error) => {
                tasks.manual_save_queued = false;
                let rejected = std::mem::take(&mut tasks.queued_save_requesters);
                if !rejected.is_empty()
                    && let Some(host_net) = net.filter(|n| n.hosting)
                {
                    for site in rejected {
                        host_net.reject_save_request(site, format!("主持人保存失败：{error}"));
                    }
                }
                let delay = std::time::Duration::from_secs(12);
                tasks.autosave_retry_at = Some(std::time::Instant::now() + delay);
                *c.status = error;
                if let Some(ctx) = ctx {
                    ctx.request_repaint_after(delay);
                }
            }
        }
    }
}

fn window_rooms(host: &impl DocIoHost, mut visit: impl FnMut(&crate::net::Net) -> bool) -> bool {
    let (c, _) = host.io_ref();
    c.net.as_ref().is_none_or(&mut visit) && c.workspace.tabs.iter().all(|tab| match tab {
        TabSlot::Active => true,
        TabSlot::Parked(doc) => doc.core.net.as_ref().is_none_or(&mut visit),
    })
}

pub(crate) fn resume_window_rooms(host: &impl DocIoHost) {
    window_rooms(host, |net| {
        net.resume_host_writes();
        true
    });
}

pub(crate) fn commit_edit_before_close(host: &mut impl DocIoHost, ctx: &egui::Context) {
    if !ctx.input(|i| i.viewport().close_requested()) {
        return;
    }
    if let Some(view) = host.workbook_draft_window(None) {
        ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        ctx.send_viewport_cmd_to(view, egui::ViewportCommand::Focus);
        *host.io_mut().0.status = "请先在独立窗口确认或取消正在编辑的单元格".into();
        return;
    }
    {
        let (_, a) = host.io_mut();
        if a.win_geom_dirty_at.take().is_some() {
            a.prefs.save();
        }
    }
    tabs::save_all_open_tab_positions(host);
    if !host.finish_edit_for_close() {
        ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        return;
    }
    let tab_count = host.io_mut().0.workspace.tabs.len();
    if let Some(idx) = (0..tab_count).find(|&idx| host.tab_has_queued_edits(idx)) {
        tabs::request_close_tab(host, idx);
        ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        return;
    }
    if super::conflict_close::pause_for_any(host, None) {
        ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        ctx.request_repaint();
        return;
    }
    let headless_exit = [
        "SC_SHOT",
        "SC_DUMP",
        "SC_EXIT_AFTER_SHOT",
        "SC_FRAME_EXIT",
        "SC_SAVE_EXIT",
        "SC_RECALC_EXIT",
        "SC_NO_CLOSE_PROMPT",
        "SC_LOCK",
        "SC_LOCK_TRY",
    ]
    .iter()
    .any(|key| std::env::var_os(key).is_some());
    let pivot_running = host.pivot_bg_running();
    let pending_output = host.has_pending_file_output();
    let pending_save = has_pending_save(host) || pending_output;
    let (c, _) = host.io_mut();
    let dirty = c.workspace.has_open_workbook
        && (c.wb.dirty
            || c.tasks.has_unfinished_edit()
            || pivot_running
            || c.workspace.tabs.iter().any(|t| {
                matches!(
                    t,
                    TabSlot::Parked(doc) if doc.core.wb.dirty || doc.core.tasks.has_unfinished_edit() || doc.state.calc.parked_pivot.is_some() || !doc.state.calc.waiting_undo.is_empty()
                )
            }));
    let ask_first = !headless_exit && (dirty || pending_save || c.workspace.tab_close_confirm.is_some());
    if ask_first || !window_rooms(host, crate::net::Net::try_pause_host_writes) {
        resume_window_rooms(host);
        let (c, _) = host.io_mut();
        ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        if c.workspace.tab_close_confirm.is_some() {
            c.workspace.resume_exit_after_close_choice = true;
        } else {
            c.workspace.prompt_next_dirty_on_exit = true;
            c.workspace.save_all_before_exit = true;
            if pending_output {
                *c.status = crate::i18n::pick(
                    "正在写入导出文件或模板，完成后自动关闭",
                    "Finishing an export or template. The window closes when it is done",
                )
                .into();
            }
        }
        ctx.request_repaint();
    }
}

/// An aborted window exit may have other copies waiting for calculation. Keep only
/// independent tab closes and any choice that is still being shown to the user.
fn clear_aborted_close_copies(c: &mut super::DocIoCore<'_>) {
    let workspace = &mut *c.workspace;
    let mut clear = |tasks: &mut DocumentTasks| {
        if let Some(uid) = tasks.close_save_as_uid
            && workspace.tab_close_confirm != Some(uid)
            && !workspace.pending_tab_closes.contains(&uid)
        {
            tasks.close_save_as_uid = None;
            workspace.close_confirmed_uids.remove(&uid);
        }
    };
    clear(c.tasks);
    for tab in &mut workspace.tabs {
        if let TabSlot::Parked(doc) = tab {
            clear(&mut doc.core.tasks);
        }
    }
}

fn abort_exit(c: &mut super::DocIoCore<'_>) {
    c.workspace.save_all_before_exit = false;
    c.workspace.prompt_next_dirty_on_exit = false;
    c.workspace.resume_exit_after_close_choice = false;
    clear_aborted_close_copies(c);
}

/// A file the user asked for could not be written. Stop a window exit that was waiting for it,
/// so the reason stays readable.
pub(crate) fn keep_window_open_after_failure(host: &mut impl DocIoHost) {
    let (mut c, _) = host.io_mut();
    if c.workspace.save_all_before_exit {
        abort_exit(&mut c);
    }
}

/// Cancel a close, as opposed to pausing it for a retry of the same save.
pub(super) fn stop_closing(host: &mut impl DocIoHost, uid: u64) {
    let (mut c, _) = host.io_mut();
    let workspace = &mut *c.workspace;
    workspace.save_all_before_exit = false;
    workspace.resume_exit_after_close_choice = false;
    workspace.prompt_next_dirty_on_exit = false;
    workspace.pending_tab_closes.retain(|&pending| pending != uid);
    workspace.close_confirmed_uids.remove(&uid);
    workspace.tab_close_confirm = None;
    workspace.close_save_error = None;
    clear_aborted_close_copies(&mut c);
}

// A missing path or failed write pauses the close on its owning document.
// The same decision UI serves Ctrl+W, a tab's × and a whole-window close.
pub(crate) fn pause_close(host: &mut impl DocIoHost, uid: u64, error: Option<String>) {
    let (c, _) = host.io_mut();
    c.workspace.resume_exit_after_close_choice |= c.workspace.save_all_before_exit;
    c.workspace.save_all_before_exit = false;
    c.workspace
        .pending_tab_closes
        .retain(|&pending| pending != uid);
    c.workspace.tab_close_confirm = Some(uid);
    if let Some(message) = &error {
        *c.status = message.clone();
    }
    c.workspace.close_save_error = error;
}

fn fresh_parked_deps(
    doc: &mut crate::doc_session::DocSession,
) -> Option<std::sync::Arc<sheetcore::formula::deps::Deps>> {
    if !doc.state.calc.deps_built {
        return None;
    }
    if !doc.state.calc.pending_dep_updates.is_empty() {
        if std::sync::Arc::strong_count(&doc.state.calc.deps) > 1 {
            return None;
        }
        let pending = std::mem::take(&mut doc.state.calc.pending_dep_updates);
        crate::recalc_sched::catch_up_graph(
            std::sync::Arc::make_mut(&mut doc.state.calc.deps),
            &doc.core.wb,
            pending,
        );
    }
    Some(doc.state.calc.deps.clone())
}

/// The active document's formulas are being calculated by a worker whose result is adopted into
/// the live workbook (background incremental/full recalculation, open-time check or F9), or its
/// dependency graph is still finishing / unwinding so starting a save now would downgrade to a
/// full-workbook `recalc_all`.
///
/// Starting a save meanwhile would make the save worker recalculate the very same snapshot from
/// scratch — doubling the CPU work of both — and, while that recalculating save is in flight,
/// the already finished background result could not be adopted. Callers wait instead.
pub(crate) fn active_calculation_in_flight(host: &impl DocIoHost) -> bool {
    let (c, _) = host.io_ref();
    if c.tasks.open_rx.is_some() {
        return true;
    }
    let manual = c.doc.calc.manual_calc || c.wb.calc_manual;
    if manual {
        return false;
    }
    if c.doc.calc.bg_recalc_rx.is_some() {
        return true;
    }
    c.tasks.has_pending_calculation(false)
        && (c.doc.calc.bg_deps_rx.is_some()
            || (c.doc.calc.deps_built
                && !c.doc.calc.pending_dep_updates.is_empty()
                && std::sync::Arc::strong_count(&c.doc.calc.deps) > 1))
}

/// Start a Ctrl+S that was deferred by [`active_calculation_in_flight`] once the calculation
/// result has been adopted (the save then writes current caches without recalculating).
fn resume_save_after_calculation<H: DocIoHost>(host: &mut H) {
    let (pending, dirty, saving) = {
        let (c, _) = host.io_ref();
        if c.workspace.tab_close_confirm == Some(c.doc_uid) {
            return;
        }
        (c.tasks.save_after_recalc, c.wb.dirty, c.tasks.saving.is_some())
    };
    if !pending {
        return;
    }
    if !dirty {
        host.io_mut().0.tasks.save_after_recalc = false;
        return;
    }
    if saving || active_calculation_in_flight(host) {
        return;
    }
    host.io_mut().0.tasks.save_after_recalc = false;
    save_committed(host, false, None);
}

/// Only the selected copy may omit unavailable pictures. Cancellation, a refused target
/// and failed writes must all leave the original workbook and its media guard intact.
pub(crate) fn save_copy_without_missing_pictures<H: DocIoHost>(host: &mut H) {
    let uid = host.io_ref().0.doc_uid;
    if host.io_ref().0.net.is_some() {
        *host.io_mut().0.status = "已重新加入协作，图片同步完成后即可保存".into();
        return;
    }
    if !host.finish_pending_edit() || host.io_ref().0.doc_uid != uid {
        return;
    }
    if host.pivot_bg_running() {
        *host.io_mut().0.status = "正在刷新透视表，完成后请重新另存副本".into();
        return;
    }
    let (c, _) = host.io_mut();
    let target = match pick_save_path(c.wb, false) {
        Ok(Some(target)) => target,
        Ok(None) => {
            *c.status = "已取消保存".into();
            return;
        }
        Err(message) => {
            *c.status = message;
            return;
        }
    };
    let copy = PictureCopy::new(uid, *c.doc_gen, c.wb, &c.doc.collab.media);
    if c.wb.host_has_open_password && !c.wb.has_open_password() {
        *host.security_dialogs_mut().2 = Some(super::dialogs::EncryptDialog::guest_copy(
            uid, true, target, Some(copy),
        ));
        return;
    }
    save_after_media(host, true, Some(target), Some(copy));
}

pub(crate) fn advance_save_and_exit<H: DocIoHost>(host: &mut H, ctx: &egui::Context) {
    resume_save_after_calculation(host);
    if host.io_mut().0.workspace.tab_close_confirm.is_some()
        || host.has_resign_dialog()
        || host.security_dialogs_mut().2.is_some()
    {
        return;
    }
    let save_all = host.io_mut().0.workspace.save_all_before_exit;
    if save_all {
        if has_pending_save(host) {
            return;
        }
        if host.has_pending_file_output() {
            ctx.request_repaint_after(Duration::from_millis(100));
            return;
        }
        // The user can begin a new composition while the previous save is in flight.
        if !host.finish_edit_for_close() {
            let (mut c, _) = host.io_mut();
            c.workspace.save_all_before_exit = false;
            c.workspace.prompt_next_dirty_on_exit = false;
            clear_aborted_close_copies(&mut c);
            return;
        }
        if super::conflict_close::pause_for_any(host, None) {
            return;
        }
        let pivot_running = host.pivot_bg_running();
        let next_action = {
            let (c, _) = host.io_mut();
            let owner = if c.wb.dirty || c.tasks.has_unfinished_edit() || pivot_running {
                Some(c.workspace.active_tab)
            } else {
                c.workspace.tabs.iter().position(|tab| {
                    matches!(
                        tab,
                        TabSlot::Parked(doc) if doc.core.wb.dirty || doc.core.tasks.has_unfinished_edit() || doc.state.calc.parked_pivot.is_some() || !doc.state.calc.waiting_undo.is_empty()
                    )
                })
            };
            if let Some(owner) = owner {
                let owner_uid = match &c.workspace.tabs[owner] {
                    TabSlot::Active => *c.doc_uid,
                    TabSlot::Parked(doc) => doc.core.doc_uid,
                };
                if c.workspace.prompt_next_dirty_on_exit
                    && !c.workspace.close_confirmed_uids.contains(&owner_uid)
                {
                    Err(owner_uid)
                } else {
                    Ok(Some(owner))
                }
            } else {
                c.workspace.save_all_before_exit = false;
                c.workspace.prompt_next_dirty_on_exit = false;
                Ok(None)
            }
        };
        match next_action {
            Err(owner_uid) => {
                pause_close(host, owner_uid, None);
                return;
            }
            Ok(Some(owner)) => save_closing_document(host, owner, false),
            Ok(None) if window_rooms(host, crate::net::Net::try_pause_host_writes) => {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close)
            }
            Ok(None) => {
                resume_window_rooms(host);
                let (c, _) = host.io_mut();
                c.workspace.prompt_next_dirty_on_exit = true;
                c.workspace.save_all_before_exit = true;
                ctx.request_repaint();
            }
        }
    } else if let Some(uid) = host.io_mut().0.workspace.pending_tab_closes.first().copied() {
        if let Some(idx) = tabs::find_tab_by_uid(host, uid) {
            save_closing_document(host, idx, false);
        } else {
            host.io_mut().0.workspace.pending_tab_closes.remove(0);
        }
    } else if !host.io_ref().0.workspace.batch_close_queue.is_empty() {
        tabs::drain_batch_close_queue(host);
    }
    let (c, _) = host.io_mut();
    let has_queued_manual = c.tasks.manual_save_queued
        || c.workspace
            .tabs
            .iter()
            .any(|t| matches!(t, TabSlot::Parked(doc) if doc.core.tasks.manual_save_queued));
    if c.workspace.save_all_before_exit
        || !c.workspace.pending_tab_closes.is_empty()
        || !c.workspace.batch_close_queue.is_empty()
        || c.tasks.save_after_recalc
        || has_queued_manual
    {
        ctx.request_repaint_after(std::time::Duration::from_millis(60));
    }
}

/// 批量保存所有含未保存修改的已打开工作簿（后台异步保存，跳过需交互另存/重签/输密码的文档并给出清晰状态汇总）。
pub(crate) fn save_all_open_tabs<H: DocIoHost>(host: &mut H) {
    if !host.finish_pending_edit() {
        return;
    }
    let (orig_uid, orig_show_start, auto_uids, manual_uids, queued_uids, busy_manual) = {
        let (c, _) = host.io_ref();
        let orig_uid = c.doc_uid;
        let orig_show_start = c.workspace.show_start;
        let mut auto_parked = Vec::new();
        let mut auto_active = None;
        let mut manual_uids = Vec::new();
        // `dirty` during a write means edits made after its snapshot.
        let mut queued_uids = Vec::new();
        let mut busy_manual = 0usize;
        for (idx, tab) in c.workspace.tabs.iter().enumerate() {
            let (uid, is_active, wb, tasks, net, collab, load_diag, parked_pivot) = match tab {
                TabSlot::Active => (
                    c.doc_uid,
                    true,
                    c.wb,
                    c.tasks,
                    c.net.as_ref(),
                    &c.doc.collab,
                    c.doc.load.load_diag.as_ref(),
                    false,
                ),
                TabSlot::Parked(doc) => (
                    doc.core.doc_uid,
                    false,
                    &doc.core.wb,
                    doc.core.tasks.as_ref(),
                    doc.core.net.as_ref(),
                    &doc.state.collab,
                    doc.state.load.load_diag.as_ref(),
                    doc.state.calc.parked_pivot.is_some(),
                ),
            };
            if !wb.dirty || tasks.open_rx.is_some() {
                continue;
            }
            let fatal_load_block = load_diag.is_some_and(|d| {
                d.has_fatal() && !sheetcore::xlsx::can_save_compat_diagnostics(wb, d)
            });
            // Use the same Save command for online shared originals, including
            // invitation tabs that have no local path and tabs saved before restart.
            let shared = crate::collab_session::saves_room_original(uid, wb.path.as_ref(), net, collab);
            let can_auto_inplace = (shared || (wb.path.as_deref().is_some_and(|p| {
                sheetcore::xlsx::can_save_document_to(wb, p)
            }) && !fatal_load_block
                && !wb
                    .file_sharing
                    .as_ref()
                    .is_some_and(|f| f.requires_password())
                && wb.document_signature_source.is_none()
                && !crate::collab_session::doc_shared_source_requires_host(
                    uid,
                    wb.path.as_ref(),
                    net,
                    tasks,
                    collab,
                )
                && !doc_awaiting_collab_discovery(wb.path.as_ref(), net, collab)
                && !(is_active && host.shared_source_requires_host())))
                && !tasks.has_unfinished_edit()
                && !parked_pivot
                && !(is_active && host.pivot_bg_running())
                && !host.tab_has_queued_edits(idx);
            // An independent export must not swallow the original-file half
            // of Save All. The normal Save path can send it immediately.
            let parallel_shared_save = crate::collab_session::is_live_collab_guest_session(net, collab)
                && (tasks.exporting_copy || tasks.saving.as_ref()
                    .is_some_and(|pending| !pending.changes_path(wb.path.as_deref())));
            if tasks.saving.is_some() && !parallel_shared_save {
                if can_auto_inplace {
                    queued_uids.push(uid);
                } else {
                    busy_manual += 1;
                }
            } else if can_auto_inplace {
                if is_active {
                    auto_active = Some(uid);
                } else {
                    auto_parked.push(uid);
                }
            } else {
                manual_uids.push(uid);
            }
        }
        // 先保存后台停放标签，最后保存当前活动标签，避免多余切页并保留活动标签的异步重算后自动保存。
        let mut auto_uids = auto_parked;
        if let Some(a) = auto_active {
            auto_uids.push(a);
        }
        (orig_uid, orig_show_start, auto_uids, manual_uids, queued_uids, busy_manual)
    };

    // The write already running covers an older version. Save the newer edits after it,
    // as a second Ctrl+S would.
    for tab in host.io_mut().0.workspace.tabs.iter_mut() {
        if let TabSlot::Parked(doc) = tab
            && queued_uids.contains(&doc.core.doc_uid)
        {
            doc.core.tasks.manual_save_queued = true;
        }
    }
    if queued_uids.contains(&orig_uid) {
        host.io_mut().0.tasks.manual_save_queued = true;
    }

    if auto_uids.is_empty() && manual_uids.is_empty() && queued_uids.is_empty() && busy_manual == 0 {
        *host.io_mut().0.status = if has_pending_save(host) {
            crate::i18n::pick("正在保存，完成后即可继续", "Saving…")
        } else {
            crate::i18n::pick(
                "所有已打开工作簿均已保存",
                "All open workbooks are already saved",
            )
        }
        .into();
        return;
    }

    if auto_uids.is_empty() && queued_uids.is_empty() && !manual_uids.is_empty() {
        if let Some(&first_manual) = manual_uids.first()
            && let Some(idx) = tabs::find_tab_by_uid(host, first_manual)
        {
            host.io_mut().0.workspace.show_start = false;
            if idx != host.io_ref().0.workspace.active_tab {
                tabs::switch_tab(host, idx);
            }
            save(host, false);
        }
        return;
    }

    let mut started = queued_uids.len();
    let mut first_failure = None;
    let expected = started + auto_uids.len();
    for uid in auto_uids {
        let Some(idx) = tabs::find_tab_by_uid(host, uid) else {
            continue;
        };
        if idx != host.io_ref().0.workspace.active_tab {
            tabs::switch_tab(host, idx);
        }
        if host.io_ref().0.doc_uid != uid {
            first_failure.get_or_insert_with(|| host.io_mut().0.status.clone());
            continue;
        }
        save_committed(host, false, None);
        let (c, _) = host.io_ref();
        if c.tasks.saving.is_some()
            || c.tasks.save_after_recalc
            || c.tasks.manual_save_queued
            || c.doc.collab.delegated_save_pending.is_some_and(|(owner, _)| owner == uid)
            || !c.wb.dirty
        {
            started += 1;
        } else {
            first_failure.get_or_insert_with(|| host.io_mut().0.status.clone());
        }
    }

    if host.io_ref().0.doc_uid != orig_uid
        && let Some(orig_idx) = tabs::find_tab_by_uid(host, orig_uid)
    {
        tabs::switch_tab(host, orig_idx);
    }
    host.io_mut().0.workspace.show_start = orig_show_start;

    let remaining_manual = manual_uids.len() + busy_manual + (expected - started);
    if started == 0 && let Some(detail) = first_failure {
        *host.io_mut().0.status = detail;
        return;
    }
    *host.io_mut().0.status = if started == 0 {
        crate::i18n::pick(
            "正在完成上一次保存，新改动请在完成后再保存",
            "Finishing the previous save. Save again when it is done to keep the newer changes",
        )
        .into()
    } else if remaining_manual > 0 {
        if crate::i18n::is_en() {
            format!(
                "Saving {started} workbook(s); {remaining_manual} unsaved or restricted workbook(s) need manual Save"
            )
        } else {
            format!(
                "已发起保存 {started} 个工作簿；另有 {remaining_manual} 个未命名或受限工作簿需单独保存"
            )
        }
    } else if crate::i18n::is_en() {
        format!("Saving {started} workbook(s)…")
    } else {
        format!("正在保存 {started} 个工作簿…")
    };
}

pub(crate) fn save_closing_document<H: DocIoHost>(
    host: &mut H,
    idx: usize,
    choose_path: bool,
) {
    if super::conflict_close::pause(host, idx) {
        return;
    }
    // Remember the choice before *any* wait. Both the window-exit loop and the tab
    // queue can revisit this document after it moved to a different slot.
    let choose_path = {
        let (c, _) = host.io_mut();
        let (uid, tasks) = match c.workspace.tabs.get_mut(idx) {
            Some(TabSlot::Active) => (*c.doc_uid, &mut **c.tasks),
            Some(TabSlot::Parked(doc)) => (doc.core.doc_uid, &mut *doc.core.tasks),
            None => return,
        };
        if choose_path {
            tasks.close_save_as_uid = Some(uid);
            // A newer Save As supersedes an earlier, still deferred local Ctrl+S.
            tasks.save_after_recalc = false;
            if tasks.queued_save_requesters.is_empty() {
                tasks.manual_save_queued = false;
            }
        }
        tasks.close_save_as_uid == Some(uid)
    };
    let active_tab = host.io_mut().0.workspace.active_tab;
    let (c, _) = host.io_ref();
    if match c.workspace.tabs.get(idx) {
        Some(TabSlot::Parked(doc)) => doc.state.calc.parked_pivot.is_some()
            || doc.core.net.as_ref().is_some_and(|n| n.has_pending_host_writes()),
        Some(TabSlot::Active) => c.net.as_ref().is_some_and(|n| n.has_pending_host_writes()),
        None => true,
    } {
        return;
    }
    if idx == active_tab && host.pivot_bg_running() {
        host.poll_pivot_model_bg();
        return;
    }
    // Every frame comes back here while the write is in flight. Typing meanwhile is one
    // edit, so finish it once the write has landed, not after each character.
    if idx == active_tab
        && host.io_ref().0.tasks.saving.is_none()
        && !host.finish_edit_for_close()
    {
        let uid = host.io_ref().0.doc_uid;
        stop_closing(host, uid);
        return;
    }
    let (active, _) = host.io_ref();
    let active_delegated = host.is_delegated_collab_client()
        || crate::collab_session::saves_room_original(
            active.doc_uid, active.wb.path.as_ref(), active.net.as_ref(), &active.doc.collab,
        );
    if idx == active_tab
        && active_delegated
        && !host.io_ref().0.doc.collab.outbox.is_empty()
    {
        host.drain_collab_outbox_all();
    }
    let active_covers = host.host_receipt_covers_workbook();
    let active_shared_requires_host = host.shared_source_requires_host();
    enum PreAction {
        SwitchAndPollReorder,
        PollReorder,
        Return,
        ForceClose,
        Pause(u64, Option<String>),
        SaveShared(u64),
        ResignActive(u64),
        Proceed { uid: u64, original: Option<PathBuf> },
    }
    let pre = {
        let (c, _) = host.io_mut();
        let (
            has_reorder,
            saving,
            parked_calc_busy,
            dirty,
            uid,
            original,
            signed,
            delegated,
            covers,
            requires_host,
            awaiting_discovery,
        ) = match &c.workspace.tabs[idx] {
            TabSlot::Active => (
                c.tasks.has_unfinished_edit(),
                c.tasks.saving.is_some(),
                false,
                c.wb.dirty,
                *c.doc_uid,
                c.wb.path.clone(),
                c.wb.document_signature_source.is_some(),
                active_delegated,
                active_covers,
                active_shared_requires_host,
                doc_awaiting_collab_discovery(c.wb.path.as_ref(), c.net.as_ref(), &c.doc.collab),
            ),
            TabSlot::Parked(doc) => (
                doc.core.tasks.has_unfinished_edit() || !doc.state.calc.waiting_undo.is_empty(),
                doc.core.tasks.saving.is_some(),
                doc.core.tasks.open_rx.is_some()
                    || (!(doc.state.calc.manual_calc || doc.core.wb.calc_manual)
                        && doc.core.tasks.has_pending_calculation(false)
                        && doc.state.calc.bg_deps_rx.is_some()),
                doc.core.wb.dirty,
                doc.core.doc_uid,
                doc.core.wb.path.clone(),
                doc.core.wb.document_signature_source.is_some(),
                crate::collab_session::saves_room_original(
                    doc.core.doc_uid,
                    doc.core.wb.path.as_ref(),
                    doc.core.net.as_ref(),
                    &doc.state.collab,
                ),
                crate::collab_session::doc_host_receipt_covers_workbook(
                    doc.core.doc_uid,
                    doc.core.doc_gen,
                    &doc.core.wb,
                    &doc.state.collab,
                ),
                crate::collab_session::doc_shared_source_requires_host(
                    doc.core.doc_uid,
                    doc.core.wb.path.as_ref(),
                    doc.core.net.as_ref(),
                    &doc.core.tasks,
                    &doc.state.collab,
                ),
                doc_awaiting_collab_discovery(
                    doc.core.wb.path.as_ref(),
                    doc.core.net.as_ref(),
                    &doc.state.collab,
                ),
            ),
        };
        if has_reorder {
            if idx != c.workspace.active_tab {
                PreAction::SwitchAndPollReorder
            } else {
                PreAction::PollReorder
            }
        } else if saving || parked_calc_busy {
            PreAction::Return
        } else if !dirty {
            c.workspace
                .pending_tab_closes
                .retain(|&pending| pending != uid);
            if !c.workspace.save_all_before_exit {
                PreAction::ForceClose
            } else {
                PreAction::Return
            }
        } else if !choose_path {
            let can_save_orig = match &c.workspace.tabs[idx] {
                TabSlot::Active => original
                    .as_deref()
                    .is_some_and(|path| sheetcore::xlsx::can_save_document_to(c.wb, path)),
                TabSlot::Parked(doc) => original
                    .as_deref()
                    .is_some_and(|path| sheetcore::xlsx::can_save_document_to(&doc.core.wb, path)),
            };
            let delegated_started = match &c.workspace.tabs[idx] {
                TabSlot::Active => c.doc.collab.delegated_save_pending,
                TabSlot::Parked(doc) => doc.state.collab.delegated_save_pending,
            }
            .filter(|&(owner, _)| owner == uid)
            .map(|(_, started)| started);
            if !can_save_orig && !delegated {
                PreAction::Pause(uid, None)
            } else if let Some(started) = delegated_started {
                if started.elapsed() >= std::time::Duration::from_secs(8) {
                    match &mut c.workspace.tabs[idx] {
                        TabSlot::Active => c.doc.collab.delegated_save_pending = None,
                        TabSlot::Parked(doc) => doc.state.collab.delegated_save_pending = None,
                    }
                    PreAction::Pause(
                        uid,
                        Some("尚未收到共享原件的保存确认。请重试或另存副本。".into()),
                    )
                } else {
                    PreAction::Return
                }
            } else if delegated {
                if !covers {
                    PreAction::Pause(
                        uid,
                        Some("仍有未同步的本地改动，请稍后重试或另存副本。".into()),
                    )
                } else {
                    PreAction::SaveShared(uid)
                }
            } else if requires_host {
                PreAction::Pause(
                    uid,
                    Some("请重新连接协作主持人后保存，或另存为副本。".into()),
                )
            } else if awaiting_discovery {
                PreAction::Pause(
                    uid,
                    Some("正在检测共享协作状态，请稍候再保存或使用「另存为」".into()),
                )
            } else if signed {
                PreAction::ResignActive(uid)
            } else {
                PreAction::Proceed { uid, original }
            }
        } else {
            PreAction::Proceed { uid, original }
        }
    };
    let (uid, original) = match pre {
        PreAction::SwitchAndPollReorder => {
            tabs::switch_tab(host, idx);
            host.poll_reorder();
            return;
        }
        PreAction::PollReorder => {
            host.poll_reorder();
            return;
        }
        PreAction::Return => return,
        PreAction::SaveShared(uid) => {
            let sent = if idx == active_tab {
                request_host_save(host)
            } else {
                host.save_parked_room_original(idx)
            };
            if sent {
                let (c, _) = host.io_mut();
                match &mut c.workspace.tabs[idx] {
                    TabSlot::Active => c.tasks.autosave_after_detach = Some(false),
                    TabSlot::Parked(doc) => doc.core.tasks.autosave_after_detach = Some(false),
                }
            } else {
                pause_close(host, uid, Some("共享原件未保存。请检查协作连接后重试，或另存为副本。".into()));
            }
            return;
        }
        PreAction::ForceClose => {
            tabs::force_close_tab(host, idx);
            return;
        }
        PreAction::Pause(uid, err) => {
            pause_close(host, uid, err);
            return;
        }
        PreAction::ResignActive(uid) => {
            if idx != host.io_mut().0.workspace.active_tab {
                tabs::switch_tab(host, idx);
            }
            save(host, false);
            if !host.has_resign_dialog() && host.io_mut().0.tasks.saving.is_none() {
                let st = host.io_mut().0.status.clone();
                pause_close(host, uid, Some(st));
            }
            return;
        }
        PreAction::Proceed { uid, original } => {
            let (pictures, in_room) = {
                let (c, _) = host.io_mut();
                match &mut c.workspace.tabs[idx] {
                    TabSlot::Active => (
                        shown_media_state(c.wb, c.tasks, &c.doc.collab.media),
                        c.net.is_some(),
                    ),
                    TabSlot::Parked(doc) => (
                        shown_media_state(
                            &doc.core.wb,
                            &mut doc.core.tasks,
                            &doc.state.collab.media,
                        ),
                        doc.core.net.is_some(),
                    ),
                }
            };
            if pictures == PictureState::Checking && !choose_path {
                // `advance_save_and_exit` retries every frame. A save to a chosen place starts
                // now, and its worker looks for the pictures before writing.
                *host.io_mut().0.status = checking_pictures_text().into();
                return;
            }
            let media_blocked = pictures == PictureState::Missing;
            if media_blocked && choose_path && !in_room {
                // 图片不会再来了。先停下关闭，由提示里的「不含缺失图片另存」接着保存；
                // 直接另存为会让用户选好文件名之后才被拒绝。
                if idx != host.io_ref().0.workspace.active_tab {
                    tabs::switch_tab(host, idx);
                }
                let notice = missing_pictures_notice(uid, false);
                *host.io_mut().0.status = format!("{}：{}", notice.title, notice.detail);
                host.set_notice(notice);
                stop_closing(host, uid);
                return;
            }
            if media_blocked {
                let message = if in_room {
                    "仍有远端图片或单元格图片尚未同步完成或拉取失败，已暂停关闭保存以避免丢失图片；请等待同步完成后重试或重新连接协作。"
                } else {
                    "部分远端图片没有同步完成，已暂停关闭保存。可重新加入协作后再关闭，或点「另存为」，保存一份不含这些图片的副本。"
                };
                pause_close(host, uid, Some(message.into()));
                return;
            }
            if idx == active_tab && active_calculation_in_flight(host) {
                // Let the running calculation land first; `advance_save_and_exit` retries every
                // frame (60 ms) and the save then writes the adopted results without recalculating.
                *host.io_mut().0.status = if choose_path {
                    crate::i18n::pick(
                        "正在完成公式计算，完成后请选择副本的保存位置…",
                        "Finishing formula calculation. You can choose where to save the copy next.",
                    )
                } else {
                    crate::i18n::pick(
                        "正在完成公式计算，完成后自动保存…",
                        "Saving automatically once formula calculation finishes…",
                    )
                }
                .into();
                return;
            }
            (uid, original)
        }
    };
    let needs_guest_password = {
        let (c, _) = host.io_ref();
        let wb = match &c.workspace.tabs[idx] {
            TabSlot::Active => c.wb,
            TabSlot::Parked(doc) => &doc.core.wb,
        };
        (choose_path || wb.path.is_none()) && wb.host_has_open_password && !wb.has_open_password()
    };
    if needs_guest_password {
        // 要先问副本加不加密，走普通的另存为。关闭先停下，存好后再关。
        if idx != host.io_ref().0.workspace.active_tab {
            tabs::switch_tab(host, idx);
        }
        save(host, true);
        if host.security_dialogs_mut().2.is_some() {
            stop_closing(host, uid);
        } else if host.io_ref().0.tasks.saving.is_none() {
            let status = host.io_mut().0.status.clone();
            pause_close(host, uid, Some(status));
        }
        return;
    }
    let mut paths = other_document_paths(host, idx);
    // Choosing a rescue copy must never grant permission to overwrite the source.
    if choose_path {
        paths.extend(original);
    }
    let save_host_info = save_host_for_tab(host, idx);
    if !choose_path
        && save_host_info.as_ref().is_some_and(|(_, _, cursor)| cursor.is_none())
    {
        return;
    }
    let active_deps_for_save = if matches!(host.io_mut().0.workspace.tabs[idx], TabSlot::Active) {
        host.fresh_deps_for_worker()
    } else {
        None
    };
    let revision_barrier = host.revision_barrier();
    let result = {
        let (c, a) = host.io_mut();
        let my_name = a.my_name.to_string();
        let mut kp_cache = a.audit_keypair.clone();
        let result = match &mut c.workspace.tabs[idx] {
            TabSlot::Active => {
                H::sync_audit_undo_steps(
                    c.wb,
                    c.undo,
                    &mut c.doc.audit.audit_state,
                    &my_name,
                    kp_cache.as_ref(),
                );
                H::prepare_audit_save_ctx(
                    c.wb,
                    &c.doc.audit.audit_state,
                    c.tasks,
                    c.net.as_ref(),
                    &my_name,
                    &mut kp_cache,
                    c.doc.audit.rev.len(),
                );
                if c.net.is_none() && !c.doc.collab.joined_doc {
                    c.wb.sync_active_sheet_for_save(*c.sheet_idx);
                }
                c.tasks.revision_barrier = revision_barrier;
                c.tasks.save_in_room = c.net.is_some();
                c.tasks.save_backup_prefs =
                    Some(crate::document_tasks::SaveBackupPrefs::from_prefs(a.prefs));
                start_document_save(
                    c.wb,
                    c.tasks,
                    c.doc.load.load_diag.as_ref(),
                    choose_path,
                    &paths,
                    save_host_info,
                    *c.doc_gen,
                    active_deps_for_save,
                )
            }
            TabSlot::Parked(doc) => {
                H::sync_audit_undo_steps(
                    &doc.core.wb,
                    &doc.core.undo,
                    &mut doc.state.audit.audit_state,
                    &my_name,
                    kp_cache.as_ref(),
                );
                H::prepare_audit_save_ctx(
                    &doc.core.wb,
                    &doc.state.audit.audit_state,
                    &mut doc.core.tasks,
                    doc.core.net.as_ref(),
                    &my_name,
                    &mut kp_cache,
                    doc.state.audit.rev.len(),
                );
                if doc.core.net.is_none() && !doc.state.collab.joined_doc {
                    doc.core.wb.sync_active_sheet_for_save(doc.core.sheet_idx);
                }
                let parked_deps = fresh_parked_deps(doc);
                doc.core.tasks.revision_barrier = revision_barrier;
                doc.core.tasks.save_in_room = doc.core.net.is_some();
                doc.core.tasks.save_backup_prefs =
                    Some(crate::document_tasks::SaveBackupPrefs::from_prefs(a.prefs));
                start_document_save(
                    &mut doc.core.wb,
                    &mut doc.core.tasks,
                    doc.state.load.load_diag.as_ref(),
                    choose_path,
                    &paths,
                    save_host_info,
                    doc.core.doc_gen,
                    parked_deps,
                )
            }
        };
        if a.audit_keypair.is_none() && kp_cache.is_some() {
            *a.audit_keypair = kp_cache;
        }
        if result.is_ok() {
            let tasks = match &mut c.workspace.tabs[idx] {
                TabSlot::Active => &mut *c.tasks,
                TabSlot::Parked(doc) => &mut doc.core.tasks,
            };
            if let Some(pending) = &mut tasks.saving {
                pending.quiet = true;
            }
        }
        result
    };
    if let Err(error) = result {
        pause_close(host, uid, Some(error));
    }
}

#[cfg(test)]
mod save_ocr_h15_m17_tests {
    use super::*;
    use crate::SheetApp;
    use sheetcore::model::{Cell, Value};

    fn make_saved_xlsx(path: &Path, val: f64, formula: Option<&str>) {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Number(val),
                formula: None,
            },
        );
        if let Some(f) = formula {
            wb.sheets[0].set(
                0,
                1,
                Cell {
                    value: Value::Empty,
                    formula: Some(f.into()),
                },
            );
        }
        sheetcore::xlsx::save_atomic(path, &wb).unwrap();
    }

    fn wait_for_tab_saves_done(app: &mut SheetApp, ctx: &egui::Context, timeout_secs: u64) {
        let deadline = Instant::now() + Duration::from_secs(timeout_secs);
        while Instant::now() < deadline {
            app.poll_parked_pivot_refreshes(ctx);
            tick_autosave(app, Some(ctx));
            poll_save(app);
            let any_pending = app.tasks.saving.is_some()
                || app.tasks.manual_save_queued
                || app.tasks.save_after_recalc
                || app.workspace.tabs.iter().any(|t| match t {
                    TabSlot::Active => false,
                    TabSlot::Parked(doc) => {
                        doc.core.tasks.saving.is_some()
                            || doc.core.tasks.manual_save_queued
                            || doc.core.tasks.save_after_recalc
                            || doc
                                .state
                                .calc
                                .parked_pivot
                                .as_ref()
                                .is_some_and(|p| p.has_pending_save())
                    }
                });
            if !any_pending {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn close_copy_book(ctx: &egui::Context, path: &Path) -> Box<SheetApp> {
        make_saved_xlsx(path, 10.0, Some("=A1*2"));
        let mut app = SheetApp::new_with_context(ctx, None);
        app.app.autosave = false;
        app.doc.collab.auto_share = false;
        app.workspace.has_open_workbook = true;
        app.wb = sheetcore::xlsx::load(path).unwrap();
        app.wb.sheets[0].set(0, 0, Cell { value: Value::Number(42.0), formula: None });
        app.wb.dirty = true;
        app
    }

    fn click_close_choice(app: &mut SheetApp, ctx: &egui::Context, label: &str) {
        click_dialog_choice(app, ctx, label, SheetApp::tab_close_confirm_dialog);
    }

    fn click_dialog_choice(
        app: &mut SheetApp,
        ctx: &egui::Context,
        label: &str,
        show: fn(&mut SheetApp, &egui::Context),
    ) {
        use egui::accesskit::{Action, ActionRequest, Role};
        ctx.enable_accesskit();
        let draw = |app: &mut SheetApp, events| {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(980.0, 720.0))),
                events,
                ..Default::default()
            };
            ctx.run(raw, |ctx| show(app, ctx))
        };
        let _ = draw(app, vec![]);
        let tree = draw(app, vec![]).platform_output.accesskit_update.unwrap();
        let (target, _) = tree.nodes.iter().find(|(_, n)| {
            n.role() == Role::Button && n.label() == Some(label) && !n.is_disabled()
        }).unwrap_or_else(|| panic!("missing enabled action {label}"));
        let _ = draw(app, vec![egui::Event::AccessKitActionRequest(ActionRequest {
            target: *target,
            action: Action::Click,
            data: None,
        })]);
    }

    fn saved_a1(path: &Path) -> Value {
        sheetcore::xlsx::load(path).unwrap().sheet(0).value(0, 0)
    }

    #[cfg(windows)]
    #[test]
    fn failed_save_as_does_not_offer_retry_on_the_source_or_another_tab() {
        use std::os::windows::fs::OpenOptionsExt;

        for parked in [false, true] {
            let env = crate::test_env::TestEnv::new("denied-copy-rename");
            let source = env.path("source.xlsx");
            let copy = env.path("copy.xlsx");
            let alternate = env.path("alternate.xlsx");
            let ctx = egui::Context::default();
            let mut app = close_copy_book(&ctx, &source);
            let uid = app.doc_uid;
            make_saved_xlsx(&copy, 80.0, None);
            let hold = std::fs::File::options().read(true).share_mode(0x1 | 0x2).open(&copy).unwrap();
            app.tasks.start_save(&mut app.wb, copy.clone());
            if parked {
                app.open_in_new_tab(PathBuf::new());
                app.doc.collab.auto_share = false;
                assert_ne!(uid, app.doc_uid);
            }
            wait_for_tab_saves_done(&mut app, &ctx, 20);
            let check = |notice: &NoticeBanner| {
                assert_eq!(notice.tag, Some("save_err"));
                assert_eq!(notice.target_doc_uid, Some(uid));
                assert!(notice.actions.iter().any(|(_, a)| *a == NoticeAction::SaveAs));
                assert!(!notice.actions.iter().any(|(_, a)| *a == NoticeAction::RetrySave));
            };
            // The active tab also displays a copy of a background document's failure.
            check(app.doc.load.notice.as_ref().expect("failed save notice"));
            if parked {
                let index = app.find_tab_by_uid(uid).unwrap();
                app.switch_tab(index);
                check(app.doc.load.notice.as_ref().expect("parked tab notice"));
            }
            assert_eq!(app.doc_uid, uid);
            assert_eq!(app.wb.path.as_ref(), Some(&source));
            assert!(app.wb.dirty);
            assert_eq!(saved_a1(&source), Value::Number(10.0));
            assert_eq!(saved_a1(&copy), Value::Number(80.0));

            env.sc("SC_SAVE_AS", alternate.to_str().unwrap());
            app.save(true);
            wait_for_tab_saves_done(&mut app, &ctx, 20);
            assert_eq!(app.wb.path.as_ref(), Some(&alternate), "{}", app.status);
            assert!(!app.wb.dirty);
            assert_eq!(saved_a1(&alternate), Value::Number(42.0));
            assert_eq!(saved_a1(&source), Value::Number(10.0));
            assert_eq!(saved_a1(&copy), Value::Number(80.0));
            drop(hold);
        }
    }

    #[cfg(windows)]
    #[test]
    fn failed_save_as_does_not_dirty_an_unchanged_original_or_clear_later_edits() {
        use std::os::windows::fs::OpenOptionsExt;

        for parked in [false, true] {
            for edit in [false, true] {
                let env = crate::test_env::TestEnv::new("denied-clean-copy");
                let source = env.path("source.xlsx");
                let copy = env.path("copy.xlsx");
                make_saved_xlsx(&source, 10.0, None);
                make_saved_xlsx(&copy, 80.0, None);
                let original = std::fs::read(&source).unwrap();
                let previous = std::fs::read(&copy).unwrap();
                let ctx = egui::Context::default();
                let mut app = SheetApp::new_with_context(&ctx, None);
                app.app.autosave = true;
                app.doc.collab.auto_share = false;
                app.workspace.has_open_workbook = true;
                app.wb = sheetcore::xlsx::load(&source).unwrap();
                let uid = app.doc_uid;
                assert!(!app.wb.dirty);
                let _hold = std::fs::File::options().read(true).share_mode(0x1 | 0x2).open(&copy).unwrap();
                env.sc("SC_SAVE_AS", copy.to_str().unwrap());
                app.save(true);
                assert!(app.tasks.saving.is_some(), "{}", app.status);
                if edit {
                    app.app.autosave = false;
                    app.begin_edit(Some("42".into()));
                    assert!(app.finish_pending_edit());
                    assert!(app.wb.dirty);
                    assert!(app.command_exec("FileSave", &ctx));
                    assert!(app.tasks.manual_save_queued);
                }
                if parked {
                    app.open_in_new_tab(PathBuf::new());
                    app.doc.collab.auto_share = false;
                    assert_ne!(app.doc_uid, uid);
                }
                wait_for_tab_saves_done(&mut app, &ctx, 20);
                if parked {
                    let tab = app.find_tab_by_uid(uid).unwrap();
                    app.switch_tab(tab);
                }
                assert_eq!(app.doc.load.notice.as_ref().unwrap().tag, Some("save_err"));
                assert_eq!(app.wb.path.as_ref(), Some(&source));
                assert!(!app.tasks.manual_save_queued);
                assert!(app.tasks.autosave_retry_at.is_some());
                assert_eq!(app.wb.dirty, edit, "parked={parked} edit={edit}");
                assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(if edit { 42.0 } else { 10.0 }));
                if !edit {
                    app.tasks.last_edit = Instant::now().checked_sub(Duration::from_secs(3600));
                    app.tasks.autosave_retry_at = None;
                    for _ in 0..3 {
                        tick_autosave(&mut *app, None);
                        assert!(app.tasks.saving.is_none());
                    }
                }
                assert_eq!(std::fs::read(&source).unwrap(), original);
                assert_eq!(std::fs::read(&copy).unwrap(), previous);
            }
        }
    }

    #[test]
    fn save_notice_never_redirects_to_the_owner_of_a_cross_book_draft() {
        for label in ["另存为", "重试"] {
            let env = crate::test_env::TestEnv::new("save-notice-formula-owner");
            let source = env.path("source.xlsx");
            let copy = env.path("copy.xlsx");
            env.sc("SC_SAVE_AS", copy.to_str().unwrap());
            let ctx = egui::Context::default();
            let mut app = close_copy_book(&ctx, &source);
            let uid = app.doc_uid;
            app.doc.load.push_notice(NoticeBanner {
                level: NoticeLevel::Error,
                title: "保存失败".into(),
                detail: "文件被占用".into(),
                actions: save_failure_actions(false, false),
                tag: Some("save_err"),
                target_doc_uid: Some(uid),
            });
            app.open_in_new_tab(PathBuf::new());
            app.doc.collab.auto_share = false;
            let owner = app.doc_uid;
            assert_ne!(uid, owner);
            app.begin_edit(Some("=1+".into()));
            let tab = app.find_tab_by_uid(uid).unwrap();
            app.switch_tab_for_ref(tab);
            assert_eq!(app.doc_uid, uid);
            app.editing.as_mut().unwrap().buf.push('2');
            click_dialog_choice(&mut app, &ctx, label, SheetApp::draw_notice_banner);
            assert_eq!(app.doc_uid, uid);
            assert_eq!(app.doc.load.notice.as_ref().unwrap().target_doc_uid, Some(uid));
            assert_eq!(app.editor.edit_doc_uid, Some(owner));
            assert_eq!(app.editing.as_ref().unwrap().buf, "=1+2");
            assert!(!app.has_pending_save() && !copy.exists());
            assert_eq!(saved_a1(&source), Value::Number(10.0));
            assert!(app.wb.dirty);
            app.cancel_edit();
            let tab = app.find_tab_by_uid(uid).unwrap();
            app.switch_tab(tab);
            click_dialog_choice(&mut app, &ctx, label, SheetApp::draw_notice_banner);
            wait_for_tab_saves_done(&mut app, &ctx, 20);
            assert_eq!(app.doc_uid, uid);
            assert!(!app.wb.dirty, "{}", app.status);
            if label == "另存为" {
                assert_eq!(saved_a1(&source), Value::Number(10.0));
                assert_eq!(saved_a1(&copy), Value::Number(42.0));
            } else {
                assert_eq!(saved_a1(&source), Value::Number(42.0));
                assert!(!copy.exists());
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn failed_same_path_save_can_still_retry_after_unlock() {
        use std::os::windows::fs::OpenOptionsExt;

        let env = crate::test_env::TestEnv::new("denied-source-rename");
        let source = env.path("source.xlsx");
        let ctx = egui::Context::default();
        let mut app = close_copy_book(&ctx, &source);
        let hold = std::fs::File::options().read(true).share_mode(0x1 | 0x2).open(&source).unwrap();
        app.tasks.start_save(&mut app.wb, source.clone());
        wait_for_tab_saves_done(&mut app, &ctx, 20);
        let notice = app.doc.load.notice.as_ref().expect("failed save notice");
        assert_eq!(notice.tag, Some("save_err"));
        assert_eq!(notice.target_doc_uid, Some(app.doc_uid));
        assert!(notice.actions.iter().any(|(_, a)| *a == NoticeAction::RetrySave));
        assert!(notice.actions.iter().any(|(_, a)| *a == NoticeAction::SaveAs));
        assert!(app.wb.dirty);
        assert_eq!(saved_a1(&source), Value::Number(10.0));
        drop(hold);
        app.save(false);
        wait_for_tab_saves_done(&mut app, &ctx, 20);
        assert!(!app.wb.dirty, "{}", app.status);
        assert_eq!(saved_a1(&source), Value::Number(42.0));
    }

    #[test]
    fn close_save_as_survives_recalc_for_tab_and_window_exit() {
        for exiting in [false, true] {
            let env = crate::test_env::TestEnv::new("close-copy-recalc");
            let source = env.path("source.xlsx");
            let copy = env.path("copy.xlsx");
            env.sc("SC_SAVE_AS", copy.to_str().unwrap());
            let ctx = egui::Context::default();
            let mut app = close_copy_book(&ctx, &source);
            let (_tx, rx) = std::sync::mpsc::channel();
            app.doc.calc.bg_recalc_rx = Some(rx);
            if exiting {
                let mut raw = egui::RawInput::default();
                raw.viewports.get_mut(&egui::ViewportId::ROOT).unwrap().events
                    .push(egui::ViewportEvent::Close);
                let _ = ctx.run(raw, |ctx| {
                    app.commit_edit_before_close(ctx);
                    app.advance_save_and_exit(ctx);
                });
            } else {
                // An earlier Ctrl+S has not reached disk. The close choice supersedes it.
                app.save(false);
                assert!(app.tasks.save_after_recalc);
                app.request_close_tab(0);
            }
            assert_eq!(app.workspace.tab_close_confirm, Some(app.doc_uid));
            click_close_choice(&mut app, &ctx, "另存为");
            assert_eq!(app.tasks.close_save_as_uid, Some(app.doc_uid));
            assert_eq!(app.workspace.save_all_before_exit, exiting);
            app.advance_save_and_exit(&ctx);
            assert!(app.tasks.saving.is_none() && !copy.exists());
            assert_eq!(saved_a1(&source), Value::Number(10.0));

            app.doc.calc.bg_recalc_rx = None;
            // A second deferred original-file save must not beat the close queue.
            save_committed(&mut *app, false, None);
            assert!(app.tasks.saving.is_none());
            app.advance_save_and_exit(&ctx);
            assert_eq!(app.tasks.saving.as_ref().unwrap().target, copy);
            wait_for_tab_saves_done(&mut app, &ctx, 15);
            assert!(app.tasks.close_save_as_uid.is_none() && !app.wb.dirty);
            let frame = ctx.run(Default::default(), |ctx| app.advance_save_and_exit(ctx));
            if exiting {
                assert!(frame.viewport_output[&egui::ViewportId::ROOT].commands
                    .contains(&egui::ViewportCommand::Close));
            } else {
                assert!(!app.workspace.has_open_workbook);
            }
            assert_eq!(saved_a1(&source), Value::Number(10.0));
            assert_eq!(saved_a1(&copy), Value::Number(42.0));
        }
    }

    #[test]
    fn close_save_as_cancel_then_retry_or_cancel_close_preserves_source() {
        for retry in [true, false] {
            let env = crate::test_env::TestEnv::new("close-copy-cancel");
            let source = env.path("source.xlsx");
            let copy = env.path("copy.xlsx");
            env.sc("SC_SAVE_AS", "<cancel>");
            let ctx = egui::Context::default();
            let mut app = close_copy_book(&ctx, &source);
            let uid = app.doc_uid;
            let (_tx, rx) = std::sync::mpsc::channel();
            app.doc.calc.bg_recalc_rx = Some(rx);
            if retry {
                app.request_close_tab(0);
            } else {
                app.workspace.save_all_before_exit = true;
                app.workspace.prompt_next_dirty_on_exit = true;
                app.advance_save_and_exit(&ctx);
            }
            click_close_choice(&mut app, &ctx, "另存为");
            app.doc.calc.bg_recalc_rx = None;
            app.advance_save_and_exit(&ctx);
            assert_eq!(app.workspace.tab_close_confirm, Some(uid));
            assert_eq!(app.workspace.resume_exit_after_close_choice, !retry);
            assert!(app.workspace.close_save_error.as_deref().unwrap().contains("取消"));
            assert!(app.workspace.has_open_workbook && app.wb.dirty && !app.has_pending_save());
            assert!(app.workspace.pending_tab_closes.is_empty());
            assert_eq!(saved_a1(&source), Value::Number(10.0));
            env.sc("SC_SAVE_AS", copy.to_str().unwrap());
            if retry {
                click_close_choice(&mut app, &ctx, "重试");
                wait_for_tab_saves_done(&mut app, &ctx, 15);
                assert_eq!(saved_a1(&copy), Value::Number(42.0));
                assert_eq!(saved_a1(&source), Value::Number(10.0));
            } else {
                click_close_choice(&mut app, &ctx, "取消");
                app.advance_save_and_exit(&ctx);
                assert!(app.workspace.tab_close_confirm.is_none());
                assert!(!app.workspace.save_all_before_exit && !app.workspace.resume_exit_after_close_choice);
                assert!(app.workspace.has_open_workbook && app.wb.dirty && !app.has_pending_save());
                assert!(!app.workspace.close_confirmed_uids.contains(&uid));
                assert_eq!(saved_a1(&source), Value::Number(10.0));
                // A fresh, explicit Save on the next close may write the original.
                app.request_close_tab(0);
                click_close_choice(&mut app, &ctx, "保存");
                wait_for_tab_saves_done(&mut app, &ctx, 15);
                assert_eq!(saved_a1(&source), Value::Number(42.0));
                assert!(!copy.exists());
            }
            assert!(app.tasks.close_save_as_uid.is_none());
        }
    }

    #[test]
    fn parked_close_save_as_retries_on_its_own_uid_after_reorder() {
        let env = crate::test_env::TestEnv::new("parked-close-copy");
        let source = env.path("source.xlsx");
        let other = env.path("other.xlsx");
        let copy = env.path("copy.xlsx");
        env.sc("SC_SAVE_AS", source.to_str().unwrap());
        make_saved_xlsx(&other, 99.0, None);
        let ctx = egui::Context::default();
        let mut app = close_copy_book(&ctx, &source);
        let uid = app.doc_uid;
        let (_tx, rx) = std::sync::mpsc::channel();
        app.doc.calc.bg_recalc_rx = Some(rx);
        app.request_close_tab(0);
        click_close_choice(&mut app, &ctx, "另存为");
        app.open_in_new_tab(PathBuf::new());
        app.doc.collab.auto_share = false;
        app.wb = sheetcore::xlsx::load(&other).unwrap();
        assert!(app.move_tab(0, 1));
        let other_uid = app.doc_uid;
        assert_ne!(uid, other_uid);
        app.advance_save_and_exit(&ctx);
        // Choosing the source as the copy must still be refused by the path guard.
        assert_eq!(app.workspace.tab_close_confirm, Some(uid));
        assert!(app.workspace.close_save_error.is_some() && !app.has_pending_save());
        assert_eq!(saved_a1(&source), Value::Number(10.0));
        env.sc("SC_SAVE_AS", copy.to_str().unwrap());
        click_close_choice(&mut app, &ctx, "重试");
        wait_for_tab_saves_done(&mut app, &ctx, 15);
        app.advance_save_and_exit(&ctx);
        assert_eq!(app.workspace.tabs.len(), 1);
        assert_eq!(app.doc_uid, other_uid);
        assert!(app.tasks.close_save_as_uid.is_none());
        assert_eq!(saved_a1(&source), Value::Number(10.0));
        assert_eq!(saved_a1(&other), Value::Number(99.0));
        assert_eq!(saved_a1(&copy), Value::Number(42.0));
    }

    #[test]
    fn h15_switch_tab_converts_save_after_recalc_to_manual_queue_and_completes_while_parked() {
        let env = crate::test_env::TestEnv::new("save-ocr-h15-switch-tab");
        let p0 = env.path("book0.xlsx");
        let p1 = env.path("book1.xlsx");
        make_saved_xlsx(&p0, 10.0, Some("=A1*2"));
        make_saved_xlsx(&p1, 20.0, None);

        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.app.autosave = false;
        app.doc.collab.auto_share = false;
        app.workspace.has_open_workbook = true;
        app.wb = sheetcore::xlsx::load(&p0).unwrap();
        let tab0_uid = app.doc_uid;

        app.open_in_new_tab(PathBuf::new());
        app.doc.collab.auto_share = false;
        app.wb = sheetcore::xlsx::load(&p1).unwrap();
        // Switch back to tab 0 so tab 0 is active.
        tabs::switch_tab(&mut *app, 0);
        assert_eq!(app.doc_uid, tab0_uid);

        // Edit tab 0 and simulate an in-flight background recalc so Ctrl+S defers to `save_after_recalc`.
        app.wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Number(42.0),
                formula: None,
            },
        );
        app.wb.dirty = true;
        let (_tx, rx) = std::sync::mpsc::channel();
        app.doc.calc.bg_recalc_rx = Some(rx);
        assert!(active_calculation_in_flight(&*app));

        save_committed(&mut *app, false, None);
        assert!(app.tasks.save_after_recalc, "Ctrl+S during bg recalc must set save_after_recalc");
        assert!(app.tasks.saving.is_none());

        // Switching to tab 1 cancels tab 0's bg recalc and MUST never strand `save_after_recalc == true`
        // on the parked tab; it hands off to parked background dispatch so the manual save completes.
        tabs::switch_tab(&mut *app, 1);
        let TabSlot::Parked(parked0) = &app.workspace.tabs[0] else {
            panic!("tab 0 must be parked after switching to tab 1");
        };
        assert!(
            !parked0.core.tasks.save_after_recalc,
            "H15: parked tab must never retain save_after_recalc == true"
        );
        assert!(
            parked0.core.tasks.manual_save_queued
                || parked0
                    .state
                    .calc
                    .parked_pivot
                    .as_ref()
                    .is_some_and(|p| p.has_pending_save()),
            "H15: parked tab must hand off save_after_recalc to parked save dispatch"
        );

        // Even with autosave=false, background polling dispatches and completes tab 0's save while parked.
        wait_for_tab_saves_done(&mut *app, &ctx, 15);
        let TabSlot::Parked(parked0) = &app.workspace.tabs[0] else {
            panic!("tab 0 must remain parked");
        };
        assert!(!parked0.core.wb.dirty, "H15: parked tab must finish saving");
        assert!(!parked0.core.tasks.save_after_recalc);
        assert!(!parked0.core.tasks.manual_save_queued);
        assert!(parked0.state.calc.parked_pivot.is_none());
        assert!(
            tabs::can_rename_tab(&*app, tab0_uid).is_ok(),
            "H15: parked tab rename must be unblocked once save finishes"
        );
        let reloaded = sheetcore::xlsx::load(&p0).unwrap();
        assert_eq!(reloaded.sheet(0).value(0, 0), Value::Number(42.0));

        // Also verify direct `manual_save_queued` dispatch on a parked tab with `autosave = false`.
        if let TabSlot::Parked(parked0) = &mut app.workspace.tabs[0] {
            parked0.core.wb.sheets[0].set(
                0,
                0,
                Cell {
                    value: Value::Number(84.0),
                    formula: None,
                },
            );
            parked0.core.wb.dirty = true;
            parked0.core.tasks.manual_save_queued = true;
        }
        wait_for_tab_saves_done(&mut *app, &ctx, 15);
        assert_eq!(
            sheetcore::xlsx::load(&p0).unwrap().sheet(0).value(0, 0),
            Value::Number(84.0)
        );
    }

    #[test]
    fn h15_save_all_open_tabs_does_not_strand_parked_recalc_tab() {
        let env = crate::test_env::TestEnv::new("save-ocr-h15-save-all");
        let p0 = env.path("clean_active.xlsx");
        let p1 = env.path("dirty_parked_recalc.xlsx");
        make_saved_xlsx(&p0, 1.0, None);
        make_saved_xlsx(&p1, 5.0, Some("=A1+100"));

        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.app.autosave = false;
        app.doc.collab.auto_share = false;
        app.workspace.has_open_workbook = true;
        app.wb = sheetcore::xlsx::load(&p0).unwrap();
        let orig_uid = app.doc_uid;

        app.open_in_new_tab(PathBuf::new());
        app.doc.collab.auto_share = false;
        app.wb = sheetcore::xlsx::load(&p1).unwrap();
        let tab1_uid = app.doc_uid;
        app.wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Number(77.0),
                formula: None,
            },
        );
        app.wb.dirty = true;
        app.tasks.needs_full = true;

        // Park tab 1 and make tab 0 active (clean).
        tabs::switch_tab(&mut *app, 0);
        assert_eq!(app.doc_uid, orig_uid);

        save_all_open_tabs(&mut *app);
        assert_eq!(app.doc_uid, orig_uid, "save_all_open_tabs must restore original active tab");
        assert!(
            app.status.contains('1'),
            "save_all_open_tabs must accurately report 1 started workbook: {}",
            app.status
        );

        let TabSlot::Parked(parked1) = &app.workspace.tabs[1] else {
            panic!("tab 1 must be parked");
        };
        assert!(
            !parked1.core.tasks.save_after_recalc,
            "H15: save_all_open_tabs must not strand parked tab in save_after_recalc == true"
        );
        assert!(
            parked1.core.tasks.saving.is_some()
                || parked1.core.tasks.manual_save_queued
                || parked1
                    .state
                    .calc
                    .parked_pivot
                    .as_ref()
                    .is_some_and(|p| p.has_pending_save())
                || !parked1.core.wb.dirty,
            "H15: parked tab must either be saving or queued for immediate background dispatch"
        );

        wait_for_tab_saves_done(&mut *app, &ctx, 15);
        let TabSlot::Parked(parked1) = &app.workspace.tabs[1] else {
            panic!("tab 1 must remain parked");
        };
        assert!(!parked1.core.wb.dirty, "H15: parked tab 1 must complete saving");
        assert!(
            tabs::can_rename_tab(&*app, tab1_uid).is_ok(),
            "H15: parked tab 1 must be renamable after save completes"
        );
        let reloaded = sheetcore::xlsx::load(&p1).unwrap();
        assert_eq!(reloaded.sheet(0).value(0, 0), Value::Number(77.0));
        assert_eq!(reloaded.sheet(0).value(0, 1), Value::Number(177.0));
    }

    #[test]
    fn m17_autosave_and_close_save_guard_unhydrated_remote_dispimg_and_pending_media() {
        let env = crate::test_env::TestEnv::new("save-ocr-m17-media-guards");
        let local_copy = env.path("guest_local_copy.xlsx");
        make_saved_xlsx(&local_copy, 100.0, None);

        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.app.autosave = true;
        app.doc.collab.auto_share = false;
        app.workspace.has_open_workbook = true;
        app.wb = sheetcore::xlsx::load(&local_copy).unwrap();
        let uid = app.doc_uid;

        // Place a remote DISPIMG formula without local bytes and register it as unhydrated.
        app.wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Empty,
                formula: Some(r#"=DISPIMG("ID_M17_MISSING",1)"#.into()),
            },
        );
        app.wb.dirty = true;
        app.tasks.manual_save_queued = true;
        app.doc.collab.media.reset_from_manifest(
            9,
            true,
            Vec::new(),
            vec![crate::collab_media::PendingCellImageMeta {
                id: "ID_M17_MISSING".into(),
                ext: "png".into(),
                alt: "missing".into(),
                width: 16,
                height: 16,
                sha256: [0xAB; 32],
                byte_len: 64,
                needs_fetch: true,
            }],
            false,
        );
        assert_eq!(
            media_state(&app.wb, &mut app.tasks, &app.doc.collab.media),
            PictureState::Missing
        );

        // 1) tick_autosave MUST defer (must not overwrite disk with broken cell image).
        tick_autosave(&mut *app, Some(&ctx));
        assert!(
            app.tasks.saving.is_none(),
            "M17: tick_autosave must not dispatch save while remote DISPIMG/media is pending"
        );
        assert_eq!(
            sheetcore::xlsx::load(&local_copy).unwrap().sheet(0).value(0, 0),
            Value::Number(100.0)
        );

        // 2) Even after clearing pending queue (simulating detached guest retaining unhydrated DISPIMG),
        //    both tick_autosave and save_closing_document must still block.
        app.doc.collab.media.clear_keeping_unhydrated_remote_dispimg();
        assert!(!app.doc.collab.media.has_pending());
        assert!(app.doc.collab.media.has_unhydrated_remote_dispimg(&app.wb));

        tick_autosave(&mut *app, None);
        assert!(
            app.tasks.saving.is_none(),
            "M17: tick_autosave must defer when detached guest still has unhydrated remote DISPIMG"
        );

        app.workspace.pending_tab_closes.push(uid);
        save_closing_document(&mut *app, 0, false);
        assert!(
            app.tasks.saving.is_none(),
            "M17: save_closing_document must not save broken remote DISPIMG"
        );
        assert_eq!(
            app.workspace.tab_close_confirm,
            Some(uid),
            "M17: save_closing_document must pause close on unhydrated remote DISPIMG"
        );
        assert!(
            app.workspace
                .close_save_error
                .as_deref()
                .is_some_and(|m| m.contains("图片")),
            "M17: close_save_error must explain missing images, got {:?}",
            app.workspace.close_save_error
        );
        assert_eq!(
            sheetcore::xlsx::load(&local_copy).unwrap().sheet(0).value(0, 0),
            Value::Number(100.0)
        );
    }
    /// A workbook opened from `path` that shows a picture its file does not contain.
    fn book_missing_a_picture(ctx: &egui::Context, path: &Path) -> Box<SheetApp> {
        make_saved_xlsx(path, 100.0, None);
        let mut app = SheetApp::new_with_context(ctx, None);
        app.app.autosave = true;
        app.doc.collab.auto_share = false;
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.wb = sheetcore::xlsx::load(path).unwrap();
        app.wb.sheets[0].pictures.push(sheetcore::pic::Picture {
            rect: (0, 0, 2, 2),
            part: "xl/media/never_arrived.png".into(),
            name: "Missing".into(),
            ..Default::default()
        });
        app.wb.sheets[0].set(0, 0, Cell { value: Value::Number(7.0), formula: None });
        app.wb.dirty = true;
        app
    }

    fn missing_pictures_shown(app: &SheetApp) -> bool {
        app.doc.load.notice.as_ref().is_some_and(|n| n.tag == Some(MISSING_PICTURES_TAG))
    }

    #[test]
    fn picture_copy_cancel_refusal_and_retry_preserve_media_until_commit() {
        let env = crate::test_env::TestEnv::new("copy-without-missing");
        let ctx = egui::Context::default();
        let original = env.path("source.xlsx");
        let mut app = book_missing_a_picture(&ctx, &original);
        app.app.autosave = false;
        let uid = app.doc_uid;
        let generation = app.doc_gen;
        let history = app.undo.depth();
        app.doc.collab.media.reset_from_manifest(
            41, false,
            vec![crate::collab_media::ManifestPictureRef {
                part: "xl/media/never_arrived.png".into(), sha256: [2; 32],
                byte_len: 100, needs_fetch: true,
            }],
            vec![], false,
        );
        let unchanged = |app: &SheetApp| {
            assert_eq!(app.wb.path.as_ref(), Some(&original));
            assert_eq!(app.wb.sheet(0).pictures.len(), 1);
            assert_eq!(app.doc.collab.media.pending_count(), 1);
            assert_eq!(app.doc.collab.media.conn_gen(), 41);
            assert_eq!(app.doc_gen, generation);
            assert_eq!(app.undo.depth(), history);
            assert!(app.wb.dirty && app.tasks.saving.is_none(), "{}", app.status);
            assert_eq!(saved_a1(&original), Value::Number(100.0));
        };
        let directory = env.path("directory.xlsx");
        std::fs::create_dir(&directory).unwrap();
        for choice in ["<cancel>", original.to_str().unwrap(), directory.to_str().unwrap()] {
            env.sc("SC_SAVE_AS", choice);
            save_copy_without_missing_pictures(&mut *app);
            wait_for_tab_saves_done(&mut app, &ctx, 15);
            unchanged(&app);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let occupied = env.path("occupied.xlsx");
            make_saved_xlsx(&occupied, 98.0, None);
            let hold = std::fs::OpenOptions::new().read(true).share_mode(1).open(&occupied).unwrap();
            env.sc("SC_SAVE_AS", occupied.to_str().unwrap());
            save_copy_without_missing_pictures(&mut *app);
            assert!(app.tasks.saving.is_some(), "{}", app.status);
            wait_for_tab_saves_done(&mut app, &ctx, 15);
            drop(hold);
            unchanged(&app);
            assert_eq!(saved_a1(&occupied), Value::Number(98.0));
        }
        app.save(false);
        unchanged(&app);
        let copy = env.path("copy.xlsx");
        env.sc("SC_SAVE_AS", copy.to_str().unwrap());
        save_copy_without_missing_pictures(&mut *app);
        assert!(app.tasks.saving.is_some(), "{}", app.status);
        assert_eq!(app.wb.sheet(0).pictures.len(), 1);
        assert_eq!(app.doc.collab.media.pending_count(), 1);
        app.open_in_new_tab(PathBuf::new());
        assert_ne!(app.doc_uid, uid);
        wait_for_tab_saves_done(&mut app, &ctx, 15);
        assert!(app.wb.path.is_none());
        app.switch_tab(0);
        assert_eq!(app.doc_uid, uid);
        assert_eq!(app.wb.path.as_ref(), Some(&copy), "{}", app.status);
        assert!(!app.wb.dirty && !app.wb.sheet(0).pictures_dirty);
        assert!(app.wb.sheet(0).pictures.is_empty());
        assert!(!app.doc.collab.media.has_pending());
        assert_eq!(app.undo.depth(), history);
        assert_eq!(saved_a1(&original), Value::Number(100.0));
        assert_eq!(saved_a1(&copy), Value::Number(7.0));
        assert!(sheetcore::xlsx::load(&copy).unwrap().sheet(0).pictures.is_empty());
    }

    #[test]
    fn picture_copy_keeps_new_edits_hydration_and_reconnected_media() {
        for change in ["edit", "hydrated", "added", "reconnected"] {
            let env = crate::test_env::TestEnv::new("copy-without-missing-stale");
            let ctx = egui::Context::default();
            let original = env.path("source.xlsx");
            let copy = env.path("copy.xlsx");
            let mut app = book_missing_a_picture(&ctx, &original);
            app.app.autosave = false;
            env.sc("SC_SAVE_AS", copy.to_str().unwrap());
            save_copy_without_missing_pictures(&mut *app);
            assert!(app.tasks.saving.is_some(), "{}", app.status);
            match change {
                "edit" => {
                    app.begin_edit(Some("53".into()));
                    assert!(app.commit_edit(None));
                }
                "hydrated" => {
                    app.wb.sheets[0].pictures[0].data = Some(std::sync::Arc::new(vec![42]));
                }
                "added" => {
                    let mut later = app.wb.sheet(0).pictures[0].clone();
                    later.part = "xl/media/later.png".into();
                    app.wb.sheets[0].pictures.push(later);
                }
                _ => app.doc.collab.media.set_conn_gen(42, true),
            }
            let generation = app.doc_gen;
            let history = app.undo.depth();
            wait_for_tab_saves_done(&mut app, &ctx, 15);
            assert!(app.tasks.saving.is_none() && app.wb.dirty, "{change}: {}", app.status);
            assert_eq!(app.wb.path.as_ref(), Some(&original), "{change}");
            assert_eq!(app.doc_gen, generation);
            assert_eq!(app.undo.depth(), history);
            assert_eq!(app.wb.sheet(0).pictures.len(), if change == "added" { 2 } else { 1 });
            assert_eq!(app.wb.sheet(0).pictures[0].data.is_some(), change == "hydrated");
            assert_eq!(app.doc.collab.media.is_active(), change == "reconnected");
            if change == "edit" {
                assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(53.0));
            }
            assert_eq!(saved_a1(&original), Value::Number(100.0));
            assert_eq!(saved_a1(&copy), Value::Number(7.0));
            assert!(sheetcore::xlsx::load(&copy).unwrap().sheet(0).pictures.is_empty());
        }
    }

    #[test]
    fn missing_pictures_pause_autosave_once_without_reading_the_file_every_frame() {
        let env = crate::test_env::TestEnv::new("autosave-missing-pictures");
        let ctx = egui::Context::default();
        let path = env.path("book.xlsx");
        let mut app = book_missing_a_picture(&ctx, &path);
        let checks = |app: &mut SheetApp, frames: u32| {
            let before = app.tasks.pictures.lookups;
            for _ in 0..frames {
                tick_autosave(app, Some(&ctx));
                app.tasks.pictures.settle();
            }
            app.tasks.pictures.lookups - before
        };

        // Nothing is due yet, so nothing is read.
        app.tasks.last_edit = Some(Instant::now());
        assert_eq!(checks(&mut app, 60), 0);
        assert!(!missing_pictures_shown(&app));

        // Due: one look, one notice with a way out, and no save.
        app.tasks.last_edit = Instant::now().checked_sub(Duration::from_secs(3600));
        assert_eq!(checks(&mut app, 60), 1);
        assert!(app.tasks.saving.is_none());
        assert!(missing_pictures_shown(&app), "{}", app.status);
        let notice = app.doc.load.notice.as_ref().unwrap();
        assert!(notice.detail.contains("自动保存也已暂停"), "{}", notice.detail);
        assert!(notice.actions.iter().any(|(_, a)| *a == NoticeAction::SaveWithoutMissingPictures));

        // Later tries stay quiet once the user has closed the notice.
        app.doc.load.dismiss_notice();
        app.tasks.autosave_retry_at = None;
        assert_eq!(checks(&mut app, 1), 0, "the answer is still known");
        assert!(!missing_pictures_shown(&app));
        // A save the user asked for gets an answer every time and does not stay queued.
        app.tasks.manual_save_queued = true;
        assert_eq!(checks(&mut app, 60), 0);
        assert!(missing_pictures_shown(&app) && !app.tasks.manual_save_queued);

        // The picture is there again: autosave goes on and the notice leaves.
        app.wb.sheets[0].pictures.clear();
        app.tasks.autosave_retry_at = None;
        tick_autosave(&mut *app, Some(&ctx));
        assert!(app.tasks.saving.is_some(), "{}", app.status);
        assert!(!missing_pictures_shown(&app));
        wait_for_tab_saves_done(&mut *app, &ctx, 15);
        assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(0).value(0, 0), Value::Number(7.0));
    }

    /// A workbook opened from `path` whose only picture is still in its file.
    fn book_with_an_unloaded_picture(ctx: &egui::Context, path: &Path) -> Box<SheetApp> {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].pictures.push(sheetcore::pic::Picture {
            rect: (1, 1, 4, 4),
            part: "xl/media/photo.png".into(),
            data: Some(std::sync::Arc::new(PNG_1X1.to_vec())),
            ext: "png".into(),
            name: "Photo".into(),
            ..Default::default()
        });
        wb.sheets[0].pictures_dirty = true;
        sheetcore::xlsx::save_atomic(path, &wb).unwrap();
        let mut app = SheetApp::new_with_context(ctx, None);
        app.app.autosave = false;
        app.doc.collab.auto_share = false;
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.wb = sheetcore::xlsx::load(path).unwrap();
        for pic in &mut app.wb.sheets[0].pictures {
            pic.data = None;
        }
        assert_eq!(app.wb.unloaded_picture_parts().count(), 1);
        app.wb.sheets[0].set(0, 0, Cell { value: Value::Number(7.0), formula: None });
        app.wb.dirty = true;
        app
    }

    const PNG_1X1: &[u8] = &[
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6,
        0, 0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 156, 99, 0, 1, 0, 0, 5, 0, 1,
        13, 10, 45, 180, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
    ];

    /// Draws `draw` for one frame and returns the labels of its buttons, disabled ones marked.
    fn dialog_buttons(ctx: &egui::Context, mut draw: impl FnMut(&egui::Context)) -> Vec<String> {
        ctx.enable_accesskit();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(980.0, 720.0))),
            ..Default::default()
        };
        let out = ctx.run(input, |ctx| draw(ctx));
        let tree = out.platform_output.accesskit_update.unwrap();
        tree.nodes
            .iter()
            .filter(|(_, n)| n.role() == egui::accesskit::Role::Button)
            .filter_map(|(_, n)| {
                let off = if n.is_disabled() { " (off)" } else { "" };
                n.label().map(|label| format!("{label}{off}"))
            })
            .collect()
    }

    #[test]
    fn close_and_update_dialogs_open_the_package_once_for_unloaded_pictures() {
        let env = crate::test_env::TestEnv::new("dialogs-check-pictures-once");
        let ctx = egui::Context::default();
        let mut app = book_with_an_unloaded_picture(&ctx, &env.path("book.xlsx"));
        app.workspace.tab_close_confirm = Some(app.doc_uid);
        let without = "不含缺失图片另存".to_string();
        let draw = |app: &mut SheetApp| dialog_buttons(&ctx, |ctx| app.tab_close_confirm_dialog(ctx));

        // Until the worker has answered, choosing another place waits and says why.
        draw(&mut app);
        assert_eq!(app.tasks.pictures.lookups, 1);
        app.tasks.pictures.settle();
        for _ in 0..10 {
            let buttons = draw(&mut app);
            assert!(!buttons.contains(&without), "{buttons:?}");
            assert!(buttons.contains(&"另存为".to_string()), "{buttons:?}");
        }
        assert_eq!(app.tasks.pictures.lookups, 1, "ten frames opened the package again");

        // A picture that is added without its data is noticed. The drawings have to be read for
        // it once, then the answer stays.
        app.wb.sheets[0].pictures.push(sheetcore::pic::Picture {
            part: "xl/media/never_arrived.png".into(),
            ..Default::default()
        });
        draw(&mut app);
        app.tasks.pictures.settle();
        for _ in 0..10 {
            assert!(draw(&mut app).contains(&without));
        }
        assert_eq!(app.tasks.pictures.lookups, 2);

        // The update dialog asks the same question and uses the same answer.
        app.app.update_ui.installed_ready_version = Some("99.0".into());
        assert!(app.app.update_ui.required());
        let mut draw_update = || dialog_buttons(&ctx, |ctx| app.update_dialog(ctx));
        draw_update();
        for _ in 0..10 {
            let buttons = draw_update();
            assert!(buttons.contains(&without), "{buttons:?}");
        }
        assert_eq!(app.tasks.pictures.lookups, 2);

        // It arrives: nothing is missing, and nothing has to be read to know that.
        app.wb.sheets[0].pictures.last_mut().unwrap().data =
            Some(std::sync::Arc::new(PNG_1X1.to_vec()));
        assert!(!draw(&mut app).contains(&without));
        assert_eq!(app.tasks.pictures.lookups, 2);

        // Another package behind the document, another look.
        app.wb.path = Some(env.path("elsewhere.xlsx"));
        assert_eq!(app.tasks.pictures.state(&app.wb), PictureState::Checking);
        assert_eq!(app.tasks.pictures.lookups, 3);
    }

    #[test]
    fn save_without_a_known_answer_lets_its_worker_refuse_missing_pictures() {
        let env = crate::test_env::TestEnv::new("save-worker-checks-pictures");
        let ctx = egui::Context::default();
        let path = env.path("book.xlsx");
        let mut app = book_missing_a_picture(&ctx, &path);
        app.app.autosave = false;

        save_committed(&mut *app, false, None);
        assert_eq!(app.tasks.pictures.lookups, 0, "the window looks at nothing itself");
        assert!(app.tasks.saving.is_some(), "{}", app.status);
        wait_for_tab_saves_done(&mut *app, &ctx, 15);
        assert!(app.wb.dirty, "the change is still unsaved");
        assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(0).value(0, 0), Value::Number(100.0));
        let notice = app.doc.load.notice.as_ref().expect("the refusal is explained");
        assert_eq!(notice.tag, Some(MISSING_PICTURES_TAG));
        assert!(notice.actions.iter().any(|(_, a)| *a == NoticeAction::SaveWithoutMissingPictures));

        // Now it is known, so the next try is refused at once and nothing is started.
        save_committed(&mut *app, false, None);
        assert!(app.tasks.saving.is_none());
        assert!(app.status.contains("图片"), "{}", app.status);
        assert_eq!(app.tasks.pictures.lookups, 0);
    }

    #[test]
    fn a_book_whose_pictures_are_in_its_file_saves_and_is_checked_anew_afterwards() {
        let env = crate::test_env::TestEnv::new("save-unloaded-pictures");
        let ctx = egui::Context::default();
        let path = env.path("book.xlsx");
        let mut app = book_with_an_unloaded_picture(&ctx, &path);
        assert_eq!(app.tasks.pictures.state(&app.wb), PictureState::Checking);
        app.tasks.pictures.settle();
        assert_eq!(app.tasks.pictures.state(&app.wb), PictureState::Complete);

        save_committed(&mut *app, false, None);
        wait_for_tab_saves_done(&mut *app, &ctx, 15);
        assert!(!app.wb.dirty, "{}", app.status);
        let saved = sheetcore::xlsx::load(&path).unwrap();
        assert_eq!(saved.sheet(0).value(0, 0), Value::Number(7.0));
        assert_eq!(saved.sheet(0).pictures.len(), 1);
        assert!(saved.unhydrated_picture_parts().is_empty());

        // The save replaced the package, so the old answer is gone.
        if app.wb.unloaded_picture_parts().next().is_some() {
            assert_eq!(app.tasks.pictures.state(&app.wb), PictureState::Checking);
        }
    }

    #[test]
    fn closing_a_book_with_missing_pictures_offers_a_copy_without_them() {
        let env = crate::test_env::TestEnv::new("close-missing-pictures");
        let ctx = egui::Context::default();
        let path = env.path("book.xlsx");
        let mut app = book_missing_a_picture(&ctx, &path);
        let uid = app.doc_uid;

        app.workspace.pending_tab_closes.push(uid);
        save_closing_document(&mut *app, 0, false);
        assert!(app.tasks.saving.is_none() && app.status.contains("核对"), "{}", app.status);
        app.tasks.pictures.settle();
        advance_save_and_exit(&mut *app, &ctx);
        assert_eq!(app.workspace.tab_close_confirm, Some(uid));
        let explained = app.workspace.close_save_error.take().unwrap_or_default();
        assert!(explained.contains("图片") && explained.contains("另存为"), "{explained}");

        // 另存为 in that dialog.
        app.workspace.tab_close_confirm = None;
        app.workspace.pending_tab_closes.push(uid);
        save_closing_document(&mut *app, 0, true);
        assert!(app.workspace.tab_close_confirm.is_none(), "the same dialog must not come back");
        assert!(!app.workspace.pending_tab_closes.contains(&uid), "the book stays open meanwhile");
        let notice = app.doc.load.notice.as_ref().expect("a way to save the copy");
        assert!(notice.actions.iter().any(|(_, a)| *a == NoticeAction::SaveWithoutMissingPictures));

        let copy = env.path("copy.xlsx");
        env.sc("SC_SAVE_AS", copy.to_str().unwrap());
        save_copy_without_missing_pictures(&mut *app);
        assert_eq!(app.wb.sheet(0).pictures.len(), 1);
        wait_for_tab_saves_done(&mut *app, &ctx, 15);
        assert!(app.wb.sheet(0).pictures.is_empty());
        assert_eq!(sheetcore::xlsx::load(&copy).unwrap().sheet(0).value(0, 0), Value::Number(7.0));
        assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheet(0).value(0, 0), Value::Number(100.0), "the original is untouched");
    }
}
