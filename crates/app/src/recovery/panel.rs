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
    let target_uid = app.doc_uid;
    let gen_before = app.doc_gen;
    app.apply_backup_host_effects(
        &ctx,
        vec![crate::backup_center::BackupHostEffect::RestoreReplaceInMemory {
            doc_uid: target_uid,
            book: Box::new(restored_book),
            pre_restore_snap_id: "pre-1".into(),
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
    Ready(Workbook),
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
        let mut wb = if sheetcore::crypto::needs_password(&path) {
            let Some(pw) = password.filter(|p| !p.is_empty()) else {
                return Ok(RestoreOutcome::Password(String::new()));
            };
            match sheetcore::xlsx::load_with_password(&path, pw) {
                Ok(wb) => wb,
                Err(e) => return Ok(RestoreOutcome::Password(format!("解密失败：{e:#}"))),
            }
        } else {
            sheetcore::xlsx::load(&path)?
        };
        anyhow::ensure!(!wb.load_incomplete, "恢复副本未能完整读取，已保留原草稿");
        sheetcore::xlsx::detach_as_base_package(&mut wb, &path)?;
        super::publish_successor(entry, std::process::id(), uid)?;
        wb.dirty = true;
        Ok(RestoreOutcome::Ready(wb))
    }
}

impl SheetApp {
    pub(crate) fn tick_recovery(&mut self, ctx: &egui::Context) {
        self.poll_restore();
        if let Some(worker) = self.app.recovery_worker.as_ref() {
            for res in worker.poll_results() {
                if self.app.recovery_inflight_gen.get(&res.doc_uid).copied() != Some(res.doc_gen) {
                    continue;
                }
                self.app.recovery_inflight_gen.remove(&res.doc_uid);
                match res.err {
                    None => {
                        self.app.recovery_saved_gen.insert(res.doc_uid, res.doc_gen);
                    }
                    Some(e) => {
                        self.status = format!("自动恢复草稿未写入，本轮修改仍需保存：{e}");
                    }
                }
            }
        }
        if !self.app.prefs.autorecover || !self.workspace.has_open_workbook {
            return;
        }
        #[cfg(test)]
        if !recovery::recovery_dir().starts_with(crate::test_env::run_root()) {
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
        let active_needs_snapshot = needs_snapshot(
            self.doc_uid, self.doc_gen, self.wb.dirty, self.tasks.open_rx.is_some(),
        );
        if !active_needs_snapshot
            && !self.workspace.tabs.iter().any(|tab| {
                matches!(tab, TabSlot::Parked(doc)
                if needs_snapshot(doc.core.doc_uid, doc.core.doc_gen, doc.core.wb.dirty, doc.core.tasks.open_rx.is_some()))
            })
        {
            return;
        }
        // Compute cell volume across ONLY the tabs that actually need a recovery snapshot so a
        // clean 30MB active tab never throttles a small dirty parked tab (and vice versa).
        let mut dirty_cells: usize = 0;
        let mut dirty_tab_opening_or_saving = false;
        if active_needs_snapshot {
            dirty_cells = dirty_cells.saturating_add(self.wb.sheets.iter().map(|s| s.len()).sum::<usize>());
            dirty_tab_opening_or_saving |= self.tasks.saving.is_some() || self.tasks.open_rx.is_some();
        }
        for tab in &self.workspace.tabs {
            let TabSlot::Parked(doc) = tab else { continue };
            if needs_snapshot(doc.core.doc_uid, doc.core.doc_gen, doc.core.wb.dirty, doc.core.tasks.open_rx.is_some()) {
                dirty_cells = dirty_cells.saturating_add(doc.core.wb.sheets.iter().map(|s| s.len()).sum::<usize>());
                dirty_tab_opening_or_saving |= doc.core.tasks.saving.is_some() || doc.core.tasks.open_rx.is_some();
            }
        }
        let mut interval =
            std::time::Duration::from_secs(u64::from(self.app.prefs.autorecover_secs.clamp(10, 3600)));
        if dirty_cells >= 100_000 {
            // Large workbooks (e.g. 30MB / 100k+ cells) take multiple seconds to zip and clone
            // heavily; enforce a sensible 3-minute floor so AutoRecover never causes 1-minute stalls.
            interval = interval.max(std::time::Duration::from_secs(180));
        }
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
        self.app.recovery_last_tick = std::time::Instant::now();
        let mut jobs: Vec<(u64, String, Option<PathBuf>, Workbook, u64)> = Vec::new();
        if active_needs_snapshot {
            jobs.push((
                self.doc_uid,
                self.tab_title(self.workspace.active_tab),
                self.wb.path.clone(),
                self.wb.clone(),
                self.doc_gen,
            ));
        }
        for tab in &self.workspace.tabs {
            let TabSlot::Parked(doc) = tab else { continue };
            if needs_snapshot(doc.core.doc_uid, doc.core.doc_gen, doc.core.wb.dirty, doc.core.tasks.open_rx.is_some()) {
                jobs.push((
                    doc.core.doc_uid,
                    doc.title.clone(),
                    doc.core.wb.path.clone(),
                    doc.core.wb.clone(),
                    doc.core.doc_gen,
                ));
            }
        }
        let worker = self
            .app.recovery_worker
            .get_or_insert_with(|| recovery::RecoveryWorker::new(Some(ctx.clone())));
        for (uid, title, orig, wb, doc_gen_now) in jobs {
            let entry = recovery::build_entry(uid, &title, orig.as_deref(), wb.has_vba);
            if worker.enqueue_save(entry, wb, doc_gen_now) {
                self.app.recovery_inflight_gen.insert(uid, doc_gen_now);
            } else {
                self.app.recovery_worker = None;
                self.app.recovery_inflight_gen.clear();
                self.status = "自动恢复线程中断，稍后重试".into();
                ctx.request_repaint_after(interval);
                break;
            }
        }
    }

    fn poll_restore(&mut self) {
        let Some(pending) = &self.app.recovery_open else {
            return;
        };
        let result = match pending.rx.try_recv() {
            Ok(result) => result,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(_) => Err(anyhow::anyhow!("恢复读取线程已中断")),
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
                let msg = format!("无法读取恢复副本（已保留草稿）：{error:#}");
                self.status = msg.clone();
                if from_backup_center {
                    self.app.backup_center.reopen_crash_error(msg);
                }
            }
            Ok(RestoreOutcome::Ready(wb)) => {
                if !self.finish_pending_edit() {
                    recovery::remove_for_doc(uid);
                    return;
                }
                self.open_in_new_tab(PathBuf::new());
                self.doc_uid = uid;
                self.wb = wb;
                self.workspace.wb_epoch = self.workspace.wb_epoch.wrapping_add(1);
                self.doc_gen = self.doc_gen.wrapping_add(1);
                self.app.recovery_orphans.retain(|o| o.token != entry.token);
                recovery::remove_entry(&entry);
                self.app.recovery_pw = None;
                self.on_workbook_recovered_audit(entry.original_path.as_deref());
                self.recalc_all_and_deps_adaptive();
                self.set_notice(NoticeBanner {
                    level: NoticeLevel::Info,
                    title: format!("已恢复「{}」", entry.title),
                    detail: "当前已作为未保存副本打开，请核对内容后点击「另存为」保存到正式位置。"
                        .into(),
                    actions: vec![("另存为".into(), NoticeAction::SaveAs)],
                    tag: Some("recovered"),
                    target_doc_uid: Some(uid),
                });
            }
        }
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
        let count_pill = (draft_count > 0).then(|| format!("{draft_count} 份"));

        let compact_accent_btn = |ui: &mut egui::Ui, label: &str| -> egui::Response {
            let font = ui_kit::medium_in(ui.ctx(), ui_kit::T_BODY);
            let galley = ui
                .painter()
                .layout_no_wrap(label.to_owned(), font, Color32::PLACEHOLDER);
            let (rect, resp) = ui.allocate_exact_size(
                Vec2::new((galley.size().x + 22.0).max(68.0), 26.0),
                Sense::click(),
            );
            if resp.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            let hov_t = ui_kit::anim_hover(ui.ctx(), resp.id.with("rec_acc"), resp.hovered());
            let fill = if resp.is_pointer_button_down_on() {
                pal.accent_hover.gamma_multiply(0.9)
            } else {
                ui_kit::lerp_color(pal.accent, pal.accent_hover, hov_t)
            };
            ui.painter().rect_filled(rect, 5.0, fill);
            let pos = Align2::CENTER_CENTER
                .anchor_size(rect.center(), galley.size())
                .min;
            ui.painter()
                .galley_with_override_text_color(pos, galley, pal.on_accent());
            ui_kit::focus_ring(ui, &resp, rect, 5.0);
            resp
        };

        let compact_sec_btn = |ui: &mut egui::Ui, label: &str| -> egui::Response {
            let font = FontId::proportional(ui_kit::T_BODY);
            let galley = ui
                .painter()
                .layout_no_wrap(label.to_owned(), font, Color32::PLACEHOLDER);
            let (rect, resp) = ui.allocate_exact_size(
                Vec2::new((galley.size().x + 20.0).max(56.0), 26.0),
                Sense::click(),
            );
            if resp.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            let hov_t = ui_kit::anim_hover(ui.ctx(), resp.id.with("rec_sec"), resp.hovered());
            let fill = if resp.is_pointer_button_down_on() {
                pal.pressed
            } else {
                ui_kit::lerp_color(pal.card_bg, pal.hover, hov_t)
            };
            let border = ui_kit::lerp_color(pal.card_border, pal.accent, hov_t * 0.7);
            ui.painter().rect(
                rect,
                5.0,
                fill,
                Stroke::new(1.0_f32, border),
                egui::StrokeKind::Inside,
            );
            let pos = Align2::CENTER_CENTER
                .anchor_size(rect.center(), galley.size())
                .min;
            ui.painter()
                .galley_with_override_text_color(pos, galley, pal.text);
            ui_kit::focus_ring(ui, &resp, rect, 5.0);
            resp
        };

        let compact_danger_btn = |ui: &mut egui::Ui, label: &str, solid: bool| -> egui::Response {
            let font = if solid {
                ui_kit::medium_in(ui.ctx(), ui_kit::T_BODY)
            } else {
                FontId::proportional(ui_kit::T_BODY)
            };
            let galley = ui
                .painter()
                .layout_no_wrap(label.to_owned(), font, Color32::PLACEHOLDER);
            let (rect, resp) = ui.allocate_exact_size(
                Vec2::new((galley.size().x + 20.0).max(56.0), 26.0),
                Sense::click(),
            );
            if resp.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            let hov_t = ui_kit::anim_hover(ui.ctx(), resp.id.with("rec_dng"), resp.hovered());
            if solid {
                let fill = if resp.is_pointer_button_down_on() {
                    pal.err_fg.gamma_multiply(0.8)
                } else {
                    ui_kit::lerp_color(pal.err_fg, pal.err_fg.gamma_multiply(0.88), hov_t)
                };
                ui.painter().rect_filled(rect, 5.0, fill);
                let pos = Align2::CENTER_CENTER
                    .anchor_size(rect.center(), galley.size())
                    .min;
                ui.painter()
                    .galley_with_override_text_color(pos, galley, pal.on_err());
            } else {
                let fill = if resp.is_pointer_button_down_on() {
                    pal.err_bg.lerp_to_gamma(pal.err_fg, 0.18)
                } else {
                    ui_kit::lerp_color(pal.err_bg, pal.err_bg.lerp_to_gamma(pal.err_fg, 0.10), hov_t)
                };
                let border = ui_kit::lerp_color(pal.err_border(), pal.err_fg, hov_t * 0.6);
                ui.painter().rect(
                    rect,
                    5.0,
                    fill,
                    Stroke::new(1.0_f32, border),
                    egui::StrokeKind::Inside,
                );
                let pos = Align2::CENTER_CENTER
                    .anchor_size(rect.center(), galley.size())
                    .min;
                ui.painter()
                    .galley_with_override_text_color(pos, galley, pal.err_fg);
            }
            ui_kit::focus_ring(ui, &resp, rect, 5.0);
            resp
        };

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
                    "文档恢复",
                    count_pill
                        .as_deref()
                        .map(|txt| (txt, pal.warn_bg, pal.warn_border(), pal.warn_fg)),
                    |ui| {
                        if ui_kit::close_icon_button(ui, "关闭文档恢复面板").clicked() {
                            open = false;
                        }
                    },
                );

                let body_rect = Rect::from_min_max(
                    egui::pos2(panel_rect.left(), hdr_rect.bottom() + 1.0),
                    panel_rect.max,
                );
                if body_rect.width() <= 20.0 || body_rect.height() <= 20.0 {
                    return;
                }
                let mut body_ui = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(body_rect)
                        .layout(egui::Layout::top_down(egui::Align::Min)),
                );
                body_ui.set_clip_rect(body_rect.intersect(ui.clip_rect()));
                body_ui.spacing_mut().item_spacing = Vec2::ZERO;

                if let Some(pending) = &self.app.recovery_open {
                    egui::Frame::NONE
                        .inner_margin(egui::Margin::same(12))
                        .show(&mut body_ui, |ui| {
                            egui::Frame::NONE
                                .fill(pal.card_bg)
                                .stroke(Stroke::new(1.0_f32, pal.card_border))
                                .corner_radius(10.0)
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
                                                egui::RichText::new(format!(
                                                    "正在读取「{}」…",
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
                                                "正在独立线程中校验并加载恢复副本，不会改动原文件。",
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
                                .corner_radius(10.0)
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
                                            egui::RichText::new("当前没有待恢复的草稿")
                                                .font(ui_kit::medium_in(ui.ctx(), 14.0))
                                                .color(pal.text),
                                        );
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(
                                                    "所有未保存的工作簿恢复副本均已妥善处理或清理。",
                                                )
                                                .size(11.0)
                                                .color(pal.text_weak),
                                            )
                                            .wrap(),
                                        );
                                        ui.add_space(4.0);
                                        if compact_sec_btn(ui, "关闭").clicked() {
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
                                if compact_danger_btn(ui, "确认清空全部", true)
                                    .on_hover_text("再次点击将永久删除所有未保存恢复草稿")
                                    .clicked()
                                {
                                    discard_all = true;
                                    confirm_all = false;
                                    confirm_one = None;
                                }
                                if compact_sec_btn(ui, "取消").clicked() {
                                    confirm_all = false;
                                }
                            } else if compact_danger_btn(ui, "全部清理", false)
                                .on_hover_text("永久清除以下全部待恢复草稿（需二次确认）")
                                .clicked()
                            {
                                confirm_all = true;
                                confirm_one = None;
                            }
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if compact_sec_btn(ui, "稍后处理").clicked() {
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
                                        .corner_radius(10.0)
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
                                                egui::RichText::new("检测到异常退出前的自动恢复草稿")
                                                    .font(ui_kit::medium_in(ui.ctx(), 12.0))
                                                    .color(pal.warn_fg),
                                            );
                                            ui.add(
                                                egui::Label::new(
                                                    egui::RichText::new(
                                                        "以下副本保存在独立恢复目录中，未覆盖任何原文件。可恢复查看后另存为正式文件。",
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
                                            .corner_radius(10.0)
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
                                                                FontId::proportional(10.0),
                                                                pal.text_weak,
                                                            );
                                                            let (er, _) = ui.allocate_exact_size(
                                                                Vec2::new(eg.size().x + 10.0, 16.0),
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
                                                                FontId::proportional(10.0),
                                                                pal.text_weak,
                                                            );
                                                        });
                                                    });
                                                });

                                                // 路径来源（截断显示 + 悬浮完整路径，绝不挤压按钮）
                                                let (sub_short, sub_full) =
                                                    match &item.original_path {
                                                        Some(p) => (
                                                            format!("原路径：{p}"),
                                                            p.clone(),
                                                        ),
                                                        None => (
                                                            "未命名新建工作簿".into(),
                                                            "恢复前尚未保存到磁盘的新建工作簿"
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
                                                        .corner_radius(7.0)
                                                        .inner_margin(egui::Margin::symmetric(9, 7))
                                                        .show(ui, |ui| {
                                                            ui.set_width((cw - 20.0).max(48.0));
                                                            ui.spacing_mut().item_spacing.y = 5.0;
                                                            ui.label(
                                                                egui::RichText::new(
                                                                    "该恢复副本受打开密码保护，请输入密码：",
                                                                )
                                                                .size(11.0)
                                                                .color(pal.warn_fg),
                                                            );
                                                            let pw_resp = ui_kit::password_input(
                                                                ui,
                                                                ("rec_pw", idx),
                                                                pw,
                                                                "输入工作簿密码",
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
                                                            let ime_composing = ctx.input(|i| {
                                                                i.events.iter().any(|e| {
                                                                    matches!(
                                                                        e,
                                                                        egui::Event::Ime(
                                                                            egui::ImeEvent::Preedit(s)
                                                                        ) if !s.is_empty()
                                                                    )
                                                                })
                                                            });
                                                            if compact_accent_btn(ui, "解密并恢复")
                                                                .clicked()
                                                                || (!ime_composing
                                                                    && pw_resp.lost_focus()
                                                                    && ui.input(|i| {
                                                                        i.key_pressed(
                                                                            egui::Key::Enter,
                                                                        )
                                                                    }))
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
                                                        && compact_accent_btn(ui, "恢复打开")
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
                                                                if compact_sec_btn(ui, "取消")
                                                                    .clicked()
                                                                {
                                                                    confirm_one = None;
                                                                }
                                                                if compact_danger_btn(
                                                                    ui,
                                                                    "确认删除",
                                                                    true,
                                                                )
                                                                .on_hover_text(
                                                                    "确认永久删除此条自动恢复草稿",
                                                                )
                                                                .clicked()
                                                                {
                                                                    discard_idx = Some(idx);
                                                                    confirm_one = None;
                                                                }
                                                            } else if compact_danger_btn(
                                                                ui, "删除", false,
                                                            )
                                                            .on_hover_text(
                                                                "永久删除此条自动恢复草稿（需二次确认）",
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
        if let Some(idx) = restore_idx {
            let entry = self.app.recovery_orphans[idx].clone();
            let password = self
                .app.recovery_pw
                .as_ref()
                .filter(|(token, _, _)| token == &entry.token)
                .map(|(_, value, _)| value.clone());
            match PendingRestore::start(entry, password, ctx.clone()) {
                Ok(task) => self.app.recovery_open = Some(task),
                Err(e) => self.status = format!("无法启动恢复读取（已保留草稿）：{e}"),
            }
        } else if let Some(idx) = discard_idx {
            let entry = self.app.recovery_orphans.remove(idx);
            if self
                .app.recovery_pw
                .as_ref()
                .is_some_and(|(t, _, _)| t == &entry.token)
            {
                self.app.recovery_pw = None;
            }
            recovery::remove_entry(&entry);
        } else if discard_all {
            self.app.recovery_pw = None;
            for entry in self.app.recovery_orphans.drain(..) {
                recovery::remove_entry(&entry);
            }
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
        return "自动恢复草稿".into();
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let diff = now.saturating_sub(saved_unix_secs);
    if diff < 60 {
        "刚刚保存".into()
    } else if diff < 3600 {
        format!("{} 分钟前保存", diff / 60)
    } else if diff < 86400 {
        format!("{} 小时前保存", diff / 3600)
    } else {
        format!("{} 天前保存", diff / 86400)
    }
}
