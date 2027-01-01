use crate::*;

#[cfg(test)]
#[test]
fn asynchronous_encrypted_restore_keeps_source_until_the_new_tab_is_ready() {
    let _env = crate::test_env::TestEnv::new("async-recovery-tab");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let mut wb = Workbook::new_blank();
    wb.encryption = Some(sheetcore::crypto::EncryptionSettings {
        password: "recovery password".into(),
        spin: 1000,
    });
    wb.sheets[0].set(
        2,
        4,
        sheetcore::Cell {
            value: sheetcore::Value::Number(199.0),
            formula: None,
        },
    );
    let mut entry = recovery::build_entry(61, "draft", None, false);
    entry.pid = 0;
    entry.token = recovery::make_token(0, 61);
    recovery::write_recovery_snapshot(&entry, &wb).unwrap();
    app.app.recovery_orphans = recovery::scan_orphaned_entries();
    for password in [
        None,
        Some("wrong".to_string()),
        Some("recovery password".to_string()),
    ] {
        let success = password.as_deref() == Some("recovery password");
        app.app.recovery_open =
            Some(PendingRestore::start(entry.clone(), password, ctx.clone()).unwrap());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while app.app.recovery_open.is_some() && std::time::Instant::now() < deadline {
            app.tick_recovery(&ctx);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(app.app.recovery_open.is_none());
        if !success {
            assert!(entry.snapshot_path().exists() && app.app.recovery_pw.is_some());
        }
    }
    assert!(app.app.recovery_orphans.is_empty() && !entry.snapshot_path().exists());
    assert!(app.wb.dirty && app.wb.path.is_none());
    assert_eq!(
        app.wb.sheets[0].value(2, 4),
        sheetcore::Value::Number(199.0)
    );
    assert!(
        recovery::build_entry(app.doc_uid, "draft", None, false)
            .snapshot_path()
            .exists()
    );
}

#[cfg(test)]
#[test]
fn backup_center_untitled_restore_marks_dirty_bumps_gen_and_recalcs_and_crash_pw_reopens_center() {
    let _env = crate::test_env::TestEnv::new("bc-untitled-restore-and-crash-pw");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.open_in_new_tab(PathBuf::new());

    // Build an untitled workbook v1 with formula =A1*2 (cached 0 -> must recalc to 20).
    let mut restored_book = Workbook::new_blank();
    restored_book.sheets[0].set(
        0,
        0,
        sheetcore::Cell {
            value: sheetcore::Value::Number(10.0),
            formula: None,
        },
    );
    restored_book.sheets[0].set(
        0,
        1,
        sheetcore::Cell {
            value: sheetcore::Value::Number(0.0),
            formula: Some("=A1*2".into()),
        },
    );
    let version = app.backup_restore_version();
    let gen_before = app.doc_gen;
    let vault = sheetcore::backup::vault::Vault::open(_env.path("test-restore")).unwrap();
    let pre = vault.capture_workbook(&app.wb, sheetcore::backup::vault::CaptureWorkbookRequest {
        doc_key: sheetcore::backup::vault::DocKey::Untitled("fixture".into()),
        title: "保留原件".into(),
        original_path: None,
        ext: Some("xlsx".into()),
        trigger: sheetcore::backup::vault::BackupTrigger::PreRestore,
        note: String::new(),
    }).unwrap();
    app.apply_backup_host_effects(
        &ctx,
        vec![crate::backup_center::BackupHostEffect::RestoreReplaceInMemory {
            version,
            book: Box::new(restored_book),
            pre_restore_snap_id: pre.meta().snap_id.clone(),
            hold: vault.hold_verified_snapshot(pre.meta()).unwrap(),
        }],
    );
    assert!(app.wb.dirty, "untitled restore must mark workbook dirty so closing prompts save");
    assert!(app.doc_gen > gen_before, "untitled restore must increment doc_gen");
    assert!(app.doc.calc.deps_built, "untitled restore must keep deps_built true");
    assert_eq!(
        app.wb.sheets[0].value(0, 1),
        sheetcore::Value::Number(20.0),
        "untitled restore must recalculate formulas"
    );

    // Wrong password on crash recovery started from Backup Center must reopen Backup Center (not legacy Recovery sidebar).
    let mut enc_wb = Workbook::new_blank();
    enc_wb.encryption = Some(sheetcore::crypto::EncryptionSettings {
        password: "secret".into(),
        spin: 1000,
    });
    let mut entry = recovery::build_entry(62, "enc-draft", None, false);
    entry.pid = 0;
    entry.token = recovery::make_token(0, 62);
    recovery::write_recovery_snapshot(&entry, &enc_wb).unwrap();
    app.app.recovery_orphans = recovery::scan_orphaned_entries();
    app.apply_backup_host_effects(
        &ctx,
        vec![crate::backup_center::BackupHostEffect::RecoverCrashDraft {
            token: entry.token.clone(),
            password: Some("wrong".into()),
        }],
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while app.app.recovery_open.is_some() && std::time::Instant::now() < deadline {
        app.tick_recovery(&ctx);
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(
        app.app.backup_center.open,
        "wrong password must reopen Backup Center"
    );
    assert_eq!(
        app.app.backup_center.ui_state.active_tab,
        crate::backup_center::types::BackupCenterTab::CrashRecovery
    );
    assert!(
        !app.is_non_ai_sidebar_open(crate::app_state::RightSidebarSlot::Recovery),
        "must not pop open duplicate legacy Recovery sidebar"
    );
    recovery::remove_entry(&entry);
}

#[cfg(test)]
#[test]
fn recovery_saves_newer_active_and_parked_edits_while_document_save_is_pending() {
    use std::time::{Duration, Instant};
    use sheetcore::{Cell, Value};

    fn wait_until(mut ready: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !ready() {
            assert!(Instant::now() < deadline, "background save did not finish");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    let env = crate::test_env::TestEnv::new("inflight-save-draft");
    let ctx = egui::Context::default();
    for (name, park, fail) in [("active", false, false), ("parked", true, false), ("failure", false, true)] {
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.open_in_new_tab(PathBuf::new());
        app.app.prefs.autorecover = true;
        app.app.prefs.autorecover_secs = 10;
        let target = env.path(&format!("{name}.xlsx"));
        let tab = app.workspace.active_tab;
        let uid = app.doc_uid;
        let entry = recovery::build_entry(uid, name, None, false);
        let edit = |app: &mut SheetApp, value| {
            app.wb.sheets[0].set(0, 0, Cell { value: Value::Number(value), formula: None });
            app.wb.dirty = true;
            app.doc_gen += 1;
        };
        edit(&mut app, 1.);
        let (resume, gate) = std::sync::mpsc::channel();
        app.tasks.start_save_checked(&mut app.wb, target.clone(), None, Some(app.doc_gen), None, move |_| {
            gate.recv_timeout(Duration::from_secs(30)).unwrap();
            fail.then(|| "test save failure".into())
        });
        app.app.recovery_last_tick = Instant::now() - Duration::from_secs(11);
        app.tick_recovery(&ctx);
        assert!(app.app.recovery_worker.is_none(), "no changes since save dispatch");
        if !fail {
            edit(&mut app, 2.);
            let generation = app.doc_gen;
            if park {
                app.open_in_new_tab(PathBuf::new());
            }
            wait_until(|| {
                app.tick_recovery(&ctx);
                app.app.recovery_saved_gen.get(&uid) == Some(&generation)
            });
            assert_eq!(sheetcore::xlsx::load(&entry.snapshot_path()).unwrap().sheet(0).value(0, 0), Value::Number(2.));
        }
        resume.send(()).unwrap();
        wait_until(|| {
            app.poll_save();
            if park {
                matches!(&app.workspace.tabs[tab], TabSlot::Parked(doc) if doc.core.tasks.saving.is_none())
            } else {
                app.tasks.saving.is_none()
            }
        });
        if park {
            app.switch_tab(tab);
        }
        assert!(app.wb.dirty);
        if fail {
            assert!(!target.exists());
            wait_until(|| {
                app.tick_recovery(&ctx);
                app.app.recovery_saved_gen.get(&uid) == Some(&app.doc_gen)
            });
            assert_eq!(sheetcore::xlsx::load(&entry.snapshot_path()).unwrap().sheet(0).value(0, 0), Value::Number(1.));
        } else {
            assert_eq!(sheetcore::xlsx::load(&target).unwrap().sheet(0).value(0, 0), Value::Number(1.));
            assert_eq!(app.app.recovery_saved_gen.get(&uid), Some(&app.doc_gen));
            assert!(entry.snapshot_path().exists(), "earlier save retired newer edits");
        }
        app.tasks.start_save(&mut app.wb, target.clone());
        wait_until(|| {
            app.poll_save();
            app.tasks.saving.is_none() && !entry.snapshot_path().exists()
        });
        assert!(!app.wb.dirty);
        assert_eq!(sheetcore::xlsx::load(&target).unwrap().sheet(0).value(0, 0),
            Value::Number(if fail { 1. } else { 2. }));
    }
}

pub(crate) struct PendingRestore {
    entry: recovery::RecoveryEntry,
    uid: u64,
    rx: std::sync::mpsc::Receiver<anyhow::Result<RestoreOutcome>>,
}

enum RestoreOutcome {
    Password(String),
    Ready(Workbook, super::ObservedIndex),
}

impl PendingRestore {
    pub(crate) fn start(
        entry: recovery::RecoveryEntry,
        password: Option<String>,
        ctx: egui::Context,
    ) -> std::io::Result<Self> {
        let (tx, rx) = std::sync::mpsc::channel();
        let uid = next_doc_uid();
        let source = entry.clone();
        std::thread::Builder::new()
            .name("cellan-restore".into())
            .spawn(move || {
                let result = Self::load(&source, uid, password.as_deref());
                let _ = tx.send(result);
                ctx.request_repaint();
            })?;
        Ok(Self { entry, uid, rx })
    }

    fn load(
        entry: &recovery::RecoveryEntry,
        uid: u64,
        password: Option<&str>,
    ) -> anyhow::Result<RestoreOutcome> {
        let path = entry.snapshot_path();
        let index = super::ObservedIndex::for_entry(entry)?;
        let mut wb = match super::load_with_index(entry, password, Some(&index))? {
            super::LoadRecoveryOutcome::Password(reason) => {
                return Ok(RestoreOutcome::Password(reason));
            }
            super::LoadRecoveryOutcome::Ready(wb) => wb,
        };
        if wb.visible_active_sheet().is_none() {
            anyhow::bail!(crate::i18n::pick("恢复副本没有可见工作表", "The recovery copy has no visible worksheets"));
        }
        sheetcore::xlsx::detach_as_base_package(&mut wb, &path)?;
        super::publish_observed(entry, &index, std::process::id(), uid)?;
        wb.dirty = true;
        Ok(RestoreOutcome::Ready(wb, index))
    }
}

fn is_live_collab_guest_synced_base(
    doc_uid: u64,
    wb: &Workbook,
    net: Option<&net::Net>,
    collab: &crate::doc_session::DocCollabState,
) -> bool {
    let live_guest = crate::collab_session::is_doc_delegated_collab_client(
        doc_uid,
        wb.path.as_ref(),
        net,
        collab,
    ) || (net.is_some_and(|n| !n.hosting && n.is_live())
        && !collab.room_lost
        && collab.joined_doc);
    if !live_guest {
        return false;
    }
    let Some(net) = net else {
        return false;
    };
    net.is_live()
        && !collab.in_snapshot
        && !net.has_unconfirmed_guest_edits()
        && collab.outbox.is_empty()
        && collab.rejoin_outbox.is_none()
        && collab.rejoin_style_outbox.is_empty()
        && collab.rejoin_merge_outbox.is_empty()
        && collab.rejoin_pivot_outbox.is_empty()
        && collab.shift_intro.pending_pivot_sync.is_empty()
}

/// Fast O(sheets) per-frame check (zero allocations, zero digest hashing) for whether a live
/// collaboration Guest's state is already synced with the Host so AutoRecover skips it.
fn is_synced_collab_guest_fast(
    doc_uid: u64,
    doc_gen: u64,
    wb: &Workbook,
    net: Option<&net::Net>,
    collab: &crate::doc_session::DocCollabState,
) -> bool {
    if !is_live_collab_guest_synced_base(doc_uid, wb, net, collab) {
        return false;
    }
    if !crate::collab_session::doc_only_shared_cell_edits(doc_uid, doc_gen, wb, collab) {
        return false;
    }
    if wb.names_dirty
        || wb.protection_dirty
        || wb.file_sharing_dirty
        || !wb.chart_edits.is_empty()
        || !wb.pivots.is_empty()
        || !wb.pivots_removed_parts.is_empty()
        || !wb.pivot_calc_fields.is_empty()
        || !wb.pivot_shifts.is_empty()
        || wb.links_removed
        || wb.links.iter().any(|l| l.refreshed)
        || wb.encryption.as_ref().map(|e| (&e.password, e.spin))
            != wb.source_encryption.as_ref().map(|e| (&e.password, e.spin))
    {
        return false;
    }
    wb.sheets.iter().all(|sh| {
        !sh.layout_dirty
            && !sh.tables_dirty
            && !sh.filter_dirty
            && !sh.dv_dirty
            && !sh.cf_dirty
            && !sh.notes_dirty
            && !sh.rich_dirty
            && !sh.hyperlinks_dirty
            && !sh.row_styles_dirty
            && !sh.col_styles_dirty
            && !sh.freeze_dirty
            && !sh.page_dirty
            && !sh.ignored_errors_dirty
            && !sh.charts_dirty
            && !sh.sparklines_dirty
            && !sh.pictures_dirty
            && !sh.textboxes_dirty
            && !sh.foreign_anchors_dirty
            && !sh.hidden_dirty
            && !sh.tab_color_dirty
            && !sh.protect_dirty
            && !sh.protected_ranges_dirty
            && !sh.scenarios_dirty
            && !sh.view_dirty
            && !sh.outline_pr_dirty
    })
}

/// Full coverage check (only invoked after the recovery interval elapses, right before
/// cloning) so synced collaboration Guests with metadata/pivot edits also skip local snapshots.
fn is_synced_collab_guest_full(
    doc_uid: u64,
    doc_gen: u64,
    wb: &Workbook,
    net: Option<&net::Net>,
    collab: &crate::doc_session::DocCollabState,
) -> bool {
    is_live_collab_guest_synced_base(doc_uid, wb, net, collab)
        && crate::collab_session::doc_host_receipt_covers_workbook(doc_uid, doc_gen, wb, collab)
}

/// Short grace window for a live, connected delegated collaboration Guest whose only
/// unconfirmed state is a freshly sent cell/style edit waiting on the Host's LAN `OpAck`.
/// Prevents cloning an entire workbook to local AutoRecover on the 0ms frame while a TCP
/// ack is in flight, while immediately falling back to AutoRecover if the Host stalls
/// (`>= LIVE_GUEST_ACK_GRACE` since the first unconfirmed edit, never reset by continuous
/// typing), disconnects (`room_lost`), enters snapshot/rejoin replay, or unshared local edits exist.
fn live_collab_guest_ack_grace_wait(
    doc_uid: u64,
    doc_gen: u64,
    wb: &Workbook,
    tasks: &mut crate::document_tasks::DocumentTasks,
    net: Option<&net::Net>,
    collab: &crate::doc_session::DocCollabState,
) -> Option<std::time::Duration> {
    const LIVE_GUEST_ACK_GRACE: std::time::Duration = std::time::Duration::from_secs(5);
    if collab.room_lost
        || collab.in_snapshot
        || !crate::collab_session::is_doc_delegated_collab_client(
            doc_uid,
            wb.path.as_ref(),
            net,
            collab,
        )
        || !collab.outbox.is_empty()
        || collab.rejoin_outbox.is_some()
        || !collab.rejoin_style_outbox.is_empty()
        || !collab.rejoin_merge_outbox.is_empty()
        || !collab.rejoin_pivot_outbox.is_empty()
        || !collab.shift_intro.pending_pivot_sync.is_empty()
        || !net.is_some_and(|n| n.is_live() && n.has_unconfirmed_guest_edits())
        || !crate::collab_session::doc_only_shared_cell_edits(doc_uid, doc_gen, wb, collab)
    {
        return None;
    }
    let first = *tasks
        .guest_unconfirmed_since
        .get_or_insert_with(|| tasks.last_edit.unwrap_or_else(std::time::Instant::now));
    let since = tasks.last_edit.map_or(first, |le| first.min(le));
    let elapsed = since.elapsed();
    (elapsed < LIVE_GUEST_ACK_GRACE).then(|| LIVE_GUEST_ACK_GRACE.saturating_sub(elapsed))
}

/// Returns `Some(remaining_until_backstop)` when a dirty tab with a persisted disk path is
/// actively covered by healthy autosave (so AutoRecover skips redundant full-book `.xlsx`
/// writes while edits are still within the normal autosave window).
///
/// Always returns `None` (keeping AutoRecover 100% active) for:
/// (a) untitled workbooks (`wb.path.is_none()`), incomplete loads, digitally signed or
///     write-reserved workbooks, or non-original-saveable formats (e.g. `.csv`/`.xlsb`/`.ods`),
/// (b) workbooks where live autosave (`self.app.autosave` / `shared_autosave`) is disabled,
/// (c) failed/retrying or format-paused autosaves,
/// (d) workbooks that have stayed dirty for `>= tab_interval` without a successful autosave,
/// (e) disconnected or non-hosting collaboration Guests.
fn healthy_autosave_backstop_wait(
    app_autosave: bool,
    doc_uid: u64,
    wb: &Workbook,
    tasks: &mut crate::document_tasks::DocumentTasks,
    net: Option<&net::Net>,
    collab: &crate::doc_session::DocCollabState,
    tab_interval: std::time::Duration,
) -> Option<std::time::Duration> {
    if wb.path.is_none()
        || wb.load_incomplete
        || wb.document_signature_source.is_some()
        || wb.file_sharing.as_ref().is_some_and(|f| f.requires_password())
        || !tasks.can_save_original(wb)
    {
        return None;
    }
    if collab.room_lost
        || net.is_some_and(|n| !n.hosting)
        || crate::collab_session::doc_shared_source_requires_host(
            doc_uid,
            wb.path.as_ref(),
            net,
            tasks,
            collab,
        )
        || crate::collab_session::doc_foreign_host_blocks_direct_save(
            wb.path.as_ref(),
            net,
            tasks,
            collab,
        )
    {
        return None;
    }
    let enabled = match net {
        Some(n) if n.hosting => tasks.shared_autosave.unwrap_or(app_autosave),
        Some(_) => false,
        None => tasks
            .autosave_after_detach
            .unwrap_or_else(|| tasks.shared_autosave.unwrap_or(app_autosave)),
    };
    if !enabled
        || tasks.autosave_retry_at.is_some()
        || tasks.autosave_paused_for_format.is_some()
        || tasks.autosave_paused_for_foreign_host.is_some()
    {
        return None;
    }
    let since = if let Some(ts) = tasks.autosave_dirty_since {
        ts
    } else if tasks.saving.is_some() {
        // An in-flight healthy autosave cleared `autosave_dirty_since` on dispatch; a new dirty
        // wave arriving while that save is actively writing starts its own fresh backstop clock.
        *tasks
            .autosave_dirty_since
            .get_or_insert_with(std::time::Instant::now)
    } else {
        tasks.last_edit?
    };
    let elapsed = since.elapsed();
    (elapsed < tab_interval).then(|| tab_interval.saturating_sub(elapsed))
}

impl SheetApp {
    pub(crate) fn tick_recovery(&mut self, ctx: &egui::Context) {
        self.poll_orphan_scan(ctx);
        self.poll_restore();
        if let Some(worker) = self.app.recovery_worker.as_ref() {
            for res in worker.poll_results() {
                // The panel dispatches at most one job at a time. Discard can
                // invalidate that slot before a newer save of the same uid/gen.
                if res.dispatch != worker.last_dispatch.get() {
                    continue;
                }
                if self.app.recovery_inflight_gen.get(&res.doc_uid).copied() != Some(res.doc_gen) {
                    continue;
                }
                self.app.recovery_inflight_gen.remove(&res.doc_uid);
                // Keep backpressure until this receipt arrives. During rename, doc_gen
                // stays the same, even if the tab was parked or renamed twice.
                let current = if res.doc_uid == self.doc_uid {
                    Some(self.tasks.recovery_name_revision)
                } else {
                    self.workspace.tabs.iter().find_map(|slot| match slot {
                        TabSlot::Parked(d) if d.core.doc_uid == res.doc_uid => {
                            Some(d.core.tasks.recovery_name_revision)
                        }
                        _ => None,
                    })
                };
                if current != Some(res.name_revision) {
                    continue;
                }
                let attempted = Some(std::time::Instant::now());
                if res.doc_uid == self.doc_uid {
                    self.tasks.recovery_last_attempt = attempted;
                } else if let Some(tasks) = self.workspace.tabs.iter_mut().find_map(|slot| match slot {
                    TabSlot::Parked(doc) if doc.core.doc_uid == res.doc_uid => Some(&mut doc.core.tasks),
                    _ => None,
                }) {
                    tasks.recovery_last_attempt = attempted;
                }
                match res.err {
                    None => {
                        self.app.recovery_saved_gen.insert(res.doc_uid, res.doc_gen);
                    }
                    Some(e) => {
                        self.status = crate::i18n::format_ui!("自动恢复草稿未写入，本轮修改仍需保存：{e}", "AutoRecover could not save a draft. Save your changes manually. {e}");
                    }
                }
            }
        }
        let confirming = self.workspace.tab_close_confirm;
        if confirming != Some(self.doc_uid) {
            self.tasks.pending_discard = None;
        }
        if !self.wb.dirty
            || !self
                .net
                .as_ref()
                .is_some_and(|n| n.has_unconfirmed_guest_edits())
        {
            self.tasks.guest_unconfirmed_since = None;
        }
        for tab in &mut self.workspace.tabs {
            let TabSlot::Parked(doc) = tab else { continue };
            if confirming != Some(doc.core.doc_uid) {
                doc.core.tasks.pending_discard = None;
            }
            if !doc.core.wb.dirty
                || !doc
                    .core
                    .net
                    .as_ref()
                    .is_some_and(|n| n.has_unconfirmed_guest_edits())
            {
                doc.core.tasks.guest_unconfirmed_since = None;
            }
        }
        if !self.app.prefs.autorecover || !self.workspace.has_open_workbook {
            return;
        }
        #[cfg(test)]
        if !recovery::recovery_dir().starts_with(crate::test_env::run_root()) {
            return;
        }
        // Bounded in-flight backpressure: the single recovery worker writes one snapshot at a time,
        // so never clone another dirty workbook until the in-flight job completes.
        if !self.app.recovery_inflight_gen.is_empty() {
            return;
        }
        // Dispatching a document save clears dirty on the live workbook. A new
        // dirty generation belongs to subsequent edits, even while that save
        // is still writing the older snapshot or archiving its history.
        let needs_snapshot = |uid, generation, dirty: bool, opening: bool| {
            dirty && !opening
                && self.app.recovery_saved_gen.get(&uid).copied() != Some(generation)
                && !self.app.recovery_inflight_gen.contains_key(&uid)
        };
        #[derive(Clone, Copy)]
        enum RecoveryPick {
            Active,
            Parked(usize),
        }
        struct RecoveryCandidate {
            pick: RecoveryPick,
            uid: u64,
            cells: usize,
            last_attempt: Option<std::time::Instant>,
            never_saved: bool,
            dirty_since: Option<std::time::Instant>,
        }
        let candidate_key = |c: &RecoveryCandidate| {
            (c.last_attempt, !c.never_saved, c.dirty_since.is_none(), c.dirty_since, c.uid)
        };
        // Compute cell volume across ONLY the tabs that actually need a recovery snapshot so a
        // clean 30MB active tab never throttles a small dirty parked tab (and vice versa),
        // while skipping synced live collaboration Guests and tabs actively covered by healthy
        // autosave, selecting at most one oldest-due tab to clone per frame.
        let base_interval =
            std::time::Duration::from_secs(u64::from(self.app.prefs.autorecover_secs.clamp(10, 3600)));
        let app_autosave = self.app.autosave;
        let mut dirty_cells: usize = 0;
        let mut dirty_tab_opening_or_saving = false;
        let mut eligible: Vec<RecoveryCandidate> = Vec::new();
        let mut min_autosave_recheck: Option<std::time::Duration> = None;
        if needs_snapshot(
            self.doc_uid,
            self.doc_gen,
            self.wb.dirty,
            self.tasks.open_rx.is_some() || self.tasks.pending_discard.is_some(),
        ) && !is_synced_collab_guest_fast(
            self.doc_uid,
            self.doc_gen,
            &self.wb,
            self.net.as_ref(),
            &self.doc.collab,
        ) {
            let cells = self.wb.sheets.iter().map(|s| s.len()).sum::<usize>();
            let tab_interval = if cells >= 100_000 {
                base_interval.max(std::time::Duration::from_secs(180))
            } else {
                base_interval
            };
            let defer_wait = healthy_autosave_backstop_wait(
                app_autosave,
                self.doc_uid,
                &self.wb,
                &mut self.tasks,
                self.net.as_ref(),
                &self.doc.collab,
                tab_interval,
            )
            .or_else(|| {
                live_collab_guest_ack_grace_wait(
                    self.doc_uid,
                    self.doc_gen,
                    &self.wb,
                    &mut self.tasks,
                    self.net.as_ref(),
                    &self.doc.collab,
                )
            });
            if let Some(wait) = defer_wait {
                min_autosave_recheck =
                    Some(min_autosave_recheck.map_or(wait, |prev| prev.min(wait)));
            } else {
                dirty_cells = dirty_cells.saturating_add(cells);
                dirty_tab_opening_or_saving |=
                    self.tasks.saving.is_some() || self.tasks.open_rx.is_some();
                eligible.push(RecoveryCandidate {
                    pick: RecoveryPick::Active,
                    uid: self.doc_uid,
                    cells,
                    last_attempt: self.tasks.recovery_last_attempt,
                    never_saved: !self.app.recovery_saved_gen.contains_key(&self.doc_uid),
                    dirty_since: self
                        .tasks
                        .autosave_dirty_since
                        .or(self.tasks.guest_unconfirmed_since)
                        .or(self.tasks.last_edit),
                });
            }
        }
        for (idx, tab) in self.workspace.tabs.iter_mut().enumerate() {
            let TabSlot::Parked(doc) = tab else { continue };
            if needs_snapshot(
                doc.core.doc_uid,
                doc.core.doc_gen,
                doc.core.wb.dirty,
                doc.core.tasks.open_rx.is_some() || doc.core.tasks.pending_discard.is_some(),
            ) && !is_synced_collab_guest_fast(
                doc.core.doc_uid,
                doc.core.doc_gen,
                &doc.core.wb,
                doc.core.net.as_ref(),
                &doc.state.collab,
            ) {
                let cells = doc.core.wb.sheets.iter().map(|s| s.len()).sum::<usize>();
                let tab_interval = if cells >= 100_000 {
                    base_interval.max(std::time::Duration::from_secs(180))
                } else {
                    base_interval
                };
                let defer_wait = healthy_autosave_backstop_wait(
                    app_autosave,
                    doc.core.doc_uid,
                    &doc.core.wb,
                    &mut doc.core.tasks,
                    doc.core.net.as_ref(),
                    &doc.state.collab,
                    tab_interval,
                )
                .or_else(|| {
                    live_collab_guest_ack_grace_wait(
                        doc.core.doc_uid,
                        doc.core.doc_gen,
                        &doc.core.wb,
                        &mut doc.core.tasks,
                        doc.core.net.as_ref(),
                        &doc.state.collab,
                    )
                });
                if let Some(wait) = defer_wait {
                    min_autosave_recheck =
                        Some(min_autosave_recheck.map_or(wait, |prev| prev.min(wait)));
                } else {
                    dirty_cells = dirty_cells.saturating_add(cells);
                    dirty_tab_opening_or_saving |=
                        doc.core.tasks.saving.is_some() || doc.core.tasks.open_rx.is_some();
                    eligible.push(RecoveryCandidate {
                        pick: RecoveryPick::Parked(idx),
                        uid: doc.core.doc_uid,
                        cells,
                        last_attempt: doc.core.tasks.recovery_last_attempt,
                        never_saved: !self.app.recovery_saved_gen.contains_key(&doc.core.doc_uid),
                        dirty_since: doc
                            .core
                            .tasks
                            .autosave_dirty_since
                            .or(doc.core.tasks.guest_unconfirmed_since)
                            .or(doc.core.tasks.last_edit),
                    });
                }
            }
        }
        if eligible.is_empty() {
            if let Some(wait) = min_autosave_recheck {
                ctx.request_repaint_after(wait.min(std::time::Duration::from_secs(60)));
            }
            return;
        }
        let interval = if dirty_cells >= 100_000 {
            // Large workbooks (e.g. 30MB / 100k+ cells) take multiple seconds to zip and clone
            // heavily; enforce a sensible 3-minute floor so AutoRecover never causes 1-minute stalls.
            base_interval.max(std::time::Duration::from_secs(180))
        } else {
            base_interval
        };
        let elapsed = self.app.recovery_last_tick.elapsed();
        let remaining = interval.saturating_sub(elapsed);
        if !remaining.is_zero() {
            ctx.request_repaint_after(remaining);
            return;
        }
        // Defer AutoRecover snapshots while the user is actively typing, dragging, or running a
        // background recalc (and for large workbooks, while a manual save or open is already active)
        // so `Workbook::clone()` + ZIP serialization never contends with interactive frames.
        // Cap normal deferral at `interval + 60s`, with a bounded 30s typing grace ceiling so a
        // mid-keystroke frame at the `max_defer` boundary isn't hit by a synchronous `wb.clone()`.
        let max_defer = interval.saturating_add(std::time::Duration::from_secs(60));
        let hard_max_defer = max_defer.saturating_add(std::time::Duration::from_secs(30));
        let typing_active = self.editing.is_some()
            || self.dialogs.note.note_edit.is_some()
            || ctx.wants_keyboard_input()
            || self
                .app.last_typing_input
                .is_some_and(|t| t.elapsed() < std::time::Duration::from_millis(1500));
        let user_busy = typing_active
            || self
                .app.last_typing_input
                .is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(3))
            || self
                .tasks
                .last_edit
                .is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(3))
            || self.doc.calc.bg_recalc_rx.is_some()
            || ctx.input(|i| i.pointer.any_down())
            || self.interaction.col_drag.is_some()
            || self.interaction.row_drag.is_some()
            || self.interaction.fill_drag.is_some()
            || self.interaction.chart_drag.is_some()
            || self.interaction.pic_drag.is_some()
            || (dirty_cells >= 50_000 && dirty_tab_opening_or_saving);
        if (user_busy && elapsed < max_defer) || (typing_active && elapsed < hard_max_defer) {
            ctx.request_repaint_after(std::time::Duration::from_millis(1500));
            return;
        }
        // Perform the full Host-coverage check only once the interval expires (never per-frame)
        // so synced collaboration Guests with metadata/pivot edits also avoid cloning.
        eligible.retain(|cand| match cand.pick {
            RecoveryPick::Active => !is_synced_collab_guest_full(
                self.doc_uid,
                self.doc_gen,
                &self.wb,
                self.net.as_ref(),
                &self.doc.collab,
            ),
            RecoveryPick::Parked(idx) => match &self.workspace.tabs[idx] {
                TabSlot::Parked(doc) => !is_synced_collab_guest_full(
                    doc.core.doc_uid,
                    doc.core.doc_gen,
                    &doc.core.wb,
                    doc.core.net.as_ref(),
                    &doc.state.collab,
                ),
                TabSlot::Active => false,
            },
        });
        let now = std::time::Instant::now();
        if eligible.is_empty() {
            self.app.recovery_last_tick = now;
            return;
        }
        let eligible_count = eligible.len();
        let chosen = eligible
            .into_iter()
            .min_by_key(|c| candidate_key(c))
            .expect("non-empty eligible");
        // Mirror `tick_autosave`: clone and enqueue at most 1 dirty tab per frame so multi-tab
        // sessions never spike frame time or pin N full workbook snapshots on the worker queue.
        const RECOVERY_STAGGER_GAP: std::time::Duration = std::time::Duration::from_millis(250);
        if eligible_count > 1 {
            let remaining_cells = dirty_cells.saturating_sub(chosen.cells);
            let next_interval = if remaining_cells >= 100_000 {
                base_interval.max(std::time::Duration::from_secs(180))
            } else {
                base_interval
            };
            let advance = next_interval.saturating_sub(RECOVERY_STAGGER_GAP);
            self.app.recovery_last_tick = now
                .checked_sub(advance)
                .unwrap_or(self.app.recovery_last_tick);
        } else {
            self.app.recovery_last_tick = now;
        }
        let (uid, title, orig, wb, doc_gen_now, name_revision) = match chosen.pick {
            RecoveryPick::Active => (
                self.doc_uid,
                self.tab_title(self.workspace.active_tab),
                self.wb.path.clone(),
                self.wb.clone(),
                self.doc_gen,
                self.tasks.recovery_name_revision,
            ),
            RecoveryPick::Parked(idx) => {
                let TabSlot::Parked(doc) = &self.workspace.tabs[idx] else {
                    return;
                };
                (
                    doc.core.doc_uid,
                    doc.title.clone(),
                    doc.core.wb.path.clone(),
                    doc.core.wb.clone(),
                    doc.core.doc_gen,
                    doc.core.tasks.recovery_name_revision,
                )
            }
        };
        let worker = self
            .app
            .recovery_worker
            .get_or_insert_with(|| recovery::RecoveryWorker::new(Some(ctx.clone())));
        let mut entry = recovery::build_entry(uid, &title, orig.as_deref(), wb.has_vba);
        if orig.is_none() {
            entry.backup_draft_id = Some(self.app.backup_center.draft_id(uid));
        }
        if worker.enqueue_named(entry, wb, doc_gen_now, name_revision) {
            self.app.recovery_inflight_gen.insert(uid, doc_gen_now);
        } else {
            self.app.recovery_worker = None;
            self.app.recovery_inflight_gen.clear();
            self.app.recovery_last_tick = now;
            self.status = crate::i18n::pick("自动恢复线程中断，稍后重试", "AutoRecover interrupted. Retrying later.").into();
            ctx.request_repaint_after(interval);
        }
    }

    fn poll_orphan_scan(&mut self, ctx: &egui::Context) {
        self.app.recovery_scan.set_wake_ctx(ctx);
        if let Some(rx) = &self.app.recovery_scan.clearing {
            let result = rx.try_recv();
            if matches!(result, Err(std::sync::mpsc::TryRecvError::Empty)) {
                ctx.request_repaint_after(std::time::Duration::from_millis(50));
                return;
            }
            self.app.recovery_scan.clearing = None;
            let refresh = std::mem::take(&mut self.app.recovery_scan.refresh_after_clear);
            self.status = match result {
                Ok(retained) => {
                    let failed = retained.len();
                    self.app.recovery_orphans.extend(retained);
                    if self.app.recovery_orphans.is_empty() {
                        self.clear_notice_tag("recovery");
                    }
                    if failed == 0 {
                        "已清空全部异常退出草稿".to_owned()
                    } else {
                        format!("有 {failed} 份恢复草稿未能完整删除，请关闭占用的文件，刷新后重试")
                    }
                }
                Err(_) => {
                    self.app.recovery_scan.request_async_refresh(Some(ctx));
                    "清理线程已中断，正在重新核对恢复草稿".to_owned()
                }
            };
            let error =
                self.app.recovery_scan.is_pending() || !self.app.recovery_orphans.is_empty();
            self.app
                .backup_center
                .set_feedback(self.status.clone(), error);
            if refresh {
                self.app.recovery_scan.request_async_refresh(Some(ctx));
            }
        }
        if let Some(done) = self.app.recovery_scan.poll() {
            let count = done.entries.len();
            self.app.recovery_orphans = done.entries;
            if count == 0 {
                self.clear_notice_tag("recovery");
            } else if done.open_on_found {
                self.app.backup_center.open_window(
                    Some(backup_center::types::BackupCenterTab::CrashRecovery),
                    self.workspace.has_open_workbook,
                    count,
                );
                self.set_notice(NoticeBanner {
                    level: NoticeLevel::Warn,
                    title: crate::i18n::format_ui!("检测到 {count} 份未正常保存的自动恢复草稿", "Found {count} unsaved drafts"),
                    detail: crate::i18n::pick("程序上次异常退出前已在独立恢复区保存副本，点击查看可恢复或清理。", "Copies were saved before the last unexpected shutdown. Review them to recover or remove drafts.")
                        .into(),
                    actions: vec![(crate::i18n::pick("打开备份中心", "Open Backup Center").into(), NoticeAction::OpenRecovery)],
                    tag: Some("recovery"),
                    target_doc_uid: None,
                });
            }
            ctx.request_repaint();
        } else if self.app.recovery_scan.is_pending() {
            ctx.request_repaint_after(std::time::Duration::from_millis(50));
        }
    }

    fn poll_restore(&mut self) {
        let Some(pending) = &self.app.recovery_open else {
            return;
        };
        let result = match pending.rx.try_recv() {
            Ok(result) => result,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(_) => Err(anyhow::anyhow!(crate::i18n::pick("恢复读取线程已中断", "Recovery thread stopped"))),
        };
        let PendingRestore { entry, uid, .. } = self.app.recovery_open.take().unwrap();
        let from_backup_center = self.app.backup_center.take_pending_crash_restore();
        match result {
            Ok(RestoreOutcome::Password(reason)) => {
                self.app.recovery_pw = Some((entry.token.clone(), String::new(), reason.clone()));
                if from_backup_center {
                    self.app.backup_center.reopen_crash_password_prompt(entry.token, reason);
                } else {
                    self.open_non_ai_sidebar(crate::app_state::RightSidebarSlot::Recovery);
                }
            }
            Err(error) => {
                let msg = crate::i18n::format_ui!("无法读取恢复副本（已保留草稿）：{error:#}", "Could not load the recovery copy. Draft retained. {error:#}");
                self.status = msg.clone();
                if from_backup_center {
                    self.app.backup_center.reopen_crash_error(msg);
                }
            }
            Ok(RestoreOutcome::Ready(wb, observed)) => {
                if !self.finish_pending_edit() {
                    recovery::remove_for_doc(uid);
                    return;
                }
                self.open_in_new_tab(PathBuf::new());
                self.doc_uid = uid;
                if let Some(id) = entry.backup_draft_id {
                    self.app.backup_center.adopt_draft_id(uid, id);
                }
                self.wb = wb;
                crate::doc_io::tabs::install_workbook_view(self);
                self.workspace.wb_epoch = self.workspace.wb_epoch.wrapping_add(1);
                self.doc_gen = self.doc_gen.wrapping_add(1);
                self.app.recovery_scan.invalidate_inflight();
                let retired = observed.verify(&entry.snapshot_path())
                    .and_then(|_| recovery::remove_checked(&entry.token));
                if retired.is_ok() {
                    self.app.recovery_orphans.retain(|o| o.token != entry.token);
                } else {
                    self.status = crate::i18n::pick(
                        "已恢复为未保存副本，旧草稿已变化或仍在使用中，请刷新后确认",
                        "Recovered as a new copy. The old draft changed or is busy. Refresh before deleting it.",
                    ).into();
                    self.app.backup_center.set_feedback(self.status.clone(), true);
                }
                self.app.recovery_pw = None;
                self.on_workbook_recovered_audit(entry.original_path.as_deref());
                self.recalc_all_and_deps_adaptive();
                self.set_notice(NoticeBanner {
                    level: NoticeLevel::Info,
                    title: crate::i18n::format_ui!("已恢复「{}」", "Recovered “{}”", entry.title),
                    detail: crate::i18n::pick("当前已作为未保存副本打开，请核对内容后点击「另存为」保存到正式位置。", "This is an unsaved copy. Check its contents and choose Save As to save it.")
                        .into(),
                    actions: vec![(crate::i18n::pick("另存为", "Save As").into(), NoticeAction::SaveAs)],
                    tag: Some("recovered"),
                    target_doc_uid: Some(uid),
                });
            }
        }
    }

    /// Backup Center and the legacy panel share the same per-draft outcome.
    /// A failed item remains selectable, including during Clear All.
    pub(crate) fn delete_orphan_drafts(&mut self, token: Option<&str>) -> bool {
        if self.app.recovery_scan.clearing.is_some() || self.app.recovery_open.is_some() {
            self.app
                .backup_center
                .set_feedback("恢复草稿正在处理中，请稍后重试", true);
            return false;
        }
        self.app.recovery_scan.invalidate_inflight();
        // A single dismissal and short, synchronous batches keep immediate
        // success/failure feedback. Larger batches hand off the exact list the
        // user approved. It cannot be opened or deleted a second time.
        if token.is_none() && self.app.recovery_orphans.len() >= 16 {
            let approved = self.app.recovery_orphans.clone();
            let (message, error) = match self.app.recovery_scan.clear_batch(approved) {
                Ok(()) => {
                    self.app.recovery_orphans.clear();
                    self.app.recovery_pw = None;
                    ("正在后台清理恢复草稿…".to_owned(), false)
                }
                Err(err) => (format!("无法启动恢复草稿清理：{err}"), true),
            };
            self.status = message.clone();
            self.app.backup_center.set_feedback(message, error);
            return false;
        }
        let selected = |entry: &recovery::RecoveryEntry| token.is_none_or(|t| t == entry.token);
        let mut batch = recovery::DraftFiles::collect(
            self.app.recovery_orphans.iter().filter(|entry| selected(entry)).map(|e| e.token.as_str()),
        );
        let mut failed = 0usize;
        self.app.recovery_orphans.retain(|entry| {
            if !selected(entry) {
                return true;
            }
            if batch.as_mut().is_ok_and(|files| files.delete(&entry.token, Some(entry)).is_ok()) {
                return false;
            }
            failed += 1;
            true
        });
        if let Some((pending, _, _)) = &self.app.recovery_pw
            && !self.app.recovery_orphans.iter().any(|e| &e.token == pending)
        {
            self.app.recovery_pw = None;
        }
        if self.app.recovery_orphans.is_empty() {
            self.clear_notice_tag("recovery");
        }
        if failed == 0 {
            return true;
        }
        self.status = crate::i18n::format_ui!(
            "有 {failed} 份恢复草稿未能完整删除，请关闭占用的文件，刷新后重试",
            "{failed} recovery drafts could not be fully deleted. Close any open copies, refresh and retry."
        );
        self.app.backup_center.set_feedback(self.status.clone(), true);
        false
    }

    pub(crate) fn recovery_dialog(&mut self, ctx: &egui::Context) {
        use crate::app_state::{CloseReason, RightSidebarSlot};
        if !self.is_non_ai_sidebar_open(RightSidebarSlot::Recovery) {
            return;
        }
        let pal = theme::palette();
        let mut open = true;
        let mut restore_idx: Option<usize> = None;
        let mut discard_idx: Option<usize> = None;
        let mut discard_all = false;
        let confirm_all_id = egui::Id::new("recovery_confirm_discard_all");
        let confirm_one_id = egui::Id::new("recovery_confirm_discard_token");
        let mut confirm_all = ctx.data(|d| d.get_temp::<bool>(confirm_all_id).unwrap_or(false));
        let mut confirm_one = ctx.data(|d| d.get_temp::<String>(confirm_one_id));
        let draft_count = self.app.recovery_orphans.len();
        let count_pill = (draft_count > 0).then(|| crate::i18n::format_ui!("{draft_count} 份", "{draft_count} drafts"));

        ui_kit::left_side_panel_card("document_recovery", 356.0, 290.0..=520.0)
            .fill(pal.surface_subtle())
            .show(ctx, |ui, inner_w| {
                let panel_rect = ui.max_rect();
                ui.spacing_mut().item_spacing = Vec2::ZERO;

                let (badge_bg, badge_border, badge_fg) = if draft_count > 0 {
                    (pal.warn_bg, pal.warn_border(), pal.warn_fg)
                } else {
                    (pal.accent_tint, pal.accent_border(), pal.accent)
                };
                let hdr_rect = ui_kit::side_panel_header(
                    ui,
                    crate::ui_icons::Icon::Revision,
                    badge_bg,
                    badge_border,
                    badge_fg,
                    crate::i18n::pick("文档恢复", "Document Recovery"),
                    count_pill
                        .as_deref()
                        .map(|txt| (txt, pal.warn_bg, pal.warn_border(), pal.warn_fg)),
                    |ui| {
                        if ui_kit::close_icon_button(
                            ui,
                            crate::i18n::pick("关闭文档恢复面板", "Close Document Recovery"),
                        )
                        .clicked()
                        {
                            open = false;
                        }
                    },
                );

                let Some(mut body_ui) = ui_kit::side_panel_body(ui, panel_rect, hdr_rect) else {
                    return;
                };
                body_ui.spacing_mut().item_spacing = Vec2::ZERO;

                if let Some(pending) = &self.app.recovery_open {
                    egui::Frame::NONE
                        .inner_margin(egui::Margin::same(12))
                        .show(&mut body_ui, |ui| {
                            egui::Frame::NONE
                                .fill(pal.card_bg)
                                .stroke(Stroke::new(1.0_f32, pal.card_border))
                                .corner_radius(f32::from(crate::tokens::surface::CARD_R))
                                .shadow(ui_kit::card_shadow(pal, 6, 1))
                                .inner_margin(egui::Margin::symmetric(14, 16))
                                .show(ui, |ui| {
                                    ui.set_width((inner_w - 54.0).max(80.0));
                                    ui.spacing_mut().item_spacing.y = 8.0;
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 8.0;
                                        ui.spinner();
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(crate::i18n::format_ui!(
                                                    "正在读取「{}」…", "Loading “{}”…",
                                                    pending.entry.title
                                                ))
                                                .font(ui_kit::medium_in(ui.ctx(), 13.0))
                                                .color(pal.text),
                                            )
                                            .wrap(),
                                        );
                                    });
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(
                                                crate::i18n::pick("正在独立线程中校验并加载恢复副本，不会改动原文件。", "Checking and loading the recovery copy in the background. The original file will stay unchanged."),
                                            )
                                            .size(11.0)
                                            .color(pal.text_weak),
                                        )
                                        .wrap(),
                                    );
                                });
                        });
                    return;
                }

                if self.app.recovery_orphans.is_empty() {
                    egui::Frame::NONE
                        .inner_margin(egui::Margin::same(12))
                        .show(&mut body_ui, |ui| {
                            egui::Frame::NONE
                                .fill(pal.card_bg)
                                .stroke(Stroke::new(1.0_f32, pal.card_border))
                                .corner_radius(f32::from(crate::tokens::surface::CARD_R))
                                .shadow(ui_kit::card_shadow(pal, 6, 1))
                                .inner_margin(egui::Margin::symmetric(16, 20))
                                .show(ui, |ui| {
                                    ui.set_width((inner_w - 58.0).max(80.0));
                                    ui.vertical_centered(|ui| {
                                        ui.spacing_mut().item_spacing.y = 8.0;
                                        let (br, _) = ui.allocate_exact_size(
                                            Vec2::splat(38.0),
                                            Sense::hover(),
                                        );
                                        ui.painter().rect(
                                            br,
                                            10.0,
                                            pal.accent_tint,
                                            Stroke::new(1.0_f32, pal.accent_border()),
                                            egui::StrokeKind::Inside,
                                        );
                                        crate::ui_icons::draw_excel(
                                            ui.painter(),
                                            br.shrink(9.0),
                                            crate::ui_icons::Icon::Sheet,
                                            pal.accent,
                                            true,
                                        );
                                        ui.label(
                                            egui::RichText::new(crate::i18n::pick("当前没有待恢复的草稿", "No drafts to recover"))
                                                .font(ui_kit::medium_in(ui.ctx(), 14.0))
                                                .color(pal.text),
                                        );
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(
                                                    if self.app.prefs.autorecover {
                                                        crate::i18n::pick(
                                                            "所有未保存的工作簿恢复副本均已妥善处理或清理。",
                                                            "All recovery copies have been handled or removed.",
                                                        )
                                                    } else {
                                                        crate::i18n::pick(
                                                            "自动恢复草稿当前已关闭，关闭期间不会生成新的异常退出恢复草稿（可在「选项 → 保存与恢复」中单独开启）。",
                                                            "AutoRecover drafts are currently off, so no new crash-recovery drafts are created while disabled (enable separately in Options → Save & Recovery).",
                                                        )
                                                    },
                                                )
                                                .size(11.0_f32)
                                                .color(pal.text_weak),
                                            )
                                            .wrap(),
                                        );
                                        ui.add_space(4.0);
                                        if ui_kit::compact_button(ui, crate::i18n::pick("关闭", "Close")).clicked() {
                                            open = false;
                                        }
                                    });
                                });
                        });
                    return;
                }

                // 底部固定操作栏（始终锚定在卡片底部，上方列表自然撑满剩余高度）
                let bot_r = ui_kit::CARD_R.saturating_sub(1);
                let footer_resp = egui::TopBottomPanel::bottom("recovery_panel_footer")
                    .resizable(false)
                    .show_separator_line(false)
                    .frame(
                        egui::Frame::NONE
                            .fill(pal.card_bg)
                            .corner_radius(egui::CornerRadius {
                                nw: 0,
                                ne: 0,
                                sw: bot_r,
                                se: bot_r,
                            })
                            .inner_margin(egui::Margin::symmetric(12, 9)),
                    )
                    .show_inside(&mut body_ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            if confirm_all {
                                if ui_kit::compact_danger_solid_button(ui, crate::i18n::pick("确认清空全部", "Confirm delete all"))
                                    .on_hover_text(crate::i18n::pick("再次点击将永久删除所有未保存恢复草稿", "Click again to permanently delete all recovery drafts"))
                                    .clicked()
                                {
                                    discard_all = true;
                                    confirm_all = false;
                                    confirm_one = None;
                                }
                                if ui_kit::compact_button(ui, crate::i18n::pick("取消", "Cancel")).clicked() {
                                    confirm_all = false;
                                }
                            } else if ui_kit::compact_danger_button(ui, crate::i18n::pick("全部清理", "Delete all"))
                                .on_hover_text(crate::i18n::pick("永久清除以下全部待恢复草稿（需二次确认）", "Permanently delete all recovery drafts below after confirmation"))
                                .clicked()
                            {
                                confirm_all = true;
                                confirm_one = None;
                            }
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui_kit::compact_button(ui, crate::i18n::pick("稍后处理", "Later")).clicked() {
                                        open = false;
                                    }
                                },
                            );
                        });
                    });
                let footer_rect = footer_resp.response.rect;
                body_ui.painter().line_segment(
                    [
                        egui::pos2(footer_rect.left(), footer_rect.top()),
                        egui::pos2(footer_rect.right(), footer_rect.top()),
                    ],
                    Stroke::new(1.0_f32, pal.chrome_separator()),
                );

                // 中部可滚动草稿卡片区（严格裁切于底部操作栏之上）
                let avail_list = body_ui.available_rect_before_wrap();
                let list_rect = Rect::from_min_max(
                    avail_list.min,
                    egui::pos2(
                        avail_list.right(),
                        footer_rect.top().min(avail_list.bottom()).max(avail_list.top()),
                    ),
                );
                if list_rect.height() > 8.0 {
                    let mut list_ui = body_ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(list_rect)
                            .layout(egui::Layout::top_down(egui::Align::Min)),
                    );
                    list_ui.set_clip_rect(list_rect.intersect(body_ui.clip_rect()));
                    egui::ScrollArea::vertical()
                        .id_salt("recovery_drafts_scroll")
                        .max_height(list_rect.height())
                        .auto_shrink([false, false])
                        .show(&mut list_ui, |ui| {
                            egui::Frame::NONE
                                .inner_margin(egui::Margin {
                                    left: 10,
                                    right: 10,
                                    top: 10,
                                    bottom: 10,
                                })
                                .show(ui, |ui| {
                                    let card_outer_w = ui.available_width().max(80.0);
                                    ui.set_width(card_outer_w);
                                    ui.spacing_mut().item_spacing.y = 8.0;

                                    // 顶部琥珀提示卡片
                                    let banner = egui::Frame::NONE
                                        .fill(pal.warn_bg)
                                        .stroke(Stroke::new(1.0_f32, pal.warn_border()))
                                        .corner_radius(f32::from(crate::tokens::surface::CARD_R))
                                        .shadow(ui_kit::card_shadow(pal, 4, 1))
                                        .inner_margin(egui::Margin {
                                            left: 13,
                                            right: 10,
                                            top: 9,
                                            bottom: 9,
                                        })
                                        .show(ui, |ui| {
                                            ui.set_width((card_outer_w - 25.0).max(60.0));
                                            ui.spacing_mut().item_spacing.y = 3.0;
                                            ui.label(
                                                egui::RichText::new(crate::i18n::pick("检测到异常退出前的自动恢复草稿", "Recovered drafts from an unexpected shutdown"))
                                                    .font(ui_kit::medium_in(ui.ctx(), 12.0))
                                                    .color(pal.warn_fg),
                                            );
                                            ui.add(
                                                egui::Label::new(
                                                    egui::RichText::new(
                                                        crate::i18n::pick("以下副本保存在独立恢复目录中，未覆盖任何原文件。可恢复查看后另存为正式文件。", "These copies were saved separately. Review them and use Save As to keep them. The originals are unchanged."),
                                                    )
                                                    .size(11.0)
                                                    .color(pal.text_weak),
                                                )
                                                .wrap(),
                                            );
                                        });
                                    let br = banner.response.rect;
                                    ui.painter().rect_filled(
                                        Rect::from_min_max(
                                            egui::pos2(br.left() + 1.0, br.top() + 5.0),
                                            egui::pos2(br.left() + 4.0, br.bottom() - 5.0),
                                        ),
                                        1.5,
                                        pal.warn_fg,
                                    );

                                    // 每份草稿一张独立悬浮白卡
                                    for (idx, item) in self.app.recovery_orphans.iter().enumerate() {
                                        let needs_pw = self
                                            .app.recovery_pw
                                            .as_ref()
                                            .is_some_and(|(tok, _, _)| tok == &item.token);
                                        egui::Frame::NONE
                                            .fill(pal.card_bg)
                                            .stroke(Stroke::new(
                                                if needs_pw { 1.25 } else { 1.0_f32 },
                                                if needs_pw {
                                                    pal.warn_border()
                                                } else {
                                                    pal.card_border
                                                },
                                            ))
                                            .corner_radius(f32::from(crate::tokens::surface::CARD_R))
                                            .shadow(ui_kit::card_shadow(pal, 5, 1))
                                            .inner_margin(egui::Margin::symmetric(11, 10))
                                            .show(ui, |ui| {
                                                let cw = (card_outer_w - 24.0).max(60.0);
                                                ui.set_width(cw);
                                                ui.spacing_mut().item_spacing.y = 7.0;

                                                // 顶部：文档图标块 + 标题 + 保存时间与格式胶囊
                                                ui.horizontal(|ui| {
                                                    ui.spacing_mut().item_spacing.x = 9.0;
                                                    let (tile_r, _) = ui.allocate_exact_size(
                                                        Vec2::splat(30.0),
                                                        Sense::hover(),
                                                    );
                                                    ui.painter().rect(
                                                        tile_r,
                                                        8.0,
                                                        pal.accent_tint,
                                                        Stroke::new(1.0_f32, pal.accent_border()),
                                                        egui::StrokeKind::Inside,
                                                    );
                                                    crate::ui_icons::draw_excel(
                                                        ui.painter(),
                                                        tile_r.shrink(7.0),
                                                        crate::ui_icons::Icon::Sheet,
                                                        pal.accent,
                                                        true,
                                                    );

                                                    ui.vertical(|ui| {
                                                        let text_w = (cw - 40.0).max(60.0);
                                                        ui.set_max_width(text_w);
                                                        ui.spacing_mut().item_spacing.y = 2.0;
                                                        ui.add(
                                                            egui::Label::new(
                                                                egui::RichText::new(&item.title)
                                                                    .font(ui_kit::medium_in(
                                                                        ui.ctx(),
                                                                        13.0,
                                                                    ))
                                                                    .color(pal.text),
                                                            )
                                                            .truncate(),
                                                        )
                                                        .on_hover_text(&item.title);
                                                        ui.horizontal(|ui| {
                                                            ui.spacing_mut().item_spacing.x = 6.0;
                                                            let saved_lbl = format_recovery_age(
                                                                item.saved_unix_secs,
                                                            );
                                                            ui.label(
                                                                egui::RichText::new(saved_lbl)
                                                                    .size(11.0)
                                                                    .color(pal.text_weak),
                                                            );
                                                            let ext_lbl = if item.ext.is_empty() {
                                                                ".xlsx".to_string()
                                                            } else {
                                                                format!(".{}", item.ext)
                                                            };
                                                            let eg = ui.painter().layout_no_wrap(
                                                                ext_lbl.clone(),
                                                                FontId::proportional(11.0),
                                                                pal.text_weak,
                                                            );
                                                            let (er, _) = ui.allocate_exact_size(
                                                                Vec2::new(eg.size().x + 10.0, 18.0),
                                                                Sense::hover(),
                                                            );
                                                            ui.painter().rect(
                                                                er,
                                                                4.0,
                                                                pal.surface_subtle(),
                                                                Stroke::new(
                                                                    1.0_f32,
                                                                    pal.chrome_separator(),
                                                                ),
                                                                egui::StrokeKind::Inside,
                                                            );
                                                            ui.painter().text(
                                                                er.center(),
                                                                Align2::CENTER_CENTER,
                                                                ext_lbl,
                                                                FontId::proportional(11.0),
                                                                pal.text_weak,
                                                            );
                                                        });
                                                    });
                                                });

                                                // 路径来源（截断显示 + 悬浮完整路径，绝不挤压按钮）
                                                let (sub_short, sub_full) =
                                                    match &item.original_path {
                                                        Some(p) => (
                                                            if crate::i18n::is_en() {
                                                                format!("Original: {p}")
                                                            } else {
                                                                crate::i18n::format_ui!("原路径：{p}", "Original path · {p}")
                                                            },
                                                            p.clone(),
                                                        ),
                                                        None => (
                                                            crate::i18n::pick(
                                                                crate::i18n::pick("未命名新建工作簿", "Untitled workbook"),
                                                                "Untitled New Workbook",
                                                            )
                                                            .into(),
                                                            crate::i18n::pick(
                                                                crate::i18n::pick("恢复前尚未保存到磁盘的新建工作簿", "This new workbook had never been saved to disk."),
                                                                "Unsaved new workbook before recovery",
                                                            )
                                                            .into(),
                                                        ),
                                                    };
                                                egui::Frame::NONE
                                                    .fill(pal.surface_subtle())
                                                    .stroke(Stroke::new(
                                                        1.0_f32,
                                                        pal.chrome_separator(),
                                                    ))
                                                    .corner_radius(6.0)
                                                    .inner_margin(egui::Margin::symmetric(8, 5))
                                                    .show(ui, |ui| {
                                                        ui.set_width((cw - 18.0).max(48.0));
                                                        ui.add(
                                                            egui::Label::new(
                                                                egui::RichText::new(sub_short)
                                                                    .size(11.0)
                                                                    .color(pal.text_weak),
                                                            )
                                                            .truncate(),
                                                        )
                                                        .on_hover_text(sub_full);
                                                    });

                                                // 若当前草稿需要打开密码，直接在卡片内部内嵌密码输入区
                                                if needs_pw
                                                    && let Some((_, ref mut pw, ref err)) =
                                                        self.app.recovery_pw
                                                {
                                                    egui::Frame::NONE
                                                        .fill(pal.warn_bg)
                                                        .stroke(Stroke::new(
                                                            1.0_f32,
                                                            pal.warn_border(),
                                                        ))
                                                        .corner_radius(f32::from(
                                                            crate::tokens::surface::PILL_R,
                                                        ))
                                                        .inner_margin(egui::Margin::symmetric(9, 7))
                                                        .show(ui, |ui| {
                                                            ui.set_width((cw - 20.0).max(48.0));
                                                            ui.spacing_mut().item_spacing.y = 5.0;
                                                            ui.label(
                                                                egui::RichText::new(
                                                                    crate::i18n::pick("该恢复副本受打开密码保护，请输入密码：", "Enter the password to open this recovery copy"),
                                                                )
                                                                .size(11.0)
                                                                .color(pal.warn_fg),
                                                            );
                                                            let pw_resp = ui_kit::password_input(
                                                                ui,
                                                                ("rec_pw", idx),
                                                                pw,
                                                                crate::i18n::pick("输入工作簿密码", "Workbook password"),
                                                            );
                                                            if !err.is_empty() {
                                                                ui.add(
                                                                    egui::Label::new(
                                                                        egui::RichText::new(err)
                                                                            .color(pal.err_fg)
                                                                            .size(11.0),
                                                                    )
                                                                    .wrap(),
                                                                );
                                                            }
                                                            let submitted = ui_kit::text_edit_enter_submitted(ui, &pw_resp);
                                                            if ui_kit::compact_primary_button(ui, crate::i18n::pick("解密并恢复", "Unlock and recover")).clicked()
                                                                || submitted
                                                            {
                                                                restore_idx = Some(idx);
                                                            }
                                                        });
                                                }

                                                // 底部卡片操作条
                                                let (div_r, _) = ui.allocate_exact_size(
                                                    Vec2::new(cw, 1.0),
                                                    Sense::hover(),
                                                );
                                                ui.painter().rect_filled(
                                                    div_r,
                                                    0.0,
                                                    pal.chrome_separator(),
                                                );
                                                let confirming_this = confirm_one.as_deref()
                                                    == Some(item.token.as_str());
                                                ui.horizontal(|ui| {
                                                    ui.spacing_mut().item_spacing.x = 6.0;
                                                    if !confirming_this
                                                        && ui_kit::compact_primary_button(ui, crate::i18n::pick("恢复打开", "Recover"))
                                                            .clicked()
                                                    {
                                                        restore_idx = Some(idx);
                                                    }
                                                    ui.with_layout(
                                                        egui::Layout::right_to_left(
                                                            egui::Align::Center,
                                                        ),
                                                        |ui| {
                                                            ui.spacing_mut().item_spacing.x = 6.0;
                                                            if confirming_this {
                                                                if ui_kit::compact_button(ui, crate::i18n::pick("取消", "Cancel"))
                                                                    .clicked()
                                                                {
                                                                    confirm_one = None;
                                                                }
                                                                if ui_kit::compact_danger_solid_button(
                                                                    ui, crate::i18n::pick("确认删除", "Confirm deletion"),
                                                                )
                                                                .on_hover_text(
                                                                    crate::i18n::pick("确认永久删除此条自动恢复草稿", "Permanently delete this recovery draft"),
                                                                )
                                                                .clicked()
                                                                {
                                                                    discard_idx = Some(idx);
                                                                    confirm_one = None;
                                                                }
                                                            } else if ui_kit::compact_danger_button(ui, crate::i18n::pick("删除", "Delete"))
                                                            .on_hover_text(
                                                                crate::i18n::pick("永久删除此条自动恢复草稿（需二次确认）", "Permanently delete this recovery draft after confirmation"),
                                                            )
                                                            .clicked()
                                                            {
                                                                confirm_one =
                                                                    Some(item.token.clone());
                                                                confirm_all = false;
                                                            }
                                                        },
                                                    );
                                                });
                                            });
                                    }
                                });
                        });
                }
            });
        if let Some(idx) = restore_idx.filter(|_| open) {
            let entry = self.app.recovery_orphans[idx].clone();
            let password = self
                .app.recovery_pw
                .as_ref()
                .filter(|(token, _, _)| token == &entry.token)
                .map(|(_, value, _)| value.clone());
            match PendingRestore::start(entry, password, ctx.clone()) {
                Ok(task) => self.app.recovery_open = Some(task),
                Err(e) => self.status = crate::i18n::format_ui!("无法启动恢复读取（已保留草稿）：{e}", "Could not start recovery. Draft retained. {e}"),
            }
        } else if let Some(idx) = discard_idx.filter(|_| open) {
            let token = self.app.recovery_orphans[idx].token.clone();
            self.delete_orphan_drafts(Some(&token));
        } else if open && discard_all {
            self.delete_orphan_drafts(None);
        }
        if self.app.recovery_orphans.is_empty() {
            self.clear_notice_tag("recovery");
        }
        if !open || self.app.recovery_orphans.is_empty() {
            confirm_all = false;
            confirm_one = None;
        }
        ctx.data_mut(|d| {
            d.insert_temp(confirm_all_id, confirm_all);
            match confirm_one {
                Some(tok) => d.insert_temp(confirm_one_id, tok),
                None => {
                    let _ = d.remove_temp::<String>(confirm_one_id);
                }
            }
        });
        if !open {
            self.close_non_ai_sidebar(RightSidebarSlot::Recovery, CloseReason::UserDismiss);
        }
    }
}

