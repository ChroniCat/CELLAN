//! A disconnected user's conflict drafts are not part of a workbook save.
//! Reuse the owning tab's close prompt, but never run Save/Discard implicitly
//! after a copy. The user needs time to paste it before closing another book.

use super::{DocIoHost, save, tabs};
use crate::cell_shift::DraftReceipt;
use crate::doc_session::TabSlot;
use crate::ui_kit;
use eframe::egui;

fn pending(host: &impl DocIoHost, idx: usize) -> Option<u64> {
    let (c, _) = host.io_ref();
    let (uid, collab) = match c.workspace.tabs.get(idx)? {
        TabSlot::Active => (c.doc_uid, &c.doc.collab),
        TabSlot::Parked(d) => (d.core.doc_uid, &d.state.collab),
    };
    (collab.draft_receipt != DraftReceipt::Copied
        && (!collab.cancelled_offline_drafts.is_empty() || collab.cancelled_offline_drafts_dropped > 0))
        .then_some(uid)
}

/// Check the full batch before closing any of its tabs, including clean ones.
pub(super) fn pause_for_any(host: &mut impl DocIoHost, targets: Option<&[u64]>) -> bool {
    let count = host.io_ref().0.workspace.tabs.len();
    let Some(idx) = (0..count).find(|&i| {
        pending(host, i).is_some_and(|uid| targets.is_none_or(|uids| uids.contains(&uid)))
    }) else {
        return false;
    };
    pause(host, idx)
}

pub(super) fn pause(host: &mut impl DocIoHost, idx: usize) -> bool {
    let Some(uid) = pending(host, idx) else { return false };
    if host.io_ref().0.workspace.tab_close_confirm.is_some() {
        return true;
    }
    save::stop_closing(host, uid);
    host.io_mut().0.workspace.batch_close_queue.clear();
    if activate(host, uid, idx) {
        save::pause_close(host, uid, None);
    }
    true
}

fn activate(host: &mut impl DocIoHost, uid: u64, idx: usize) -> bool {
    if host.io_ref().0.doc_uid != uid {
        // Never submit somebody else's ongoing edit on a background receipt.
        if !host.is_editing() && !host.is_note_editing() {
            tabs::switch_tab(host, idx);
        }
        if host.io_ref().0.doc_uid != uid {
            *host.io_mut().0.status = crate::i18n::pick(
                "请先结束当前编辑，再返回有冲突草稿的工作簿",
                "Finish the current edit before returning to the workbook with conflict drafts.",
            ).into();
            return false;
        }
    }
    let (c, app) = host.io_mut();
    c.workspace.show_start = false;
    *app.backstage = false;
    true
}

pub(super) fn show_if_needed(host: &mut impl DocIoHost, idx: usize, ctx: &egui::Context) -> bool {
    let Some(uid) = pending(host, idx) else { return false };
    if !activate(host, uid, idx) {
        save::stop_closing(host, uid);
        host.io_mut().0.workspace.batch_close_queue.clear();
        return true;
    }
    let tr = crate::i18n::pick;
    let (c, _) = host.io_ref();
    let draft = &c.doc.collab;
    let count = draft.cancelled_offline_drafts.len();
    let title = tabs::tab_title(host, idx);
    let heading = if crate::i18n::is_en() {
        format!("{title} · {count} uncopied conflict drafts")
    } else {
        format!("「{title}」有 {count} 条冲突草稿尚未复制")
    };
    let confirm = draft.draft_receipt == DraftReceipt::ConfirmClear;
    let detail = match draft.draft_receipt {
        DraftReceipt::CopyFailed => tr(
            "剪贴板不可用，草稿仍在。请重试，或返回工作簿。",
            "Clipboard unavailable. Your drafts are intact. Retry or return to the workbook.",
        ),
        DraftReceipt::ConfirmClear => tr(
            "清空后无法撤销。是否放弃这份工作簿中的冲突草稿？",
            "Clearing conflict drafts cannot be undone. Discard this workbook’s drafts?",
        ),
        _ => tr(
            "保存文件不会保存冲突草稿。请先复制并粘贴到其他位置，然后再关闭。",
            "Conflict drafts are not saved in the file. Copy and paste them elsewhere before closing.",
        ),
    };
    let mut open = true;
    let mut copy = false;
    let mut clear = false;
    let mut cancel = false;
    ui_kit::window(ctx, tr("保留冲突草稿", "Keep Conflict Drafts"), 480.)
        .open(&mut open)
        .id_salt(("close_conflict_drafts", uid))
        .resizable(false)
        .show(ctx, |ui| {
            ui_kit::state_banner(ui, ui_kit::StateKind::Warn, &heading, detail);
            ui_kit::footer(ui, |ui| {
                cancel = ui_kit::secondary_button(ui, tr("返回工作簿", "Go back")).clicked();
                let label = if confirm {
                    tr("确认清空", "Confirm clear")
                } else {
                    tr("清空草稿…", "Clear drafts…")
                };
                clear = ui_kit::secondary_button(ui, label).clicked();
                copy = ui_kit::secondary_button(ui, tr("复制并返回", "Copy and return")).clicked();
            });
        });
    if !open || cancel {
        host.io_mut().0.doc.collab.draft_receipt = DraftReceipt::Uncopied;
    } else if copy {
        if !host.copy_cancelled_offline_drafts_to_clipboard() {
            return true;
        }
    } else if clear && confirm {
        host.clear_cancelled_offline_drafts();
    } else {
        if clear {
            host.io_mut().0.doc.collab.draft_receipt = DraftReceipt::ConfirmClear;
        }
        return true;
    }
    save::stop_closing(host, uid);
    host.io_mut().0.workspace.batch_close_queue.clear();
    true
}
