//! A verified newer release owns the frame until restart. Keep already submitted
//! work and save confirmations alive without dispatching normal workbook input.
use std::time::{Duration, Instant};

use eframe::egui;

use crate::{EditState, UpdateUiState, i18n::pick as tr, ui_kit, update};

/// Maximum idle gap between peer update progress events before aborting.
pub(crate) const PEER_TRANSFER_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// Hard absolute total deadline for a single P2P update transfer, preventing a slow-drip
/// peer sending 2% every 58s from trapping the modal for ~49 minutes (M6).
pub(crate) const PEER_TRANSFER_MAX_DURATION: Duration = Duration::from_secs(300);

impl UpdateUiState {
    pub(crate) fn required(&self) -> bool {
        self.installed_ready_version.is_some() || self.available.is_some()
    }

    /// Both source probes and peer offers validate signatures before delivery.
    /// A late check cannot undo a requirement or replace an in-flight install.
    pub(crate) fn offer(&mut self, offer: update::AvailableUpdate, doc: Option<u64>) -> bool {
        let temporary = update::channels::temporary(&offer.source);
        let current_temporary = self.available.as_ref()
            .is_some_and(|a| update::channels::temporary(&a.source));
        if self.installed_ready_version.is_some()
            || (self.downloading && (!current_temporary || temporary))
            || !offer.can_auto_install()
            || !update::is_newer(&offer.manifest.version, update::VERSION)
        {
            return false;
        }
        if !update::channels::valid_for_source(&offer) {
            return false;
        }
        let version = &offer.manifest.version;
        if let Some(floor) = &self.channels.durable
            && update::is_newer(&floor.version, version)
        {
            return false;
        }
        // Keep the signed corporate requirement separate from the displayed
        // download. A higher peer version must not raise the persisted floor,
        // even when the two announcements arrive in the opposite order.
        if !temporary {
            if self.channels.durable.as_ref().is_none_or(|old| update::is_newer(version, &old.version)) {
                update::remember_required_manifest(&offer.manifest);
                self.channels.durable = Some(offer.manifest.clone());
                self.channels.room = None;
            }
            if let Some(owner) = doc
                && matches!(offer.source, update::UpdateSource::CollabPeer { .. })
            {
                self.channels.room = Some((offer.clone(), owner));
            }
        }
        // Record late requirements without redirecting an active transfer.
        if self.downloading {
            return false;
        }
        if let Some(current) = &self.available {
            let same = current.manifest.version == *version;
            let prefer_server = update::channels::preferable(&offer, current)
                || (doc.is_none() && self.peer_doc_uid.is_some())
                || matches!(current.source, update::UpdateSource::PendingSource);
            let replacing_failed = current_temporary && self.error.is_some() && !temporary;
            if !replacing_failed && !update::is_newer(version, &current.manifest.version)
                && !(same && (prefer_server || self.error.is_some()))
            {
                return false;
            }
        }
        self.channels.download_failed = false;
        self.available = Some(offer);
        self.peer_doc_uid = doc;
        self.installing = false;
        self.error = None;
        self.dialog_open = true;
        true
    }

    pub(crate) fn restore_required_update(&mut self) {
        if !self.required()
            && let Some(manifest) = update::required_manifest()
        {
            self.channels.durable = Some(manifest.clone());
            self.available = Some(update::AvailableUpdate {
                manifest,
                source: update::UpdateSource::PendingSource,
            });
            self.dialog_open = true;
        }
    }

    pub(crate) fn probe_preferences(
        &self,
        manual: bool,
        now: Instant,
    ) -> (Option<String>, Option<update::UpdateSource>) {
        use update::UpdateSource;
        let current = self.available.as_ref();
        let floor = match current {
            Some(a) if self.error.is_some() && update::channels::temporary(&a.source) => {
                self.channels.durable.as_ref().map(|m| m.version.clone())
            }
            _ => current.map(|a| a.manifest.version.clone()),
        };
        // A manual check from the pending screen is the only way to retry a
        // recovered transient source. Automatic checks still respect backoff.
        let avoid = match current.map(|a| &a.source) {
            Some(UpdateSource::PendingSource) if manual => None,
            Some(UpdateSource::CollabPeer { .. }) => self.channels.failed_source(now),
            Some(source) if manual && self.error.is_some() => Some(source),
            _ => self.channels.failed_source(now),
        };
        (floor, avoid.cloned())
    }