fn format_recovery_age(saved_unix_secs: u64) -> String {
    if saved_unix_secs == 0 {
        return crate::i18n::pick("自动恢复草稿", "AutoRecover draft").into();
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let diff = now.saturating_sub(saved_unix_secs);
    if diff < 60 {
        crate::i18n::pick("刚刚保存", "Saved just now").into()
    } else if diff < 3600 {
        crate::i18n::format_ui!("{} 分钟前保存", "Saved {} min ago", diff / 60)
    } else if diff < 86400 {
        crate::i18n::format_ui!("{} 小时前保存", "Saved {} h ago", diff / 3600)
    } else {
        crate::i18n::format_ui!("{} 天前保存", "Saved {} d ago", diff / 86400)
    }
}

#[cfg(test)]
mod stagger_tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn tick_recovery_staggers_one_dirty_tab_per_tick_with_inflight_backpressure() {
        let _env = crate::test_env::TestEnv::new("recovery-stagger-tabs");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.app.prefs.autorecover = true;
        app.app.prefs.autorecover_secs = 10;

        // Open 3 distinct dirty tabs (2 parked + 1 active).
        let mut uids = Vec::new();
        for i in 0..3u32 {
            if i > 0 {
                app.open_in_new_tab(PathBuf::new());
            }
            app.wb.sheets[0].set(
                0,
                0,
                sheetcore::Cell {
                    value: sheetcore::Value::Text(format!("tab-{i}").into()),
                    formula: None,
                },
            );
            app.wb.dirty = true;
            app.doc_gen = app.doc_gen.wrapping_add(1);
            app.tasks.last_edit = Some(Instant::now() - Duration::from_secs(10));
            app.tasks.autosave_dirty_since = Some(Instant::now() - Duration::from_secs(10));
            uids.push(app.doc_uid);
        }
        assert_eq!(uids.len(), 3);

        // 1. Backpressure: while an in-flight recovery job exists, tick_recovery must not enqueue another.
        let sentinel_uid = u64::MAX - 1;
        app.app.recovery_inflight_gen.insert(sentinel_uid, 1);
        app.app.recovery_last_tick = Instant::now() - Duration::from_secs(30);
        app.tick_recovery(&ctx);
        assert_eq!(
            app.app.recovery_inflight_gen.len(),
            1,
            "tick_recovery must respect in-flight backpressure and enqueue zero new snapshots"
        );
        assert!(app.app.recovery_inflight_gen.contains_key(&sentinel_uid));
        app.app.recovery_inflight_gen.remove(&sentinel_uid);

        // 2. Staggering: first due tick must clone and enqueue at most 1 of the 3 dirty tabs.
        app.app.recovery_last_tick = Instant::now() - Duration::from_secs(30);
        app.tick_recovery(&ctx);
        assert_eq!(
            app.app.recovery_inflight_gen.len(),
            1,
            "first tick must dispatch exactly 1 dirty tab instead of cloning all 3 in one frame"
        );
        let first_uid = *app.app.recovery_inflight_gen.keys().next().unwrap();
        assert!(uids.contains(&first_uid));

        // 3. Across subsequent waves, all 3 dirty tabs must be covered and saved to disk.
        let deadline = Instant::now() + Duration::from_secs(20);
        while app.app.recovery_saved_gen.len() < 3 {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for all 3 dirty tabs to save recovery snapshots: saved={:?}, inflight={:?}",
                app.app.recovery_saved_gen,
                app.app.recovery_inflight_gen
            );
            app.tick_recovery(&ctx);
            assert!(
                app.app.recovery_inflight_gen.len() <= 1,
                "at most 1 recovery snapshot may be in-flight at once"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        for uid in &uids {
            assert!(
                app.app.recovery_saved_gen.contains_key(uid),
                "expected tab uid {uid} to have a saved recovery generation"
            );
            assert!(
                recovery::build_entry(*uid, "draft", None, false)
                    .snapshot_path()
                    .exists(),
                "expected recovery snapshot file on disk for tab uid {uid}"
            );
        }
    }

    #[test]
    fn delegated_collab_guest_skips_timed_backup_and_synced_recovery_while_host_and_local_run() {
        use sheetcore::tx::{CellBatchIntent, CellWrite};

        let env = crate::test_env::TestEnv::new("collab-guest-skip-backup-recovery");
        env.sc("SC_HOST_ADDR", "127.0.0.1");
        let path = env.path("room/shared.xlsx");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut initial = Workbook::new_blank();
        initial.sheets[0].set(
            0,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Number(10.0),
                formula: None,
            },
        );
        sheetcore::xlsx::save_atomic(&path, &initial).unwrap();
        session_lock::set_dir_marked_shared(&path, true).unwrap();

        let ctx = egui::Context::default();
        let open_peer = |name: &str| {
            let mut p = SheetApp::new_with_context(&ctx, None);
            p.app.my_name = name.into();
            p.workspace.has_open_workbook = true;
            p.workspace.show_start = false;
            p.app.autosave = false;
            p.app.prefs.backup_enabled = true;
            p.app.prefs.backup_interval_secs = 60;
            p.app.prefs.autorecover = true;
            p.app.prefs.autorecover_secs = 10;
            p.wb = sheetcore::xlsx::load(&path).unwrap();
            p.doc.calc.deps = sheetcore::formula::deps::Deps::build(&p.wb).into();
            p.doc.calc.deps_built = true;
            p.try_auto_join();
            p
        };

        let mut host = open_peer("host");
        let mut guest = open_peer("guest");
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            for p in [&mut host, &mut guest] {
                p.poll_net();
                p.drain_collab_outbox_frame();
                p.sync_history();
            }
            if host.net.as_ref().is_some_and(|n| n.hosting && n.host_peer_count() == Some(2))
                && guest.is_delegated_collab_client()
                && !guest.doc.collab.in_snapshot
            {
                break;
            }
            assert!(Instant::now() < deadline, "host+guest failed to join");
            std::thread::sleep(Duration::from_millis(5));
        }

        // Apply a replicated edit from Host so both Host and Guest are dirty and fully synced.
        let intent = CellBatchIntent::new(
            0,
            vec![CellWrite::cell(
                0,
                1,
                sheetcore::Cell {
                    value: sheetcore::Value::Number(42.0),
                    formula: None,
                },
            )],
        );
        host.execute_cell_batch_edit(intent, "host input", (0, 0, 1))
            .unwrap();
        let sync_deadline = Instant::now() + Duration::from_secs(15);
        loop {
            for p in [&mut host, &mut guest] {
                p.poll_net();
                p.drain_collab_outbox_frame();
                p.sync_history();
            }
            if guest.wb.sheet(0).value(0, 1) == sheetcore::Value::Number(42.0)
                && guest.wb.dirty
                && guest.doc.collab.outbox.is_empty()
                && !guest.net.as_ref().unwrap().has_unconfirmed_guest_edits()
            {
                break;
            }
            assert!(Instant::now() < sync_deadline, "guest failed to sync host edit");
            std::thread::sleep(Duration::from_millis(5));
        }

        // Rewind edit/tick timestamps so interactive-deferral windows do not mask scheduling.
        let stale = Some(Instant::now() - Duration::from_secs(30));
        for p in [&mut host, &mut guest] {
            p.tasks.last_edit = stale;
            p.tasks.autosave_dirty_since = stale;
            p.app.backup_center.rewind_timed_tick_for_test(Duration::from_secs(120));
            p.app.recovery_last_tick = Instant::now() - Duration::from_secs(30);
        }

        // 1. Live synced delegated Guest must skip BOTH timed backup and AutoRecover.
        guest.tick_backup_center(&ctx);
        assert!(
            !guest.app.backup_center.is_busy(),
            "delegated collab Guest must not run periodic local timed backups"
        );
        guest.tick_recovery(&ctx);
        assert!(
            guest.app.recovery_inflight_gen.is_empty(),
            "synced delegated collab Guest must not clone/write local AutoRecover snapshots"
        );

        // 2. Host still runs BOTH timed backup and AutoRecover normally.
        host.tick_backup_center(&ctx);
        assert!(
            host.app.backup_center.is_busy(),
            "collab Host must still run periodic timed backups"
        );
        host.tick_recovery(&ctx);
        assert!(
            !host.app.recovery_inflight_gen.is_empty(),
            "collab Host must still run AutoRecover snapshots"
        );
        let host_drain = Instant::now() + Duration::from_secs(20);
        while host.app.backup_center.is_busy() || !host.app.recovery_inflight_gen.is_empty() {
            host.tick_backup_center(&ctx);
            host.tick_recovery(&ctx);
            assert!(Instant::now() < host_drain, "host backup/recovery timed out");
            std::thread::sleep(Duration::from_millis(5));
        }

        // 3. A local unshared tab open on the Guest still runs BOTH timed backup and AutoRecover
        //    while the parked delegated collab tab remains skipped.
        let shared_tab = guest.workspace.active_tab;
        let shared_uid = guest.doc_uid;
        guest.open_in_new_tab(PathBuf::new());
        let local_uid = guest.doc_uid;
        guest.wb.sheets[0].set(
            0,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Text("local-only-draft".into()),
                formula: None,
            },
        );
        guest.wb.dirty = true;
        guest.doc_gen = guest.doc_gen.wrapping_add(1);
        guest.tasks.last_edit = stale;
        guest.tasks.autosave_dirty_since = stale;
        guest
            .app
            .backup_center
            .rewind_timed_tick_for_test(Duration::from_secs(120));
        guest.app.recovery_last_tick = Instant::now() - Duration::from_secs(30);

        guest.tick_backup_center(&ctx);
        assert!(
            guest.app.backup_center.is_busy(),
            "local workbook tab on Guest must still run timed backup"
        );
        guest.tick_recovery(&ctx);
        assert_eq!(
            guest.app.recovery_inflight_gen.keys().copied().collect::<Vec<_>>(),
            vec![local_uid],
            "only the local tab should be recovered while the parked collab Guest tab is skipped"
        );
        let guest_local_drain = Instant::now() + Duration::from_secs(20);
        while guest.app.backup_center.is_busy() || !guest.app.recovery_inflight_gen.is_empty() {
            guest.tick_backup_center(&ctx);
            guest.tick_recovery(&ctx);
            assert!(Instant::now() < guest_local_drain, "guest local tab drain timed out");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!guest.app.recovery_saved_gen.contains_key(&shared_uid));

        // 4. Once Guest disconnects (`room_lost = true`) with dirty edits, AutoRecover protects it!
        guest.switch_tab(shared_tab);
        guest.net.as_ref().unwrap().disconnect_socket_for_test();
        let disc_deadline = Instant::now() + Duration::from_secs(15);
        while !guest.doc.collab.room_lost {
            guest.poll_net();
            assert!(Instant::now() < disc_deadline, "guest did not observe disconnect");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(guest.wb.dirty);
        guest.tasks.last_edit = stale;
        guest.tasks.autosave_dirty_since = stale;
        guest.app.recovery_last_tick = Instant::now() - Duration::from_secs(30);
        guest.tick_recovery(&ctx);
        assert!(
            guest.app.recovery_inflight_gen.contains_key(&shared_uid),
            "disconnected dirty collab Guest must resume AutoRecover protection"
        );
        let disc_drain = Instant::now() + Duration::from_secs(20);
        while !guest.app.recovery_inflight_gen.is_empty() {
            guest.tick_recovery(&ctx);
            assert!(Instant::now() < disc_drain, "disconnected guest recovery timed out");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(guest.app.recovery_saved_gen.contains_key(&shared_uid));

        guest.leave_session();
        host.leave_session();
    }

    #[test]
    fn tick_recovery_skips_healthy_autosave_saved_tabs_and_protects_fallback_cases() {
        let env = crate::test_env::TestEnv::new("recovery-healthy-autosave-skip");
        let ctx = egui::Context::default();
        let saved_path = env.path("ledger.xlsx");
        let mut seed = Workbook::new_blank();
        seed.sheets[0].set(
            0,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Number(1.0),
                formula: None,
            },
        );
        sheetcore::xlsx::save_atomic(&saved_path, &seed).unwrap();

        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.has_open_workbook = true;
        app.workspace.show_start = false;
        app.app.prefs.autorecover = true;
        app.app.prefs.autorecover_secs = 10;
        app.app.autosave = true;
        app.app.prefs.autosave = true;
        app.wb = sheetcore::xlsx::load(&saved_path).unwrap();
        let saved_uid = app.doc_uid;

        let mark_dirty = |app: &mut SheetApp, v: f64, age: Duration| {
            app.wb.sheets[0].set(
                0,
                0,
                sheetcore::Cell {
                    value: sheetcore::Value::Number(v),
                    formula: None,
                },
            );
            app.wb.dirty = true;
            app.doc_gen = app.doc_gen.wrapping_add(1);
            let ts = Instant::now() - age;
            app.tasks.last_edit = Some(ts);
            app.tasks.autosave_dirty_since = Some(ts);
            app.app.recovery_last_tick = Instant::now() - Duration::from_secs(30);
        };

        // 1. Saved path + healthy autosave + fresh dirty window (< 10s) -> SKIP redundant write!
        mark_dirty(&mut app, 2.0, Duration::from_secs(4));
        app.tasks.autosave_retry_at = None;
        app.tick_recovery(&ctx);
        assert!(
            app.app.recovery_inflight_gen.is_empty(),
            "saved workbook under healthy active autosave must skip redundant AutoRecover writes"
        );

        // 2. Failed/retrying autosave (`autosave_retry_at.is_some()`) -> AutoRecover fires IMMEDIATELY!
        app.tasks.autosave_retry_at = Some(Instant::now() + Duration::from_secs(10));
        app.app.recovery_last_tick = Instant::now() - Duration::from_secs(30);
        app.tick_recovery(&ctx);
        assert_eq!(
            app.app.recovery_inflight_gen.keys().copied().collect::<Vec<_>>(),
            vec![saved_uid],
            "failed/retrying autosave must immediately resume AutoRecover protection"
        );
        let dl1 = Instant::now() + Duration::from_secs(15);
        while !app.app.recovery_inflight_gen.is_empty() {
            app.tick_recovery(&ctx);
            assert!(Instant::now() < dl1);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(app.app.recovery_saved_gen.contains_key(&saved_uid));
        app.tasks.autosave_retry_at = None;

        // 3. Dirty for >= interval without a successful autosave -> AutoRecover steps in as backstop!
        mark_dirty(&mut app, 3.0, Duration::from_secs(15));
        app.tick_recovery(&ctx);
        assert!(
            app.app.recovery_inflight_gen.contains_key(&saved_uid),
            "workbook dirty >= recovery interval without autosave must fire AutoRecover backstop"
        );
        let dl2 = Instant::now() + Duration::from_secs(15);
        while !app.app.recovery_inflight_gen.is_empty() {
            app.tick_recovery(&ctx);
            assert!(Instant::now() < dl2);
            std::thread::sleep(Duration::from_millis(5));
        }

        // 4. Live autosave disabled (`app.autosave == false`, even if `prefs.autosave == true`) ->
        //    AutoRecover must fire immediately because `tick_autosave` only reads `app.autosave`!
        app.app.autosave = false;
        app.app.prefs.autosave = true;
        mark_dirty(&mut app, 4.0, Duration::from_secs(4));
        app.tick_recovery(&ctx);
        assert!(
            app.app.recovery_inflight_gen.contains_key(&saved_uid),
            "disabled live app.autosave must run AutoRecover even when prefs.autosave is true"
        );
        let dl3 = Instant::now() + Duration::from_secs(15);
        while !app.app.recovery_inflight_gen.is_empty() {
            app.tick_recovery(&ctx);
            assert!(Instant::now() < dl3);
            std::thread::sleep(Duration::from_millis(5));
        }

        // 5. Hard autosave blockers (write-reservation password & `.csv` non-original-saveable
        //    format) MUST keep AutoRecover active even when `app.autosave == true` and dirty is fresh!
        app.app.autosave = true;
        app.app.prefs.autosave = true;
        app.wb.file_sharing = Some(sheetcore::file_sharing::FileSharing::new(
            false,
            "owner".into(),
            Some(0x1234),
        ));
        mark_dirty(&mut app, 4.5, Duration::from_secs(4));
        app.tick_recovery(&ctx);
        assert!(
            app.app.recovery_inflight_gen.contains_key(&saved_uid),
            "write-reserved workbook cannot autosave and must immediately run AutoRecover"
        );
        let dl3b = Instant::now() + Duration::from_secs(15);
        while !app.app.recovery_inflight_gen.is_empty() {
            app.tick_recovery(&ctx);
            assert!(Instant::now() < dl3b);
            std::thread::sleep(Duration::from_millis(5));
        }
        app.wb.file_sharing = None;

        // `.csv` workbook cannot autosave in-place (`!can_save_original`), so AutoRecover must run!
        let saved_tab = app.workspace.active_tab;
        app.open_in_new_tab(PathBuf::new());
        let csv_uid = app.doc_uid;
        app.wb.path = Some(env.path("export.csv"));
        mark_dirty(&mut app, 42.0, Duration::from_secs(4));
        app.tick_recovery(&ctx);
        assert_eq!(
            app.app.recovery_inflight_gen.keys().copied().collect::<Vec<_>>(),
            vec![csv_uid],
            ".csv tab cannot autosave in-place and must run AutoRecover even with app.autosave == true"
        );
        let dl3c = Instant::now() + Duration::from_secs(15);
        while !app.app.recovery_inflight_gen.is_empty() {
            app.tick_recovery(&ctx);
            assert!(Instant::now() < dl3c);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(app.app.recovery_saved_gen.contains_key(&csv_uid));
        app.switch_tab(saved_tab);

        // 6. Parked saved tab under healthy autosave is skipped while active untitled tab IS recovered!
        mark_dirty(&mut app, 5.0, Duration::from_secs(4));
        app.open_in_new_tab(PathBuf::new());
        let untitled_uid = app.doc_uid;
        mark_dirty(&mut app, 99.0, Duration::from_secs(4));
        app.tick_recovery(&ctx);
        assert_eq!(
            app.app.recovery_inflight_gen.keys().copied().collect::<Vec<_>>(),
            vec![untitled_uid],
            "untitled tab must still be recovered while parked saved tab under healthy autosave is skipped"
        );
        let dl4 = Instant::now() + Duration::from_secs(15);
        while !app.app.recovery_inflight_gen.is_empty() {
            app.tick_recovery(&ctx);
            assert!(Instant::now() < dl4);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(app.app.recovery_saved_gen.contains_key(&untitled_uid));
    }

    #[test]
    fn tick_recovery_defers_live_guest_inflight_ack_and_inflight_host_autosave_with_fallbacks() {
        let env = crate::test_env::TestEnv::new("recovery-guest-ack-and-inflight-save");
        env.sc("SC_HOST_ADDR", "127.0.0.1");
        let shared_path = env.path("room/shared_formula.xlsx");
        std::fs::create_dir_all(shared_path.parent().unwrap()).unwrap();
        let mut seed = Workbook::new_blank();
        for r in 0..2_100u32 {
            seed.sheets[0].set(
                r,
                0,
                sheetcore::Cell {
                    value: sheetcore::Value::Number((r + 1) as f64),
                    formula: None,
                },
            );
            seed.sheets[0].set(
                r,
                1,
                sheetcore::Cell {
                    value: sheetcore::Value::Number(((r + 1) * 2) as f64),
                    formula: Some(format!("=A{}*2", r + 1).into()),
                },
            );
        }
        sheetcore::xlsx::save_atomic(&shared_path, &seed).unwrap();
        session_lock::set_dir_marked_shared(&shared_path, true).unwrap();

        let ctx = egui::Context::default();
        let mut host = SheetApp::new_with_context(&ctx, None);
        let mut guest = SheetApp::new_with_context(&ctx, None);
        host.app.my_name = "host".into();
        guest.app.my_name = "guest".into();
        for p in [&mut host, &mut guest] {
            p.app.prefs.autorecover = true;
            p.app.prefs.autorecover_secs = 10;
            p.app.autosave = true;
            p.app.prefs.autosave = true;
        }
        host.open_path(shared_path.clone());
        let host_dl = Instant::now() + Duration::from_secs(20);
        loop {
            host.poll_open();
            host.poll_net();
            host.drain_collab_outbox_frame();
            if host.tasks.open_rx.is_none() && host.net.as_ref().is_some_and(|n| n.hosting) {
                break;
            }
            assert!(
                Instant::now() < host_dl,
                "host failed to open and claim shared lock"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        guest.open_path(shared_path.clone());
        let join_dl = Instant::now() + Duration::from_secs(20);
        loop {
            for p in [&mut host, &mut guest] {
                p.poll_open();
                p.poll_net();
                p.drain_collab_outbox_frame();
            }
            if host.tasks.open_rx.is_none()
                && guest.tasks.open_rx.is_none()
                && host.net.as_ref().is_some_and(|n| n.hosting)
                && guest.net.as_ref().is_some_and(|n| !n.hosting && n.is_live())
                && guest.doc.collab.joined_doc
                && !guest.doc.collab.in_snapshot
            {
                break;
            }
            assert!(Instant::now() < join_dl, "host+guest failed to join");
            std::thread::sleep(Duration::from_millis(5));
        }

        // Part A: End-to-end Guest InsertRows + bg_recalc_rx + poll_silent_recalc + Host Msg::Saved
        // clears Guest `wb.dirty == false` and keeps Guest recovery writes at 0.
        host.sel = (0, 0);
        host.sel_end = (0, 0);
        host.structural(sheetcore::structural::Structural::InsertRows { at: 0, n: 1 });
        let ins_dl = Instant::now() + Duration::from_secs(15);
        let mut saw_guest_bg_recalc = false;
        let mut guest_gen_before_bg: Option<u64> = None;
        loop {
            for p in [&mut host, &mut guest] {
                p.poll_net();
                p.drain_collab_outbox_frame();
                p.start_silent_recalc(&ctx);
            }
            if guest.doc.calc.bg_recalc_rx.is_some() {
                saw_guest_bg_recalc = true;
                guest_gen_before_bg.get_or_insert(guest.doc_gen);
            }
            for p in [&mut host, &mut guest] {
                p.poll_silent_recalc();
                p.sync_history();
            }
            if guest.wb.sheet(0).value(1, 0) == sheetcore::Value::Number(1.0)
                && guest.wb.dirty
                && guest.doc.calc.bg_recalc_rx.is_none()
                && !guest.tasks.recalc_pending()
            {
                break;
            }
            assert!(Instant::now() < ins_dl, "guest did not finish InsertRows recalc");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            saw_guest_bg_recalc,
            "2,100-row InsertRows on Guest must exercise async bg_recalc_rx + poll_silent_recalc"
        );
        if let Some(g0) = guest_gen_before_bg {
            assert!(
                guest.doc_gen > g0,
                "poll_silent_recalc must have advanced guest doc_gen past InsertRows generation"
            );
        }
        assert!(
            guest.only_shared_cell_edits(),
            "poll_silent_recalc after remote InsertRows must preserve Guest shared_cell_generation"
        );
        // Host saves & broadcasts Msg::Saved -> Guest must clear `wb.dirty == false`!
        let stale = Some(Instant::now() - Duration::from_secs(30));
        host.tasks.last_edit = stale;
        host.tasks.autosave_dirty_since = stale;
        let save_dl = Instant::now() + Duration::from_secs(20);
        loop {
            host.tick_autosave(Some(&ctx));
            for p in [&mut host, &mut guest] {
                p.poll_save();
                p.poll_net();
                p.drain_collab_outbox_frame();
                p.poll_silent_recalc();
            }
            if !host.wb.dirty && host.tasks.saving.is_none() && !guest.wb.dirty {
                break;
            }
            assert!(Instant::now() < save_dl, "Host save did not clear Guest dirty after InsertRows");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!guest.wb.dirty);
        assert!(guest.host_receipt_covers_workbook());

        // Part B: Connected Guest makes a fresh shared style edit while Host's watermark ack is
        // in flight (`has_unconfirmed_guest_edits() == true`): `tick_recovery` MUST defer during
        // the short 5s grace window (both active and parked), and MUST immediately fall back to
        // AutoRecover once the edit ages past grace (`>= 5s`, stalled Host) or `room_lost == true`.
        // Pause Host's reader thread for Guest deterministically via an unpolled host-arbitrated
        // SheetFilter meta op so localhost TCP loopback cannot race the ack before `tick_recovery`.
        let _ = guest.net.as_ref().unwrap().broadcast_sheet_meta(
            0,
            sheetcore::sync::SheetMetaKind::SheetFilter {
                before: None,
                after: None,
                before_hidden: None,
                after_hidden: None,
                after_adv: None,
            },
        );
        guest.sel = (1, 0);
        guest.sel_end = (1, 0);
        guest.apply_style(|st| st.bold = true);
        assert!(
            guest.net.as_ref().unwrap().has_unconfirmed_guest_edits(),
            "guest style edit must remain unconfirmed while Host has not acknowledged watermark"
        );
        assert!(guest.only_shared_cell_edits());
        guest.app.recovery_last_tick = Instant::now() - Duration::from_secs(300);
        guest.tick_recovery(&ctx);
        assert!(
            guest.app.recovery_inflight_gen.is_empty(),
            "active connected Guest must defer AutoRecover during fresh in-flight ack grace"
        );
        assert!(
            guest.tasks.guest_unconfirmed_since.is_some(),
            "grace deferral must record the first unconfirmed edit timestamp"
        );

        // Park the collab tab on Guest and verify parked Guest tab also defers during ack grace.
        let collab_tab = guest.workspace.active_tab;
        let collab_uid = guest.doc_uid;
        guest.open_in_new_tab(PathBuf::new());
        guest.app.recovery_last_tick = Instant::now() - Duration::from_secs(300);
        guest.tick_recovery(&ctx);
        assert!(
            guest.app.recovery_inflight_gen.is_empty(),
            "parked connected Guest must defer AutoRecover during fresh in-flight ack grace"
        );

        let drain_guest_recovery = |guest: &mut SheetApp| {
            let rec_dl = Instant::now() + Duration::from_secs(15);
            while !guest.app.recovery_inflight_gen.is_empty() {
                guest.tick_recovery(&ctx);
                assert!(Instant::now() < rec_dl, "guest recovery write timed out");
                std::thread::sleep(Duration::from_millis(5));
            }
        };

        // Continuous typing against a stalled Host MUST NOT starve AutoRecover: once
        // `guest_unconfirmed_since` ages >= 5s, a fresh 0ms `last_edit` still fires AutoRecover!
        guest.switch_tab(collab_tab);
        guest.tasks.guest_unconfirmed_since = Some(Instant::now() - Duration::from_secs(6));
        guest.tasks.last_edit = Some(Instant::now());
        guest.app.recovery_last_tick = Instant::now() - Duration::from_secs(300);
        guest.tick_recovery(&ctx);
        assert_eq!(
            guest.app.recovery_inflight_gen.keys().copied().collect::<Vec<_>>(),
            vec![collab_uid],
            "continuous fresh edits once guest_unconfirmed_since >= 5s must still trigger AutoRecover"
        );
        drain_guest_recovery(&mut guest);

        // Once Host catches up and confirms the Guest's edits, `guest_unconfirmed_since` MUST reset.
        let confirm_dl = Instant::now() + Duration::from_secs(15);
        loop {
            host.poll_net();
            guest.poll_net();
            guest.tick_recovery(&ctx);
            if !guest.net.as_ref().unwrap().has_unconfirmed_guest_edits()
                && guest.tasks.guest_unconfirmed_since.is_none()
            {
                break;
            }
            assert!(
                Instant::now() < confirm_dl,
                "Host confirmation did not clear unconfirmed flag and guest_unconfirmed_since"
            );
            std::thread::sleep(Duration::from_millis(5));
        }

        // Re-arm a fresh unconfirmed edit while Host is paused, then verify snapshot replay
        // (`in_snapshot`) and every rejoin outbox (`rejoin_outbox`, `rejoin_style_outbox`,
        // `rejoin_merge_outbox`) NEVER defer AutoRecover even on a 0ms fresh edit.
        let _ = guest.net.as_ref().unwrap().broadcast_sheet_meta(
            0,
            sheetcore::sync::SheetMetaKind::SheetFilter {
                before: None,
                after: None,
                before_hidden: None,
                after_hidden: None,
                after_adv: None,
            },
        );
        guest.sel = (1, 0);
        guest.sel_end = (1, 0);
        guest.apply_style(|st| st.italic = true);
        assert!(guest.net.as_ref().unwrap().has_unconfirmed_guest_edits());
        assert!(guest.only_shared_cell_edits());
        guest.app.recovery_last_tick = Instant::now() - Duration::from_secs(300);
        guest.tick_recovery(&ctx);
        assert!(
            guest.app.recovery_inflight_gen.is_empty(),
            "fresh unconfirmed edit after Host confirmation reset must start a new grace window"
        );
        assert!(guest.tasks.guest_unconfirmed_since.is_some());

        // (1) `in_snapshot = true` must NOT defer
        guest.doc.collab.in_snapshot = true;
        guest.doc_gen = guest.doc_gen.wrapping_add(1);
        guest.doc.collab.shared_cell_generation = Some((collab_uid, guest.doc_gen));
        guest.tasks.guest_unconfirmed_since = Some(Instant::now());
        guest.tasks.last_edit = Some(Instant::now());
        guest.app.recovery_last_tick = Instant::now() - Duration::from_secs(300);
        guest.tick_recovery(&ctx);
        assert_eq!(
            guest.app.recovery_inflight_gen.keys().copied().collect::<Vec<_>>(),
            vec![collab_uid],
            "in_snapshot Guest must not defer AutoRecover"
        );
        drain_guest_recovery(&mut guest);
        guest.doc.collab.in_snapshot = false;

        // (2) `rejoin_outbox.is_some()` must NOT defer
        guest.doc.collab.rejoin_outbox = Some((collab_uid, Vec::new()));
        guest.doc_gen = guest.doc_gen.wrapping_add(1);
        guest.doc.collab.shared_cell_generation = Some((collab_uid, guest.doc_gen));
        guest.tasks.guest_unconfirmed_since = Some(Instant::now());
        guest.tasks.last_edit = Some(Instant::now());
        guest.app.recovery_last_tick = Instant::now() - Duration::from_secs(300);
        guest.tick_recovery(&ctx);
        assert_eq!(
            guest.app.recovery_inflight_gen.keys().copied().collect::<Vec<_>>(),
            vec![collab_uid],
            "Guest with pending rejoin_outbox must not defer AutoRecover"
        );
        drain_guest_recovery(&mut guest);
        guest.doc.collab.rejoin_outbox = None;

        // (3) `!rejoin_style_outbox.is_empty()` must NOT defer
        guest.doc.collab.rejoin_style_outbox.push(crate::cell_shift::RejoinStyleEntry {
            doc_uid: collab_uid,
            coord: Default::default(),
            sheet: 0,
            items: Vec::new(),
        });
        guest.doc_gen = guest.doc_gen.wrapping_add(1);
        guest.doc.collab.shared_cell_generation = Some((collab_uid, guest.doc_gen));
        guest.tasks.guest_unconfirmed_since = Some(Instant::now());
        guest.tasks.last_edit = Some(Instant::now());
        guest.app.recovery_last_tick = Instant::now() - Duration::from_secs(300);
        guest.tick_recovery(&ctx);
        assert_eq!(
            guest.app.recovery_inflight_gen.keys().copied().collect::<Vec<_>>(),
            vec![collab_uid],
            "Guest with pending rejoin_style_outbox must not defer AutoRecover"
        );
        drain_guest_recovery(&mut guest);
        guest.doc.collab.rejoin_style_outbox.clear();

        // (4) `!rejoin_merge_outbox.is_empty()` must NOT defer
        guest.doc.collab.rejoin_merge_outbox.push(crate::cell_shift::RejoinMergeEntry {
            doc_uid: collab_uid,
            coord: Default::default(),
            sheet: 0,
            rect: (0, 0, 0, 1),
            before_present: false,
            on: true,
        });
        guest.doc_gen = guest.doc_gen.wrapping_add(1);
        guest.doc.collab.shared_cell_generation = Some((collab_uid, guest.doc_gen));
        guest.tasks.guest_unconfirmed_since = Some(Instant::now());
        guest.tasks.last_edit = Some(Instant::now());
        guest.app.recovery_last_tick = Instant::now() - Duration::from_secs(300);
        guest.tick_recovery(&ctx);
        assert_eq!(
            guest.app.recovery_inflight_gen.keys().copied().collect::<Vec<_>>(),
            vec![collab_uid],
            "Guest with pending rejoin_merge_outbox must not defer AutoRecover"
        );
        drain_guest_recovery(&mut guest);
        guest.doc.collab.rejoin_merge_outbox.clear();

        // If Guest disconnects (`room_lost = true`), even a 0ms-old edit MUST trigger AutoRecover!
        guest.doc.collab.room_lost = true;
        guest.doc_gen = guest.doc_gen.wrapping_add(1);
        guest.doc.collab.shared_cell_generation = Some((collab_uid, guest.doc_gen));
        guest.tasks.guest_unconfirmed_since = Some(Instant::now());
        guest.tasks.last_edit = Some(Instant::now());
        guest.app.recovery_last_tick = Instant::now() - Duration::from_secs(300);
        guest.tick_recovery(&ctx);
        assert_eq!(
            guest.app.recovery_inflight_gen.keys().copied().collect::<Vec<_>>(),
            vec![collab_uid],
            "disconnected Guest (room_lost) must immediately trigger AutoRecover even on fresh edit"
        );
        drain_guest_recovery(&mut guest);

        // Unblock Host's pending meta request cleanly before closing rooms.
        host.poll_net();
        guest.leave_session();
        host.leave_session();

        // Part C: Host with healthy autosave + active in-flight save (`tasks.saving.is_some()`,
        // which cleared `autosave_dirty_since = None`) and stale `last_edit` gets a concurrent
        // dirty edit -> must start a fresh backstop window instead of firing redundant recovery,
        // while still honoring `autosave_retry_at` and backstop expiry.
        let solo_path = env.path("host_inflight_save.xlsx");
        sheetcore::xlsx::save_atomic(&solo_path, &seed).unwrap();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.has_open_workbook = true;
        app.workspace.show_start = false;
        app.app.prefs.autorecover = true;
        app.app.prefs.autorecover_secs = 10;
        app.app.autosave = true;
        app.app.prefs.autosave = true;
        app.wb = sheetcore::xlsx::load(&solo_path).unwrap();
        let solo_uid = app.doc_uid;

        let (resume_tx, gate_rx) = std::sync::mpsc::channel::<()>();
        app.wb.sheets[0].set(
            0,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Number(50.0),
                formula: None,
            },
        );
        app.wb.dirty = true;
        app.tasks.last_edit = Some(Instant::now() - Duration::from_secs(30));
        app.tasks.start_save_checked(
            &mut app.wb,
            solo_path.clone(),
            None,
            Some(app.doc_gen),
            None,
            move |_| {
                let _ = gate_rx.recv_timeout(Duration::from_secs(20));
                None
            },
        );
        assert!(app.tasks.saving.is_some());
        assert!(app.tasks.autosave_dirty_since.is_none());

        // Concurrent edit arrives while the healthy save is in flight (with stale `last_edit`).
        app.wb.sheets[0].set(
            0,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Number(51.0),
                formula: None,
            },
        );
        app.wb.dirty = true;
        app.doc_gen = app.doc_gen.wrapping_add(1);
        app.app.recovery_last_tick = Instant::now() - Duration::from_secs(300);
        app.tick_recovery(&ctx);
        assert!(
            app.app.recovery_inflight_gen.is_empty(),
            "in-flight healthy autosave must defer redundant AutoRecover for concurrent dirty wave"
        );
        assert!(app.tasks.autosave_dirty_since.is_some());

        // If that concurrent dirty wave ages >= tab_interval without completing, backstop fires!
        app.tasks.autosave_dirty_since = Some(Instant::now() - Duration::from_secs(15));
        app.app.recovery_last_tick = Instant::now() - Duration::from_secs(300);
        app.tick_recovery(&ctx);
        assert_eq!(
            app.app.recovery_inflight_gen.keys().copied().collect::<Vec<_>>(),
            vec![solo_uid],
            "stalled concurrent dirty wave >= tab_interval must still trigger AutoRecover backstop"
        );
        let _ = resume_tx.send(());
        let drain_dl = Instant::now() + Duration::from_secs(15);
        while app.tasks.saving.is_some() || !app.app.recovery_inflight_gen.is_empty() {
            app.poll_save();
            app.tick_recovery(&ctx);
            assert!(Instant::now() < drain_dl);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn async_orphan_scan_is_non_blocking_discovers_dead_preserves_live_and_cleans_up() {
        let _env = crate::test_env::TestEnv::new("recovery-async-orphan-scan");
        let ctx = egui::Context::default();

        // 1. Seed a live current-PID draft (must be preserved, never flagged as orphan)
        //    AND a dead-PID orphan draft with an incremental WAL edit!
        let mut live_wb = Workbook::new_blank();
        live_wb.sheet_mut(0).set(
            0,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Text("live-session".into()),
                formula: None,
            },
        );
        let live_entry = recovery::build_entry(70_001, "live.xlsx", None, false);
        recovery::write_recovery_snapshot(&live_entry, &live_wb).unwrap();

        let worker = recovery::RecoveryWorker::new(None);
        let mut dead_wb = Workbook::new_blank();
        dead_wb.sheet_mut(0).set(
            0,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Number(10.0),
                formula: None,
            },
        );
        let dead_entry = recovery::RecoveryEntry {
            token: recovery::make_token(0, 70_002),
            title: "crashed-wal.xlsx".into(),
            original_path: None,
            saved_unix_secs: 1_700_000_000,
            pid: 0,
            doc_uid: 70_002,
            backup_draft_id: None,
            ext: "xlsx".into(),
        };
        assert!(worker.enqueue_save(dead_entry.clone(), dead_wb.clone(), 1));
        let dl0 = Instant::now() + Duration::from_secs(10);
        while worker.poll_results().is_empty() {
            assert!(Instant::now() < dl0);
            std::thread::sleep(Duration::from_millis(2));
        }
        dead_wb.sheet_mut(0).set(
            0,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Number(420.0),
                formula: None,
            },
        );
        let mut dead_entry_t2 = dead_entry.clone();
        dead_entry_t2.saved_unix_secs = 1_700_000_123;
        assert!(worker.enqueue_save(dead_entry_t2, dead_wb, 2));
        let dl1 = Instant::now() + Duration::from_secs(10);
        while worker.poll_results().is_empty() {
            assert!(Instant::now() < dl1);
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(dead_entry.wal_path().is_file(), "second tick must produce incremental .wal");
        drop(worker);

        // 2. Kick off async startup scan on a fresh app (simulating cold start on home page
        //    with has_open_workbook == false) and verify non-blocking dispatch + completion.
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.has_open_workbook = false;
        app.app.recovery_scan.start_startup_scan(&ctx);
        assert!(
            app.app.recovery_orphans.is_empty(),
            "start_startup_scan must return immediately without synchronously populating orphans"
        );
        assert!(app.app.recovery_scan.is_pending());

        let dl2 = Instant::now() + Duration::from_secs(10);
        while app.app.recovery_scan.is_pending() {
            app.tick_recovery(&ctx);
            assert!(Instant::now() < dl2, "async startup orphan scan timed out");
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(app.app.recovery_orphans.len(), 1);
        assert_eq!(app.app.recovery_orphans[0].token, dead_entry.token);
        assert_eq!(
            app.app.recovery_orphans[0].saved_unix_secs,
            1_700_000_123,
            "orphan scan must surface latest valid WAL frame timestamp"
        );
        assert!(app.app.backup_center.open, "startup orphan discovery must open Backup Center");
        assert_eq!(
            app.app.backup_center.ui_state.active_tab,
            crate::backup_center::types::BackupCenterTab::CrashRecovery
        );
        assert!(
            live_entry.snapshot_path().is_file() && live_entry.meta_path().is_file(),
            "live current-PID draft must remain untouched"
        );

        // 3. Restoring the discovered WAL-backed orphan replays WAL value 420.0 and cleans up!
        app.app.recovery_open =
            Some(PendingRestore::start(app.app.recovery_orphans[0].clone(), None, ctx.clone()).unwrap());
        let dl3 = Instant::now() + Duration::from_secs(10);
        while app.app.recovery_open.is_some() {
            app.tick_recovery(&ctx);
            assert!(Instant::now() < dl3, "WAL-backed orphan restore timed out");
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(app.wb.sheets[0].value(0, 0), sheetcore::Value::Number(420.0));
        assert!(app.app.recovery_orphans.is_empty());
        assert!(!dead_entry.snapshot_path().exists() && !dead_entry.wal_path().exists());

        // 4. `open_backup_center` schedules async refresh without blocking UI thread.
        app.open_backup_center(Some(crate::backup_center::types::BackupCenterTab::CrashRecovery));
        assert!(app.app.recovery_scan.is_pending());
        let dl4 = Instant::now() + Duration::from_secs(10);
        while app.app.recovery_scan.is_pending() {
            app.tick_recovery(&ctx);
            assert!(Instant::now() < dl4, "async backup center refresh timed out");
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(app.app.recovery_orphans.is_empty());

        recovery::remove_entry(&live_entry);
        recovery::remove_for_doc(app.doc_uid);
    }
}

#[cfg(test)]
#[test]
fn recovery_rejects_all_hidden_sheets_without_retiring_the_copy() {
    let _env = crate::test_env::TestEnv::new("missing-visible-restore");
    _env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let before = app.doc_uid;
    let book = Workbook::new_blank();
    let entry = recovery::build_entry(2777, "no-visible-restore", None, false);
    recovery::write_recovery_snapshot(&entry, &book).unwrap();
    let path = entry.snapshot_path();
    crate::command_target_tests::hide_only_sheet(&path);
    let bytes = std::fs::read(&path).unwrap();
    assert!(sheetcore::xlsx::load(&path).unwrap().sheets.iter().all(|s| s.is_hidden()));
    app.app.recovery_open = Some(PendingRestore::start(entry, None, ctx.clone()).unwrap());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while app.app.recovery_open.is_some() {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(std::time::Duration::from_millis(3));
        app.poll_restore();
    }
    assert!(app.status.contains("没有可见工作表") || app.status.contains("no visible worksheets"), "{}", app.status);
    assert_eq!(app.doc_uid, before);
    assert_eq!(app.undo.depth(), (0, 0));
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
}

#[cfg(test)]
#[test]
fn restored_workbook_uses_its_saved_visible_target_before_the_first_edit() {
    use sheetcore::{Cell, Value, model::{Sheet, SheetVisibility}, xlsx};
    let env = crate::test_env::TestEnv::new("restore-visible-target");
    env.sc("SC_AUTO_SHARE", "0");
    for (n, (first, active)) in [
        (SheetVisibility::Visible, 0usize), (SheetVisibility::Visible, 1),
        (SheetVisibility::Hidden, 1), (SheetVisibility::VeryHidden, 1),
    ].into_iter().enumerate() {
        let ctx = egui::Context::default();
        let mut a = SheetApp::new_with_context(&ctx, None);
        a.workspace.has_open_workbook = true;
        a.workspace.show_start = false;
        a.app.autosave = false;
        a.app.prefs.autorecover = false;
        a.app.prefs.backup_enabled = false;
        a.app.prefs.local_history = false;
        a.app.prefs.name_onboarded = true;
        a.doc.collab.auto_share = false;
        let mut book = Workbook::new_blank();
        book.sheets.push(Sheet::new("Public"));
        book.sheet_mut(0).set_visibility(first);
        book.active_sheet = Some(active);
        book.active_sheet_dirty = true;
        for (si, value) in [(0, 11.), (1, 22.)] {
            book.sheet_mut(si).set(0, 0, Cell { value: Value::Number(value), formula: None });
        }
        let entry = recovery::build_entry(2700 + n as u64, "restore-view", None, false);
        recovery::write_recovery_snapshot(&entry, &book).unwrap();
        let source = xlsx::load(&entry.snapshot_path()).unwrap();
        assert_eq!(source.active_sheet.unwrap_or(0), active);
        assert_eq!(source.sheet(0).is_hidden(), first != SheetVisibility::Visible);
        assert_eq!(source.sheet(0).very_hidden, first == SheetVisibility::VeryHidden);
        let pending = PendingRestore::start(entry, None, ctx.clone()).unwrap();
        let intended = pending.uid;
        a.app.recovery_open = Some(pending);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while a.app.recovery_open.is_some() {
            assert!(std::time::Instant::now() < deadline, "{}", a.status);
            std::thread::sleep(std::time::Duration::from_millis(3));
            a.poll_restore();
        }
        let check = |app: &SheetApp| {
            assert_eq!(app.doc_uid, intended, "{}", app.status);
            assert_eq!(app.sheet_idx, active, "{first:?}");
            assert!(!app.wb.sheet(app.sheet_idx).is_hidden());
            assert_eq!(app.wb.sheet(app.sheet_idx).value(0, 0), Value::Number([11., 22.][active]));
            assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(11.));
            assert_eq!(app.wb.sheet(0).is_hidden(), source.sheet(0).is_hidden());
        };
        check(&a);
        let mut frame = eframe::Frame::_new_kittest();
        let _ = ctx.run(egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1200., 800.))),
            ..Default::default()
        }, |ctx| eframe::App::update(&mut *a, ctx, &mut frame));
        check(&a);
        assert!(a.wb.dirty);
        assert_eq!(a.sel, (0, 0));
        a.begin_edit(Some("33".into()));
        assert!(a.commit_edit(None), "{}", a.status);
        assert_eq!(a.wb.sheet(active).value(0, 0), Value::Number(33.));
        assert_eq!(a.wb.sheet(1 - active).value(0, 0), Value::Number([22., 11.][active]));
        assert!(a.apply_undo(false));
        check(&a);
    }
}

