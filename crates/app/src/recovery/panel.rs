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
    app.recovery_orphans = recovery::scan_orphaned_entries();
    for password in [
        None,
        Some("wrong".to_string()),
        Some("recovery password".to_string()),
    ] {
        let success = password.as_deref() == Some("recovery password");
        app.recovery_open =
            Some(PendingRestore::start(entry.clone(), password, ctx.clone()).unwrap());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while app.recovery_open.is_some() && std::time::Instant::now() < deadline {
            app.tick_recovery(&ctx);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(app.recovery_open.is_none());
        if !success {
            assert!(entry.snapshot_path().exists() && app.recovery_pw.is_some());
        }
    }
    assert!(app.recovery_orphans.is_empty() && !entry.snapshot_path().exists());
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
        app.prefs.autorecover = true;
        app.prefs.autorecover_secs = 10;
        let target = env.path(&format!("{name}.xlsx"));
        let tab = app.active_tab;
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
        app.recovery_last_tick = Instant::now() - Duration::from_secs(11);
        app.tick_recovery(&ctx);
        assert!(app.recovery_worker.is_none(), "no changes since save dispatch");
        if !fail {
            edit(&mut app, 2.);
            let generation = app.doc_gen;
            if park {
                app.open_in_new_tab(PathBuf::new());
            }
            wait_until(|| {
                app.tick_recovery(&ctx);
                app.recovery_saved_gen.get(&uid) == Some(&generation)
            });
            assert_eq!(sheetcore::xlsx::load(&entry.snapshot_path()).unwrap().sheet(0).value(0, 0), Value::Number(2.));
        }
        resume.send(()).unwrap();
        wait_until(|| {
            app.poll_save();
            if park {
                matches!(&app.tabs[tab], TabSlot::Parked(doc) if doc.tasks.saving.is_none())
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
                app.recovery_saved_gen.get(&uid) == Some(&app.doc_gen)
            });
            assert_eq!(sheetcore::xlsx::load(&entry.snapshot_path()).unwrap().sheet(0).value(0, 0), Value::Number(1.));
        } else {
            assert_eq!(sheetcore::xlsx::load(&target).unwrap().sheet(0).value(0, 0), Value::Number(1.));
            assert_eq!(app.recovery_saved_gen.get(&uid), Some(&app.doc_gen));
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
    fn start(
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
        if let Some(worker) = self.recovery_worker.as_ref() {
            for res in worker.poll_results() {
                if self.recovery_inflight_gen.get(&res.doc_uid).copied() != Some(res.doc_gen) {
                    continue;
                }
                self.recovery_inflight_gen.remove(&res.doc_uid);
                match res.err {
                    None => {
                        self.recovery_saved_gen.insert(res.doc_uid, res.doc_gen);
                    }
                    Some(e) => {
                        self.status = format!("自动恢复草稿未写入，本轮修改仍需保存：{e}");
                    }
                }
            }
        }
        if !self.prefs.autorecover || !self.has_open_workbook {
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
                && self.recovery_saved_gen.get(&uid).copied() != Some(generation)
                && !self.recovery_inflight_gen.contains_key(&uid)
        };
        let active_needs_snapshot = needs_snapshot(
            self.doc_uid, self.doc_gen, self.wb.dirty, self.tasks.open_rx.is_some(),
        );
        if !active_needs_snapshot
            && !self.tabs.iter().any(|tab| {
                matches!(tab, TabSlot::Parked(doc)
                if needs_snapshot(doc.doc_uid, doc.doc_gen, doc.wb.dirty, doc.tasks.open_rx.is_some()))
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
        for tab in &self.tabs {
            let TabSlot::Parked(doc) = tab else { continue };
            if needs_snapshot(doc.doc_uid, doc.doc_gen, doc.wb.dirty, doc.tasks.open_rx.is_some()) {
                dirty_cells = dirty_cells.saturating_add(doc.wb.sheets.iter().map(|s| s.len()).sum::<usize>());
                dirty_tab_opening_or_saving |= doc.tasks.saving.is_some() || doc.tasks.open_rx.is_some();
            }
        }
        let mut interval =
            std::time::Duration::from_secs(u64::from(self.prefs.autorecover_secs.clamp(10, 3600)));
        if dirty_cells >= 100_000 {
            // Large workbooks (e.g. 30MB / 100k+ cells) take multiple seconds to zip and clone
            // heavily; enforce a sensible 3-minute floor so AutoRecover never causes 1-minute stalls.
            interval = interval.max(std::time::Duration::from_secs(180));
        }
        let elapsed = self.recovery_last_tick.elapsed();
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
            || self
                .last_typing_input
                .is_some_and(|t| t.elapsed() < std::time::Duration::from_millis(1500));
        let user_busy = typing_active
            || self
                .last_typing_input
                .is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(3))
            || self
                .tasks
                .last_edit
                .is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(3))
            || self.bg_recalc_rx.is_some()
            || ctx.input(|i| i.pointer.any_down())
            || self.col_drag.is_some()
            || self.row_drag.is_some()
            || self.fill_drag.is_some()
            || self.chart_drag.is_some()
            || self.pic_drag.is_some()
            || (dirty_cells >= 50_000 && dirty_tab_opening_or_saving);
        if (user_busy && elapsed < max_defer) || (typing_active && elapsed < hard_max_defer) {
            ctx.request_repaint_after(std::time::Duration::from_millis(1500));
            return;
        }
        self.recovery_last_tick = std::time::Instant::now();
        let mut jobs: Vec<(u64, String, Option<PathBuf>, Workbook, u64)> = Vec::new();
        if active_needs_snapshot {
            jobs.push((
                self.doc_uid,
                self.tab_title(self.active_tab),
                self.wb.path.clone(),
                self.wb.clone(),
                self.doc_gen,
            ));
        }
        for tab in &self.tabs {
            let TabSlot::Parked(doc) = tab else { continue };
            if needs_snapshot(doc.doc_uid, doc.doc_gen, doc.wb.dirty, doc.tasks.open_rx.is_some()) {
                jobs.push((
                    doc.doc_uid,
                    doc.title.clone(),
                    doc.wb.path.clone(),
                    doc.wb.clone(),
                    doc.doc_gen,
                ));
            }
        }
        let worker = self
            .recovery_worker
            .get_or_insert_with(|| recovery::RecoveryWorker::new(Some(ctx.clone())));
        for (uid, title, orig, wb, doc_gen_now) in jobs {
            let entry = recovery::build_entry(uid, &title, orig.as_deref(), wb.has_vba);
            if worker.enqueue_save(entry, wb, doc_gen_now) {
                self.recovery_inflight_gen.insert(uid, doc_gen_now);
            } else {
                self.recovery_worker = None;
                self.recovery_inflight_gen.clear();
                self.status = "自动恢复线程中断，稍后重试".into();
                ctx.request_repaint_after(interval);
                break;
            }
        }
    }

    fn poll_restore(&mut self) {
        let Some(pending) = &self.recovery_open else {
            return;
        };
        let result = match pending.rx.try_recv() {
            Ok(result) => result,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(_) => Err(anyhow::anyhow!("恢复读取线程已中断")),
        };
        let PendingRestore { entry, uid, .. } = self.recovery_open.take().unwrap();
        match result {
            Ok(RestoreOutcome::Password(reason)) => {
                self.recovery_pw = Some((entry.token, String::new(), reason));
                self.recovery_dlg_open = true;
            }
            Err(error) => self.status = format!("无法读取恢复副本（已保留草稿）：{error:#}"),
            Ok(RestoreOutcome::Ready(wb)) => {
                if !self.finish_pending_edit() {
                    recovery::remove_for_doc(uid);
                    return;
                }
                self.open_in_new_tab(PathBuf::new());
                self.doc_uid = uid;
                self.wb = wb;
                self.wb_epoch = self.wb_epoch.wrapping_add(1);
                self.doc_gen = self.doc_gen.wrapping_add(1);
                self.recovery_orphans.retain(|o| o.token != entry.token);
                recovery::remove_entry(&entry);
                self.recovery_pw = None;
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
        if !self.recovery_dlg_open {
            return;
        }
        let mut open = true;
        let mut restore_idx: Option<usize> = None;
        let mut discard_idx: Option<usize> = None;
        let mut discard_all = false;
        egui::SidePanel::left("document_recovery")
            .default_width(345.0)
            .width_range(270.0..=550.0)
            .show(ctx, |ui| {
                ui.heading("文档恢复");
                if let Some(pending) = &self.recovery_open {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(format!("正在读取「{}」…", pending.entry.title));
                    });
                    return;
                }
                if self.recovery_orphans.is_empty() {
                    ui.label("当前没有待恢复的草稿。");
                    if ui.button("关闭").clicked() {
                        open = false;
                    }
                    return;
                }
                ui_kit::state_banner(
                    ui,
                    ui_kit::StateKind::Warn,
                    "检测到异常退出前的自动恢复草稿",
                    "以下副本保存在独立恢复目录中，未覆盖任何原文件。可恢复查看后另存为正式文件。",
                );
                ui.add_space(10.0);
                egui::ScrollArea::vertical()
                    .max_height(260.0)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        for (idx, item) in self.recovery_orphans.iter().enumerate() {
                            egui::Frame::NONE
                                .fill(theme::palette().card_bg)
                                .stroke(Stroke::new(1.0, theme::palette().card_border))
                                .corner_radius(6.0)
                                .inner_margin(egui::Margin::symmetric(10, 8))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.vertical(|ui| {
                                            ui.label(
                                                egui::RichText::new(&item.title)
                                                    .strong()
                                                    .color(theme::palette().text),
                                            );
                                            let sub = match &item.original_path {
                                                Some(p) => format!("原路径：{p}"),
                                                None => "未命名新建工作簿".into(),
                                            };
                                            ui.label(
                                                egui::RichText::new(sub)
                                                    .size(11.0)
                                                    .color(theme::palette().text_weak),
                                            );
                                        });
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                if ui_kit::secondary_button(ui, "删除").clicked()
                                                {
                                                    discard_idx = Some(idx);
                                                }
                                                if ui_kit::primary_button(ui, "恢复打开").clicked()
                                                {
                                                    restore_idx = Some(idx);
                                                }
                                            },
                                        );
                                    });
                                });
                            ui.add_space(6.0);
                        }
                    });
                if let Some((ref tok, ref mut pw, ref err)) = self.recovery_pw {
                    if self.recovery_orphans.iter().any(|o| &o.token == tok) {
                        ui.add_space(6.0);
                        ui.label("该恢复副本受打开密码保护，请输入密码：");
                        ui.horizontal(|ui| {
                            let r = ui.add(
                                egui::TextEdit::singleline(pw)
                                    .password(true)
                                    .desired_width(220.0),
                            );
                            if (ui_kit::primary_button(ui, "解密并恢复").clicked()
                                || (r.lost_focus()
                                    && ui.input(|i| i.key_pressed(egui::Key::Enter))))
                            {
                                if let Some(pos) =
                                    self.recovery_orphans.iter().position(|o| &o.token == tok)
                                {
                                    restore_idx = Some(pos);
                                }
                            }
                        });
                        if !err.is_empty() {
                            ui.label(
                                egui::RichText::new(err)
                                    .color(Color32::from_rgb(196, 43, 28))
                                    .size(11.0),
                            );
                        }
                    }
                }
                ui.add_space(10.0);
                ui_kit::footer(ui, |ui| {
                    if ui_kit::secondary_button(ui, "全部清理").clicked() {
                        discard_all = true;
                    }
                    if ui_kit::secondary_button(ui, "稍后处理").clicked() {
                        open = false;
                    }
                });
            });
        if let Some(idx) = restore_idx {
            let entry = self.recovery_orphans[idx].clone();
            let password = self
                .recovery_pw
                .as_ref()
                .filter(|(token, _, _)| token == &entry.token)
                .map(|(_, value, _)| value.clone());
            match PendingRestore::start(entry, password, ctx.clone()) {
                Ok(task) => self.recovery_open = Some(task),
                Err(e) => self.status = format!("无法启动恢复读取（已保留草稿）：{e}"),
            }
        } else if let Some(idx) = discard_idx {
            let entry = self.recovery_orphans.remove(idx);
            if self
                .recovery_pw
                .as_ref()
                .is_some_and(|(t, _, _)| t == &entry.token)
            {
                self.recovery_pw = None;
            }
            recovery::remove_entry(&entry);
        } else if discard_all {
            self.recovery_pw = None;
            for entry in self.recovery_orphans.drain(..) {
                recovery::remove_entry(&entry);
            }
        }
        if self.recovery_orphans.is_empty() {
            self.clear_notice_tag("recovery");
        }
        self.recovery_dlg_open = open;
    }
}