    pub(crate) fn can_retry_later(&self) -> bool {
        self.channels.durable.is_none() && self.channels.download_failed
            && self.error.is_some() && !self.downloading && !self.installing
            && !self.checking && self.installed_ready_version.is_none()
            && self.available.as_ref().is_some_and(|a| update::channels::temporary(&a.source))
    }

    pub(crate) fn retry_unreachable_source_later(&mut self, now: Instant) {
        if self.can_retry_later() {
            self.channels.mute_until_retry(now);
            let retry = now + Duration::from_secs(300);
            self.next_check = Some(self.next_check.map_or(retry, |next| next.min(retry)));
            self.available = None;
            self.dialog_open = false;
            self.error = None;
            self.peer_doc_uid = None;
        }
    }

    pub(crate) fn receiving_from(&self, doc: u64, attempt: u64) -> bool {
        self.downloading
            && self.peer_transfer.is_some_and(|(id, _)| id == attempt)
            && self.peer_doc_uid == Some(doc)
    }

    pub(crate) fn note_peer_progress(
        &mut self,
        doc: u64,
        attempt: u64,
        received: u64,
        total: u64,
        now: Instant,
    ) -> bool {
        if !self.receiving_from(doc, attempt) {
            return false;
        }
        let prev_last = self.peer_transfer.map(|(_, t)| t).unwrap_or(now);
        if !self
            .peer_transfer_started
            .is_some_and(|(id, _)| id == attempt)
        {
            self.peer_transfer_started = Some((attempt, prev_last.min(now)));
        }
        self.peer_transfer = Some((attempt, now));
        self.progress = Some((received, total));
        true
    }

    pub(crate) fn can_cancel_download(&self) -> bool {
        self.downloading && self.installed_ready_version.is_none() && !self.installing
            && self.download_attempt.as_ref().is_none_or(update::DownloadAttempt::pending)
    }

    /// Cancels a room transfer or an independent download so the user is never trapped
    /// waiting for a 60s timeout (H18). Returns `(cancelled_peer_attempt, was_http_or_shared)`.
    pub(crate) fn cancel_download(
        &mut self,
        switch_source: bool,
    ) -> (Option<(u64, Option<u64>)>, bool) {
        if !self.can_cancel_download()
            || self.download_attempt.as_ref().is_some_and(|attempt| !attempt.try_cancel())
        {
            return (None, false);
        }
        self.download_attempt = None;
        let cancelled_peer = self
            .peer_transfer
            .take()
            .map(|(attempt, _)| (attempt, self.peer_doc_uid));
        let was_http_or_shared = cancelled_peer.is_none();
        self.downloading = false;
        self.installing = false;
        self.peer_transfer_started = None;
        self.progress = None;
        self.rx = None;
        self.checking = false;
        self.channels.download_failed = false;
        if switch_source {
            self.restore_durable_source();
        }
        self.error = Some(if switch_source {
            "已取消当前下载，正在检查其他更新源…".into()
        } else {
            "已取消更新下载，请重试或重新检查更新源。".into()
        });
        self.dialog_open = self.required();
        (cancelled_peer, was_http_or_shared)
    }

    fn restore_durable_source(&mut self) {
        if let Some(current) = &self.available
            && update::channels::temporary(&current.source)
        {
            let now = Instant::now();
            self.channels.last_failed = Some((current.source.clone(), now));
            if let Some((room, owner)) = &self.channels.room {
                self.available = Some(room.clone());
                self.peer_doc_uid = Some(*owner);
            } else if let Some(floor) = &self.channels.durable {
                self.available = Some(update::AvailableUpdate {
                    manifest: floor.clone(),
                    source: update::UpdateSource::PendingSource,
                });
                self.peer_doc_uid = None;
                self.next_check = Some(now);
            }
        }
    }

    pub(crate) fn fail_download(&mut self, error: String) {
        self.download_attempt = None;
        self.downloading = false;
        self.installing = false;
        self.peer_transfer = None;
        self.peer_transfer_started = None;
        self.progress = None;
        self.channels.download_failed = true;
        self.restore_durable_source();
        self.error = Some(error);
        self.dialog_open = self.required();
    }

    pub(crate) fn check_peer_timeout(&mut self, now: Instant) -> Option<u64> {
        let (attempt, last) = self.peer_transfer?;
        let started = match self.peer_transfer_started {
            Some((id, s)) if id == attempt => s,
            _ => {
                self.peer_transfer_started = Some((attempt, last));
                last
            }
        };
        if now.saturating_duration_since(started) >= PEER_TRANSFER_MAX_DURATION {
            self.fail_download("协作成员传输总耗时超时，请重试或重新检查更新源。".into());
            return Some(attempt);
        }
        if now.saturating_duration_since(last) >= PEER_TRANSFER_IDLE_TIMEOUT {
            self.fail_download("协作成员传输超时，请重试或重新检查更新源。".into());
            return Some(attempt);
        }
        None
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
        self.peer_transfer_started = None;
        self.installing = true;
        true
    }
}