// Exercise the production worker and foreground handoff without opening a desktop window.
#[cfg(test)]
#[cfg(windows)]
#[test]
fn restore_783_keeps_orphan_on_a_busy_index_and_can_retry_into_a_second_recovery() {
    use crate::test_env::FixtureSheets as _;
    use sheetcore::{Cell, Value};
    use std::{
        fs,
        os::windows::fs::OpenOptionsExt,
        time::{Duration, Instant},
    };
    let env = crate::test_env::TestEnv::new("m3-panel-783");
    env.sc("SC_AUTO_SHARE", "0");
    let _lang = env.chinese_controls();
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.doc.collab.auto_share = false;
    app.app.autosave = false;
    app.app.prefs.autorecover = false;
    let before = app.doc_uid;
    let mut src = recovery::build_entry(1901, "账表", None, false);
    src.pid = 0;
    src.token = recovery::make_token(0, src.doc_uid);
    let mut cache = std::collections::HashMap::new();
    let mut seq = 0;
    let mut b = Workbook::new_blank();
    let mut checkpoint = |n, full| {
        if full {
            cache.clear();
        }
        b.fixture_sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Number(n),
                formula: None,
            },
        );
        recovery::write_recovery_checkpoint_owned(&src, b.clone(), &mut cache, &mut seq).unwrap();
    };
    checkpoint(11., false);
    let base = fs::read(src.snapshot_path()).unwrap();
    checkpoint(22., false);
    let stale = fs::File::options()
        .read(true)
        .share_mode(3)
        .open(src.wal_path())
        .unwrap();
    checkpoint(11., true);
    drop(stale);
    assert!(src.wal_path().is_file());
    assert_eq!(fs::read(src.snapshot_path()).unwrap(), base);
    let wal = fs::read(src.wal_path()).unwrap();
    let index = fs::read(src.meta_path()).unwrap();
    app.app.recovery_orphans = vec![src.clone()];
    let submit = |a: &mut SheetApp| {
        let pending = PendingRestore::start(src.clone(), None, ctx.clone()).unwrap();
        let uid = pending.uid;
        a.app.recovery_open = Some(pending);
        let deadline = Instant::now() + Duration::from_secs(20);
        if a.editor.dv_alert.is_some() {
            let waiting = recovery::build_entry(uid, "账表", None, false);
            while !waiting.meta_path().is_file() {
                assert!(
                    Instant::now() < deadline,
                    "successor not published before foreground check"
                );
                std::thread::sleep(Duration::from_millis(3));
            }
            assert!(waiting.snapshot_path().is_file() && waiting.wal_path().is_file());
        }
        while a.app.recovery_open.is_some() {
            assert!(Instant::now() < deadline);
            a.poll_restore();
            std::thread::sleep(Duration::from_millis(3));
        }
        uid
    };
    let guard = fs::File::options()
        .read(true)
        .share_mode(0)
        .open(src.meta_path())
        .unwrap();
    let rejected = submit(&mut app);
    drop(guard);
    assert_eq!(app.doc_uid, before);
    assert_ne!(app.doc_uid, rejected);
    assert_eq!(app.app.recovery_orphans.len(), 1);
    assert_eq!(app.app.recovery_orphans[0].token, src.token);
    assert!(app.status.contains("保留") || app.status.contains("retained"));
    assert_eq!(fs::read(src.meta_path()).unwrap(), index);
    assert_eq!(fs::read(src.wal_path()).unwrap(), wal);
    assert_eq!(fs::read(src.snapshot_path()).unwrap(), base);
    // Even after successful publication, a blocked foreground edit must prevent retiring the orphan.
    app.editor.dv_alert = Some(DvAlert {
        target: None,
        draft: None,
        r: 0,
        c: 0,
        buf: "99".into(),
        info_only: false,
        fill_selection: false,
        title: "警告".into(),
        msg: "超范围".into(),
    });
    let blocked = submit(&mut app);
    let unused = recovery::build_entry(blocked, "账表", None, false);
    assert_eq!(app.doc_uid, before);
    assert_eq!(app.app.recovery_orphans.len(), 1);
    assert_eq!(fs::read(src.meta_path()).unwrap(), index);
    assert_eq!(fs::read(src.wal_path()).unwrap(), wal);
    assert_eq!(fs::read(src.snapshot_path()).unwrap(), base);
    assert!(!unused.meta_path().exists() && !unused.wal_path().exists() && !unused.snapshot_path().exists());
    assert_eq!(app.editor.dv_alert.take().unwrap().buf, "99");
    let retry = submit(&mut app);
    assert_ne!(before, retry);
    assert_eq!(app.doc_uid, retry);
    assert!(app.wb.dirty);
    assert!(app.app.recovery_orphans.is_empty());
    assert!(!src.meta_path().exists());
    assert_eq!(app.wb.sheets[0].value(0, 0), Value::Number(11.));
    let next = recovery::build_entry(retry, "账表", None, false);
    assert!(next.meta_path().is_file());
    let recovery::LoadRecoveryOutcome::Ready(twice) = recovery::load_recovery_workbook(&next, None).unwrap()
    else {
        panic!("unexpected restore result")
    };
    assert_eq!(fs::read(next.wal_path()).unwrap(), wal);
    assert_eq!(fs::read(next.snapshot_path()).unwrap(), base);
    assert!(
        fs::read_to_string(next.meta_path())
            .unwrap()
            .lines()
            .any(|l| l == "wal_epoch=2")
    );
    assert_eq!(twice.sheets[0].value(0, 0), Value::Number(11.));
}

