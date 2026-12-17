//! A verified newer release owns the frame until restart. Keep already submitted
//! work and save confirmations alive without dispatching normal workbook input.
use std::time::{Duration, Instant};

use eframe::egui;

use crate::{EditState, UpdateUiState, i18n::pick as tr, ui_kit, update};

impl UpdateUiState {
    pub(crate) fn required(&self) -> bool {
        self.installed_ready_version.is_some() || self.available.is_some()
    }

    /// Both source probes and peer offers validate signatures before delivery.
    /// A late check cannot undo a requirement or replace an in-flight install.
    pub(crate) fn offer(&mut self, offer: update::AvailableUpdate, doc: Option<u64>) -> bool {
        if self.downloading
            || self.installed_ready_version.is_some()
            || !offer.can_auto_install()
            || !update::is_newer(&offer.manifest.version, update::VERSION)
        {
            return false;
        }
        if let Some(current) = &self.available {
            let same = current.manifest.version == offer.manifest.version;
            let prefer_server = (doc.is_none() && self.peer_doc_uid.is_some())
                || matches!(current.source, update::UpdateSource::PendingSource);
            if !update::is_newer(&offer.manifest.version, &current.manifest.version)
                && !(same && (prefer_server || self.error.is_some()))
            {
                return false;
            }
        }
        if !update::verify_manifest_sig(&offer.manifest) {
            return false;
        }
        update::remember_required_manifest(&offer.manifest);
        self.available = Some(offer);
        self.peer_doc_uid = doc;
        self.error = None;
        self.dialog_open = true;
        true
    }

    pub(crate) fn restore_required_update(&mut self) {
        if !self.required()
            && let Some(manifest) = update::required_manifest()
        {
            self.available = Some(update::AvailableUpdate {
                manifest,
                source: update::UpdateSource::PendingSource,
            });
            self.dialog_open = true;
        }
    }

    pub(crate) fn receiving_from(&self, doc: u64, attempt: u64) -> bool {
        self.downloading
            && self.peer_transfer.is_some_and(|(id, _)| id == attempt)
            && self.peer_doc_uid == Some(doc)
    }

    pub(crate) fn fail_download(&mut self, error: String) {
        self.downloading = false;
        self.peer_transfer = None;
        self.progress = None;
        self.error = Some(error);
        self.dialog_open = self.required();
    }

    pub(crate) fn check_peer_timeout(&mut self, now: Instant) -> Option<u64> {
        let (attempt, last) = self.peer_transfer?;
        if now.saturating_duration_since(last) < Duration::from_secs(60) {
            return None;
        }
        self.fail_download("协作成员传输超时，请重试或重新检查更新源。".into());
        Some(attempt)
    }

    pub(crate) fn begin_peer_install(&mut self, doc: u64, attempt: u64, version: &str) -> bool {
        if !self.receiving_from(doc, attempt)
            || !self
                .available
                .as_ref()
                .is_some_and(|a| a.manifest.version == version)
        {
            return false;
        }
        // Only the installation worker can complete this attempt from now on.
        self.peer_transfer = None;
        true
    }
}

/// Match the close workflow's timeout without clearing the workbook's dirty state.
pub(crate) fn expire_unconfirmed_saves(
    active_uid: u64,
    active: &mut crate::doc_session::DocCollabState,
    tabs: &mut [crate::TabSlot],
    status: &mut String,
) {
    for tab in tabs {
        let (uid, collab) = match tab {
            crate::TabSlot::Active => (active_uid, &mut *active),
            crate::TabSlot::Parked(d) => (d.core.doc_uid, &mut d.state.collab),
        };
        if collab
            .delegated_save_pending
            .is_some_and(|(owner, t)| owner == uid && t.elapsed() >= Duration::from_secs(8))
        {
            collab.delegated_save_pending = None;
            *status = tr(
                "主持人尚未确认保存。请重试或另存为副本。",
                "The host did not confirm the save. Retry or save a copy.",
            )
            .into();
        }
    }
}

pub(crate) fn show_draft_prompt(ctx: &egui::Context, id: egui::ViewportId) {
    ui_kit::window(
        ctx,
        tr("更新前确认编辑", "Finish editing before updating"),
        440.0,
    )
    .dismissible(false)
    .show(ctx, |ui| {
        ui.label(tr(
            "请在独立窗口确认或取消当前单元格的编辑。",
            "Confirm or cancel the current edit in the workbook window.",
        ));
        if ui_kit::secondary_button(ui, tr("前往独立窗口", "Show window")).clicked() {
            ctx.send_viewport_cmd_to(id, egui::ViewportCommand::Focus);
        }
    });
}

pub(crate) fn show_queued_edits(
    ctx: &egui::Context,
    title: &str,
    actions: impl FnOnce(&mut egui::Ui),
) {
    ui_kit::window(ctx, tr("更新前处理协作编辑", "Pending shared edits"), 440.0)
        .dismissible(false)
        .show(ctx, |ui| {
            ui.label(title);
            ui.label(tr(
                "正在等待主持人确认编辑。",
                "Waiting for the host to confirm edits.",
            ));
            actions(ui);
        });
}

pub(crate) enum EditDecision {
    Wait,
    Confirm,
    Discard,
}

pub(crate) fn finish_edit(ctx: &egui::Context, edit: &mut EditState, status: &str) -> EditDecision {
    let mut decision = EditDecision::Wait;
    ui_kit::window(
        ctx,
        tr("更新前确认编辑", "Finish editing before updating"),
        456.0,
    )
    .dismissible(false)
    .show(ctx, |ui| {
        ui.label(tr(
            "发现新版。请先确认当前单元格的内容，或放弃这次输入。",
            "Update required. Confirm or discard the current cell input.",
        ));
        edit.guard_ime_keys(ctx);
        ui_kit::singleline_edit(ui, &mut edit.buf, |te| te.desired_width(f32::INFINITY));
        ui.label(status);
        ui_kit::footer(ui, |ui| {
            if ui_kit::secondary_button(ui, tr("放弃本次输入", "Discard input")).clicked() {
                decision = EditDecision::Discard;
            } else if ui_kit::compact_primary_button(ui, tr("确认输入", "Confirm input")).clicked()
            {
                decision = EditDecision::Confirm;
            }
        });
    });
    decision
}

pub(crate) fn needs_active_tab(
    tasks: &crate::document_tasks::DocumentTasks,
    doc: &crate::doc_session::DocState,
) -> bool {
    tasks.reorder.is_some()
        || tasks.save_after_recalc
        || tasks.import_wb_rx.is_some()
        || doc.calc.bg_goal_seek_rx.is_some()
        || doc.calc.bg_consolidate_rx.is_some()
}

#[cfg(all(test, windows))]
#[path = "mandatory_update_tests.rs"]
mod tests;