/// Match the close workflow's timeout without clearing the workbook's dirty state.
pub(crate) fn expire_unconfirmed_saves(
    active_uid: u64,
    active: &mut crate::doc_session::DocCollabState,
    active_load: &mut crate::doc_session::DocLoadState,
    tabs: &mut [crate::TabSlot],
    status: &mut String,
) {
    for tab in tabs {
        let (uid, collab, load) = match tab {
            crate::TabSlot::Active => (active_uid, &mut *active, &mut *active_load),
            crate::TabSlot::Parked(d) => (d.core.doc_uid, &mut d.state.collab, &mut d.state.load),
        };
        if collab
            .delegated_save_pending
            .is_some_and(|(owner, t)| owner == uid && t.elapsed() >= Duration::from_secs(8))
        {
            collab.delegated_save_pending = None;
            let detail = tr(
                "尚未收到共享原件的保存回执。请重试或另存为副本。",
                "No save confirmation for the shared original yet. Retry or save a copy.",
            )
            .to_string();
            load.push_notice(crate::doc_io::save::unconfirmed_original_notice(uid, detail.clone()));
            if uid == active_uid {
                *status = detail;
            }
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

pub(crate) fn finish_edit(
    ctx: &egui::Context,
    edit: &mut EditState,
    style: &sheetcore::style::CellStyle,
    status: &str,
) -> EditDecision {
    let mut decision = EditDecision::Wait;
    // An Area's sizing pass disables its controls. Finish the focused
    // editor in the active panel before transferring the draft to the modal.
    // The same id preserves selections, undo and the IME preedit range.
    let original = crate::edit_input::editor_id(edit.spot);
    let handoff = ctx.memory(|m| m.has_focus(original))
        || (edit.ime_composing && ctx.memory(|m| m.focused().is_none()));
    egui::CentralPanel::default().show(ctx, |ui| {
        if handoff {
            crate::ensure_editor_focus_locked(ctx, original);
            ui_kit::EditField::keep_focus_on_press(ctx, original);
            edit.guard_ime_keys(ctx);
            ui.vertical_centered(|ui| {
                ui.set_max_width(456.0);
                ui.label(tr("更新前请先完成输入", "Finish your input before updating"));
                let multiline = edit.buf.contains('\n');
                let mut buf = crate::rich_edit::RunBuffer::with_typing(
                    &mut edit.buf, &edit.rich, style, &mut edit.typing_style, &mut edit.rich_format_changed,
                );
                ui_kit::EditField::new(original)
                    .multiline(multiline)
                    .show(ui, &mut buf, |te| te.desired_width(f32::INFINITY));
                if edit.ime_composing
                    && ui_kit::secondary_button(ui, tr("放弃本次输入", "Discard input")).clicked()
                {
                    decision = EditDecision::Discard;
                }
            });
        }
    });
    if handoff {
        if !edit.ime_composing {
            ctx.memory_mut(|m| m.surrender_focus(original));
            ui_kit::reset_text_edit_ime_state(ctx, original);
            ctx.request_discard("update_finish_editor_input");
            ctx.request_repaint();
            if edit.preedit_only {
                decision = EditDecision::Discard;
            }
        }
        return decision;
    }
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
        let composing = edit.guard_ime_keys(ctx);
        let id = ui.make_persistent_id("update_cell_input");
        ui_kit::EditField::keep_focus_on_press(ctx, id);
        let mut buf = crate::rich_edit::RunBuffer::with_typing(
            &mut edit.buf, &edit.rich, style, &mut edit.typing_style, &mut edit.rich_format_changed,
        );
        ui_kit::singleline_edit_with_id(ui, id, &mut buf, |te| te.desired_width(f32::INFINITY));
        ui.label(status);
        ui_kit::footer(ui, |ui| {
            if ui_kit::secondary_button(ui, tr("放弃本次输入", "Discard input")).clicked() {
                decision = EditDecision::Discard;
            } else if ui.add_enabled_ui(!composing, |ui| {
                ui_kit::compact_primary_button(ui, tr("确认输入", "Confirm input"))
            }).inner.clicked() {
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