#[cfg(all(test, windows))]
#[test]
fn o13_restore_773_retains_a_changed_or_busy_source_after_the_successor_was_published() {
    use crate::test_env::{FixtureSheets, TestEnv};
    use std::{
        fs,
        os::windows::fs::OpenOptionsExt,
        time::{Duration, Instant},
    };
    let env = TestEnv::new("o13-late-source");
    env.sc("SC_AUTO_SHARE", "0");
    for mode in 0..3 {
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.app.autosave = false;
        app.app.prefs.autorecover = false;
        app.app.prefs.backup_enabled = false;
        let mut wb = Workbook::new_blank();
        wb.fixture_sheet_mut(0).set(
            0,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Number(42.),
                formula: None,
            },
        );
        let mut source = recovery::build_entry(3300 + mode, "before", None, false);
        source.pid = 0;
        source.token = recovery::make_token(0, source.doc_uid);
        recovery::write_recovery_snapshot(&source, &wb).unwrap();
        app.app.recovery_orphans = vec![source.clone()];
        let pending = PendingRestore::start(source.clone(), None, ctx.clone()).unwrap();
        let next = recovery::build_entry(pending.uid, "before", None, false);
        let start = Instant::now();
        while !next.meta_path().is_file() {
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "new recovery file not ready"
            );
            std::thread::sleep(Duration::from_millis(3));
        }
        if mode == 1 {
            // A later provenance edit. Keep the same uid and same snapshot.
            let text = fs::read_to_string(source.meta_path()).unwrap();
            let newer = text.replace("title=before\n", "title=updated\n");
            assert_ne!(newer, text);
            fs::write(source.meta_path(), newer).unwrap();
        }
        let pin = (mode == 2).then(|| {
            fs::File::options()
                .read(true)
                .share_mode(3)
                .open(source.meta_path())
                .unwrap()
        });
        let index = fs::read(source.meta_path()).unwrap();
        let payload = fs::read(source.snapshot_path()).unwrap();
        app.app.recovery_open = Some(pending);
        while app.app.recovery_open.is_some() {
            assert!(start.elapsed() < Duration::from_secs(20));
            app.poll_restore();
            std::thread::sleep(Duration::from_millis(3));
        }
        drop(pin);
        assert_eq!(app.doc_uid, next.doc_uid);
        assert!(app.wb.path.is_none() && app.wb.dirty);
        assert_eq!(app.wb.sheet(0).value(0, 0), sheetcore::Value::Number(42.));
        assert!(next.meta_path().is_file() && next.snapshot_path().is_file());
        assert_eq!(fs::read(next.snapshot_path()).unwrap(), payload);
        if mode == 0 {
            assert!(app.app.recovery_orphans.is_empty());
            assert!(!source.meta_path().exists() && !source.snapshot_path().exists());
        } else {
            assert_eq!(fs::read(source.meta_path()).unwrap(), index);
            assert_eq!(fs::read(source.snapshot_path()).unwrap(), payload);
            assert_eq!(app.app.recovery_orphans.len(), 1);
            assert!(
                app.app
                    .backup_center
                    .last_feedback_for_test()
                    .is_some_and(|(_, err)| err)
            );
        }
    }
}

#[cfg(test)]
mod m5p2c_o_recovery;
