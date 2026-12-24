use super::{SheetApp, egui, ui_kit};
use sheetcore::document_sign::{self, SigningCertificate};
use std::{path::PathBuf, sync::mpsc, time::Duration};

pub(super) struct SignatureChoice {
    pub thumbprint: String,
    pub use_wps_results: bool,
}

pub(super) struct ResignDialog {
    uid: u64,
    path: PathBuf,
    digest: [u8; 32],
    loading: Option<mpsc::Receiver<Result<Vec<SigningCertificate>, String>>>,
    started: bool,
    certificates: Vec<SigningCertificate>,
    selected: Option<usize>,
    use_wps_results: bool,
    error: Option<String>,
    pending_save_requesters: Vec<u32>,
}

impl ResignDialog {
    fn refresh(&mut self) {
        self.started = true;
        let (tx, rx) = mpsc::channel();
        self.loading = Some(rx);
        self.certificates.clear();
        self.selected = None;
        self.error = None;
        crate::bg_gate::spawn_named("cellan-document-sign-ui", move || {
            let _ = tx.send(document_sign::certificates().map_err(|e| format!("{e:#}")));
        });
    }

    fn matches(&self, app: &SheetApp) -> bool {
        self.uid == app.doc_uid
            && app.wb.path.as_ref() == Some(&self.path)
            && app.wb.document_signature_source == Some(self.digest)
    }

    fn poll(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.loading else { return };
        match rx.try_recv() {
            Ok(Ok(certs)) => self.certificates = certs,
            Ok(Err(error)) => self.error = Some(error),
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(80));
                return;
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.error = Some("读取证书的任务已中断".into())
            }
        }
        self.loading = None;
    }
}

impl SheetApp {
    pub(super) fn open_resign_dialog(&mut self) {
        self.open_resign_dialog_with_requester(None);
    }

    pub(crate) fn open_resign_dialog_for_guest(&mut self, site: u32) {
        self.open_resign_dialog_with_requester(Some(site));
    }

    fn open_resign_dialog_with_requester(&mut self, requester: Option<u32>) {
        let (Some(path), Some(digest)) = (self.wb.path.clone(), self.wb.document_signature_source) else {
            return;
        };
        if self
            .dialogs
            .security
            .resign_dialog
            .as_ref()
            .is_some_and(|s| s.matches(self))
        {
            if let Some(site) = requester
                && let Some(existing) = self.dialogs.security.resign_dialog.as_mut()
                && !existing.pending_save_requesters.contains(&site)
            {
                existing.pending_save_requesters.push(site);
            }
            return;
        }
        if let Some(stale) = self.dialogs.security.resign_dialog.take() {
            self.reject_resign_save_requesters(
                stale.uid,
                stale.pending_save_requesters,
                "主持人已取消本次签名保存。",
            );
        }
        let mut pending_save_requesters = Vec::new();
        if let Some(site) = requester {
            pending_save_requesters.push(site);
        }
        let dialog = ResignDialog {
            uid: self.doc_uid,
            path,
            digest,
            loading: None,
            started: false,
            certificates: vec![],
            selected: None,
            use_wps_results: false,
            error: None,
            pending_save_requesters,
        };
        self.dialogs.security.resign_dialog = Some(dialog);
    }

    pub(super) fn draw_resign_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dialog) = self.dialogs.security.resign_dialog.take() else {
            return;
        };
        if !dialog.matches(self) {
            self.cancel_resign_with_requesters(dialog.uid, dialog.pending_save_requesters);
            return;
        }
        if !dialog.started {
            dialog.refresh();
        }
        dialog.poll(ctx);
        let en = crate::i18n::is_en();
        let mut open = true;
        let mut cancel = false;
        let mut confirm = false;
        ui_kit::window(
            ctx,
            if en { "Save and Re-sign" } else { "保存并重新签名" },
            520.0,
        )
        .open(&mut open)
        .show(ctx, |ui| {
            let pal = crate::theme::palette();
            let path_text = dialog.path.display().to_string();
            egui::Frame::NONE
                .fill(pal.surface_subtle())
                .stroke(egui::Stroke::new(1.0_f32, pal.card_border))
                .corner_radius(6.0)
                .inner_margin(egui::Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(&path_text)
                                .size(12.0)
                                .color(pal.text_weak),
                        )
                        .truncate(),
                    )
                    .on_hover_text(&path_text);
                });
            ui.add_space(6.0);
            ui.add(
                egui::Label::new(
                    egui::RichText::new(if en {
                        "After saving these changes, the existing workbook signature will be replaced with a signature from the selected certificate."
                    } else {
                        "保存本次修改后，原有整簿签名将由所选证书的签名替换。"
                    })
                    .size(12.0)
                    .color(pal.text),
                )
                .wrap(),
            );
            if dialog.path.extension().is_some_and(|e| e.eq_ignore_ascii_case("et") || e.eq_ignore_ascii_case("ett")) {
                ui.add_space(6.0);
                ui.checkbox(
                    &mut dialog.use_wps_results,
                    if en {
                        "Sign using current WPS calculation results only"
                    } else {
                        "仅按 WPS 当前结果签署"
                    },
                );
                let note = if dialog.use_wps_results {
                    if en {
                        "Keeps current formula results and calculation settings. Excel may report an invalid signature if it recalculates on open."
                    } else {
                        "将保留当前公式结果和计算设置。Excel 若在打开时自动重算，可能提示签名无效。"
                    }
                } else if en {
                    "Cross-checks recalculated results when Excel is installed. Signature status may change if another Excel version recalculates again."
                } else {
                    "已安装 Excel 时会核对两者的重算结果。其他版本的 Excel 若再次重算，签名状态可能变化。"
                };
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(note)
                            .size(11.0)
                            .color(pal.text_weak),
                    )
                    .wrap(),
                );
            }
            ui.add_space(8.0);
            ui.separator();
            ui.add_space(8.0);
            if dialog.loading.is_some() {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(
                        egui::RichText::new(if en {
                            "Loading signing certificates for the current user..."
                        } else {
                            "正在读取当前用户的签名证书…"
                        })
                        .size(12.0)
                        .color(pal.text_weak),
                    );
                });
            } else if let Some(error) = &dialog.error {
                ui_kit::state_banner(
                    ui,
                    ui_kit::StateKind::Error,
                    if en { "Failed to load certificates" } else { "证书读取失败" },
                    error,
                );
            } else if dialog.certificates.is_empty() {
                ui_kit::state_banner(
                    ui,
                    ui_kit::StateKind::Warn,
                    if en { "No signing certificates found" } else { "未找到可用签名证书" },
                    if en {
                        "Ensure a valid RSA document-signing certificate with a private key exists in the current Windows user's Personal certificate store, then click Refresh."
                    } else {
                        "请确认 Windows 当前用户的「个人」证书库中有有效 RSA 文档签名证书及其私钥，然后点击刷新。"
                    },
                );
            } else {
                egui::ScrollArea::vertical()
                    .id_salt("resign_cert_list")
                    .max_height(240.0)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 6.0;
                        for (index, cert) in dialog.certificates.iter().enumerate() {
                            let selected = dialog.selected == Some(index);
                            let card_id = ui.make_persistent_id(("resign_cert_card", index));
                            let prev_hov =
                                ctx.data(|d| d.get_temp::<bool>(card_id).unwrap_or(false));
                            let fill = if selected {
                                pal.accent_tint
                            } else if prev_hov {
                                pal.hover
                            } else {
                                pal.card_bg
                            };
                            let stroke = if selected {
                                egui::Stroke::new(1.5_f32, pal.accent)
                            } else {
                                egui::Stroke::new(1.0_f32, pal.card_border)
                            };
                            let meta = if en {
                                format!(
                                    "Valid until {}  ·  Thumbprint {}",
                                    cert.expires, cert.thumbprint
                                )
                            } else {
                                format!(
                                    "有效期至 {}  ·  指纹 {}",
                                    cert.expires, cert.thumbprint
                                )
                            };
                            let card_resp = egui::Frame::NONE
                                .fill(fill)
                                .stroke(stroke)
                                .corner_radius(6.0)
                                .inner_margin(egui::Margin::symmetric(10, 8))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.horizontal(|ui| {
                                        let (r_rect, _) = ui.allocate_exact_size(
                                            egui::Vec2::splat(16.0),
                                            egui::Sense::hover(),
                                        );
                                        let rc = r_rect.center();
                                        ui.painter().circle_stroke(
                                            rc,
                                            6.5,
                                            egui::Stroke::new(
                                                if selected { 1.5 } else { 1.0_f32 },
                                                if selected { pal.accent } else { pal.text_muted },
                                            ),
                                        );
                                        if selected {
                                            ui.painter().circle_filled(rc, 3.5, pal.accent);
                                        }
                                        ui.add_space(4.0);
                                        ui.vertical(|ui| {
                                            ui.spacing_mut().item_spacing.y = 2.0;
                                            ui.add(
                                                egui::Label::new(
                                                    egui::RichText::new(&cert.subject)
                                                        .font(ui_kit::medium_in(ctx, 13.0))
                                                        .color(pal.text),
                                                )
                                                .truncate(),
                                            );
                                            ui.add(
                                                egui::Label::new(
                                                    egui::RichText::new(&meta)
                                                        .size(11.0)
                                                        .color(pal.text_weak),
                                                )
                                                .truncate(),
                                            );
                                        });
                                    });
                                })
                                .response;
                            let hit =
                                ui.interact(card_resp.rect, card_id, egui::Sense::click());
                            let is_hov = hit.hovered();
                            if is_hov != prev_hov {
                                ctx.data_mut(|d| d.insert_temp(card_id, is_hov));
                                ctx.request_repaint();
                            }
                            if is_hov {
                                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                            ui_kit::focus_ring(ui, &hit, card_resp.rect, 6.0);
                            let tip = if en {
                                format!(
                                    "{}\nValid until {}\nThumbprint {}",
                                    cert.subject, cert.expires, cert.thumbprint
                                )
                            } else {
                                format!(
                                    "{}\n有效期至 {}\n指纹 {}",
                                    cert.subject, cert.expires, cert.thumbprint
                                )
                            };
                            if hit.on_hover_text(tip).clicked() {
                                dialog.selected = Some(index);
                            }
                        }
                    });
            }
            let can_refresh = dialog.loading.is_none();
            let can_confirm = dialog.selected.is_some();
            let mut do_refresh = false;
            ui_kit::footer_split(
                ui,
                |ui| {
                    ui.add_enabled_ui(can_refresh, |ui| {
                        if ui_kit::secondary_button(
                            ui,
                            if en { "Refresh" } else { "刷新证书" },
                        )
                        .clicked()
                        {
                            do_refresh = true;
                        }
                    });
                },
                |ui| {
                    if ui_kit::secondary_button(ui, if en { "Cancel" } else { "取消" }).clicked() {
                        cancel = true;
                    }
                    let ok_resp = ui.add_enabled_ui(can_confirm, |ui| {
                        ui_kit::primary_button(
                            ui,
                            if en { "Sign & Save" } else { "确认签名并保存" },
                        )
                    });
                    ok_resp.response.on_disabled_hover_text(if en {
                        "Select a certificate to re-sign with first"
                    } else {
                        "请先选择用于重新签名的证书"
                    });
                    if ok_resp.inner.clicked() {
                        confirm = true;
                    }
                },
            );
            if do_refresh {
                dialog.refresh();
            }
        });
        if cancel || !open {
            self.cancel_resign_with_requesters(dialog.uid, dialog.pending_save_requesters);
        } else if confirm {
            self.confirm_resign(dialog);
        } else {
            self.dialogs.security.resign_dialog = Some(dialog);
        }
    }

    fn confirm_resign(&mut self, mut dialog: ResignDialog) {
        let Some(cert) = dialog.selected.and_then(|i| dialog.certificates.get(i)) else {
            return;
        };
        let choice = SignatureChoice {
            thumbprint: cert.thumbprint.clone(),
            use_wps_results: dialog.use_wps_results,
        };
        let was_syncing = self.room_edits_still_syncing();
        self.save_with_certificate(false, Some(choice));
        if self.tasks.saving.is_none()
            && (was_syncing || self.room_edits_still_syncing())
            && self.pivot_ui.save_after_refresh.is_none()
            && dialog.matches(self)
        {
            // 协作编辑还没同步完：保留对话框和已选证书，同步后由用户再确认一次。
            self.dialogs.security.resign_dialog = Some(dialog);
            return;
        }
        let requesters = std::mem::take(&mut dialog.pending_save_requesters);
        if self.tasks.saving.is_some() {
            for site in requesters {
                if !self.tasks.pending_save_requesters.contains(&site) {
                    self.tasks.pending_save_requesters.push(site);
                }
            }
        } else {
            if !requesters.is_empty() {
                let reason = if self.status.trim().is_empty() {
                    "主持人暂时未能启动签名保存，请稍后重试。".to_string()
                } else {
                    format!("主持人未完成签名保存：{}", self.status)
                };
                self.reject_resign_save_requesters(dialog.uid, requesters, &reason);
            }
            if self.workspace.close_confirmed_uids.contains(&dialog.uid) {
                self.pause_close(dialog.uid, Some(self.status.clone()));
            }
        }
    }

    fn room_edits_still_syncing(&self) -> bool {
        self.net.as_ref().is_some_and(|n| n.hosting && n.current_watermark_cursor().is_none())
    }

    fn reject_resign_save_requesters(&mut self, uid: u64, requesters: Vec<u32>, reason: &str) {
        if requesters.is_empty() {
            return;
        }
        let net = if self.doc_uid == uid {
            self.net.as_ref().filter(|n| n.hosting)
        } else {
            self.workspace.tabs.iter().find_map(|tab| match tab {
                crate::TabSlot::Parked(doc) if doc.core.doc_uid == uid => {
                    doc.core.net.as_ref().filter(|n| n.hosting)
                }
                _ => None,
            })
        };
        if let Some(net) = net {
            for site in requesters {
                net.reject_save_request(site, reason.to_string());
            }
        }
    }

    fn cancel_resign_with_requesters(&mut self, uid: u64, requesters: Vec<u32>) {
        self.reject_resign_save_requesters(uid, requesters, "主持人已取消签名保存。");
        self.cancel_resign(uid);
    }

    fn cancel_resign(&mut self, uid: u64) {
        if self.workspace.save_all_before_exit || self.workspace.pending_tab_closes.contains(&uid) {
            self.pause_close(uid, Some("签名已取消，改动仍待保存".into()));
        } else {
            self.status = "签名已取消".into();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_env::TestEnv;
    use sheetcore::{Workbook, patch, xlsx};

    #[test]
    fn requesting_a_signature_never_grants_a_later_save_or_a_different_document() {
        let env = TestEnv::new("signature-choice-owner");
        let path = env.path("signed.xlsx");
        xlsx::save_atomic(&path, &Workbook::new_blank()).unwrap();
        patch::append_entry(&path, "_xmlsignatures/origin.sigs", b"").unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.wb = xlsx::load(&path).unwrap();
        assert!(app.wb.document_signature_source.is_some());
        app.wb.dirty = true;
        app.save(false);
        let dialog = app.dialogs.security.resign_dialog.take().unwrap();
        assert!(dialog.matches(&app));
        assert!(!dialog.started && dialog.selected.is_none());
        assert!(app.tasks.saving.is_none() && app.wb.dirty);
        assert!(!app.tasks.autosave_due(&app.wb, None));
        app.cancel_resign(dialog.uid);
        assert!(app.wb.dirty && !app.tasks.manual_save_queued);
        app.doc_uid = app.doc_uid.wrapping_add(1);
        assert!(!dialog.matches(&app));
        assert!(xlsx::save_atomic(&path, &app.wb).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "uses a signed OOXML fixture and an explicitly supplied disposable Windows certificate"]
    fn signed_save_receipt_keeps_edits_made_after_confirmation() {
        use sheetcore::{Cell, Value};
        use std::time::{Duration, Instant};

        let env = TestEnv::new("signed-save-in-flight");
        let path = env.path("signed.xlsx");
        std::fs::copy(std::env::var_os("CELLAN_SIGN_QA_SOURCE").unwrap(), &path).unwrap();
        let thumb = std::env::var("CELLAN_SIGN_QA_THUMBPRINT").unwrap();
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.wb = xlsx::load(&path).unwrap();
        let old = app.wb.document_signature_source.unwrap();
        let value = |s: &str| Cell {
            value: Value::Text(s.into()),
            formula: None,
        };
        let entry = crate::recovery::build_entry(app.doc_uid, "签名报表", Some(&path), false);
        crate::recovery::write_recovery_snapshot(&entry, &app.wb).unwrap();
        app.wb.sheet_mut(0).set(0, 4, value("签署时的值"));
        crate::recovery::write_recovery_snapshot(&entry, &app.wb).unwrap();
        let draft = xlsx::load(&entry.snapshot_path()).unwrap();
        assert_eq!(draft.sheet(0).value(0, 4), value("签署时的值").value);
        assert!(draft.document_signature_source.is_none());
        assert_eq!(
            xlsx::load(&path).unwrap().document_signature_source,
            Some(old)
        );
        app.wb.dirty = true;
        app.save(false);
        assert!(app.dialogs.security.resign_dialog.take().is_some());
        app.save_with_certificate(
            false,
            Some(SignatureChoice {
                thumbprint: thumb,
                use_wps_results: false,
            }),
        );
        assert!(app.tasks.saving.is_some(), "{}", app.status);
        app.wb.sheet_mut(0).set(0, 4, value("签署期间的新编辑"));
        app.wb.dirty = true;
        let deadline = Instant::now() + Duration::from_secs(180);
        while app.tasks.saving.is_some() && Instant::now() < deadline {
            app.poll_save();
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_ne!(
            app.wb.document_signature_source,
            Some(old),
            "{}",
            app.status
        );
        let disk = xlsx::load(&path).unwrap();
        assert_eq!(
            disk.document_signature_source,
            app.wb.document_signature_source
        );
        assert!(disk.document_signature_source.is_some());
        assert_eq!(disk.sheet(0).value(0, 4), value("签署时的值").value);
        assert!(app.wb.dirty);
        assert_eq!(app.wb.sheet(0).value(0, 4), value("签署期间的新编辑").value);
        app.save(false);
        assert!(app.dialogs.security.resign_dialog.is_some() && app.tasks.saving.is_none());
    }

    #[test]
    fn m5_chosen_certificate_survives_waiting_for_room_edits() {
        use std::time::{Duration, Instant};

        let env = TestEnv::new("m5-keep-certificate");
        let path = env.path("signed_wait.xlsx");
        xlsx::save_atomic(&path, &Workbook::new_blank()).unwrap();
        patch::append_entry(&path, "_xmlsignatures/origin.sigs", b"").unwrap();
        let mut host = SheetApp::new_with_context(&egui::Context::default(), None);
        host.workspace.show_start = false;
        host.workspace.has_open_workbook = true;
        host.wb = xlsx::load(&path).unwrap();
        host.app.my_name = "Host".into();
        host.start_host();
        let deadline = Instant::now() + Duration::from_secs(10);
        while host.net.is_none() && Instant::now() < deadline {
            host.poll_pending_host_start(None);
            host.poll_net();
            std::thread::sleep(Duration::from_millis(10));
        }
        host.poll_net();
        host.wb.dirty = true;
        host.open_resign_dialog_for_guest(7);
        let mut dialog = host.dialogs.security.resign_dialog.take().unwrap();
        dialog.started = true;
        dialog.certificates = vec![SigningCertificate {
            thumbprint: "0123456789abcdef0123456789abcdef01234567".into(),
            subject: "CN=Test".into(),
            expires: "2099-01-01".into(),
        }];
        dialog.selected = Some(0);

        let pending = host.net.as_ref().unwrap().hold_pending_host_write_for_test().unwrap();
        host.confirm_resign(dialog);
        drop(pending);
        assert!(host.tasks.saving.is_none() && !host.tasks.manual_save_queued);
        let kept = host.dialogs.security.resign_dialog.take().expect("dialog stays open");
        assert_eq!(kept.selected, Some(0));
        assert_eq!(kept.pending_save_requesters, vec![7], "the guest keeps waiting");
    }

    #[test]
    fn m5_signed_resign_respects_watermark_cursor_and_rejects_guest_save_on_cancel_or_parked() {
        use std::time::{Duration, Instant};

        let env = TestEnv::new("m5-signed-collab-save");
        let path = env.path("signed_collab.xlsx");
        xlsx::save_atomic(&path, &Workbook::new_blank()).unwrap();
        patch::append_entry(&path, "_xmlsignatures/origin.sigs", b"").unwrap();

        let ctx = egui::Context::default();
        let mut host = SheetApp::new_with_context(&ctx, None);
        host.workspace.show_start = false;
        host.workspace.has_open_workbook = true;
        host.wb = xlsx::load(&path).unwrap();
        assert!(host.wb.document_signature_source.is_some());
        host.app.my_name = "Host".into();
        host.start_host();
        let deadline = Instant::now() + Duration::from_secs(10);
        while host.net.is_none() && Instant::now() < deadline {
            host.poll_pending_host_start(None);
            host.poll_net();
            std::thread::sleep(Duration::from_millis(10));
        }
        host.poll_net();
        let (addr, secret) = host.active_share_addr_and_secret();
        let invite = crate::session_lock::format_share_invite_message(
            "signed_collab.xlsx",
            &addr.expect("host addr"),
            &secret,
        );

        let mut guest = SheetApp::new_with_context(&ctx, None);
        guest.workspace.show_start = true;
        guest.workspace.has_open_workbook = false;
        guest.app.my_name = "Guest".into();
        guest.dialogs.collab_chart_app.join_addr = invite;
        guest.join_shared();
        let join_deadline = Instant::now() + Duration::from_secs(10);
        while !guest.doc.collab.joined_doc && Instant::now() < join_deadline {
            host.poll_net();
            guest.poll_net();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(guest.doc.collab.joined_doc, "guest must join signed host room");

        // 1. Active signed host receives guest SaveRequested -> opens ResignDialog tracking guest site;
        //    cancelling the dialog MUST send SaveRejected so guest is never stuck waiting!
        host.wb.dirty = true;
        guest.doc.collab.delegated_save_pending = Some((guest.doc_uid, Instant::now()));
        guest.net.as_ref().unwrap().request_save();
        let dlg_deadline = Instant::now() + Duration::from_secs(5);
        while host.dialogs.security.resign_dialog.is_none() && Instant::now() < dlg_deadline {
            host.poll_net();
            std::thread::sleep(Duration::from_millis(10));
        }
        let dialog = host
            .dialogs
            .security
            .resign_dialog
            .take()
            .expect("host must open ResignDialog on guest SaveRequested");
        assert!(
            !dialog.pending_save_requesters.is_empty(),
            "ResignDialog must track requesting guest site"
        );
        host.cancel_resign_with_requesters(dialog.uid, dialog.pending_save_requesters);

        let rej_deadline = Instant::now() + Duration::from_secs(5);
        while guest.doc.collab.delegated_save_pending.is_some() && Instant::now() < rej_deadline {
            guest.poll_net();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            guest.doc.collab.delegated_save_pending.is_none(),
            "cancelling ResignDialog must reject guest save request so guest does not hang"
        );

        // 2. Parked signed host tab receiving SaveRequested MUST reject immediately + set notice.
        host.workspace.polling_parked_collab = true;
        host.doc.load.notice = None;
        guest.doc.collab.delegated_save_pending = Some((guest.doc_uid, Instant::now()));
        guest.net.as_ref().unwrap().request_save();
        let park_deadline = Instant::now() + Duration::from_secs(5);
        while guest.doc.collab.delegated_save_pending.is_some() && Instant::now() < park_deadline {
            host.poll_net();
            guest.poll_net();
            std::thread::sleep(Duration::from_millis(10));
        }
        host.workspace.polling_parked_collab = false;
        assert!(
            guest.doc.collab.delegated_save_pending.is_none(),
            "parked signed host tab must reject guest SaveRequested immediately"
        );
        assert_eq!(
            host.doc.load.notice.as_ref().and_then(|n| n.tag),
            Some("collab_save_resign")
        );

        // 3. `save_committed` with `certificate.is_some()` MUST NOT bypass `cursor.is_none()`.
        let _pending_write = host
            .net
            .as_ref()
            .unwrap()
            .hold_pending_host_write_for_test()
            .expect("hosting net must have pending_host_writes");
        host.save_with_certificate(
            false,
            Some(SignatureChoice {
                thumbprint: "0123456789abcdef0123456789abcdef01234567".into(),
                use_wps_results: false,
            }),
        );
        assert!(
            host.tasks.saving.is_none(),
            "signed save with certificate must NOT start while host watermark cursor is None"
        );
        assert!(
            !host.tasks.manual_save_queued,
            "signed save must NOT set manual_save_queued"
        );
        drop(_pending_write);

        // 4. Async resign/host save failure (active tab) MUST reject pending save requesters
        //    so waiting guests clear `delegated_save_pending` instead of hanging forever.
        let guest_site = guest.net.as_ref().expect("guest net").site;
        guest.doc.collab.delegated_save_pending = Some((guest.doc_uid, Instant::now()));
        let (tx_active, rx_active) = std::sync::mpsc::channel();
        host.tasks.saving = Some(crate::document_tasks::PendingSave {
            target: path.clone(),
            rx: rx_active,
            quiet: false,
            used_dirty_graph: false,
            host: host.save_host(),
            original: Some(path.clone()),
            adopted_encryption: None,
        });
        host.tasks.pending_save_requesters.push(guest_site);
        tx_active.send(Err("模拟签名证书取消".into())).unwrap();
        host.poll_save();
        assert!(host.tasks.pending_save_requesters.is_empty());
        let active_err_deadline = Instant::now() + Duration::from_secs(5);
        while guest.doc.collab.delegated_save_pending.is_some()
            && Instant::now() < active_err_deadline
        {
            guest.poll_net();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            guest.doc.collab.delegated_save_pending.is_none(),
            "async active host save failure must send SaveRejected to waiting guests"
        );

        // 5. Async resign/host save failure on a PARKED host tab MUST ALSO reject pending save requesters.
        let host_uid = host.doc_uid;
        host.open_new_tab_right_of(host_uid);
        assert!(host.workspace.tabs.len() >= 2);
        guest.doc.collab.delegated_save_pending = Some((guest.doc_uid, Instant::now()));
        let (tx_parked, rx_parked) = std::sync::mpsc::channel();
        {
            let parked_doc = host
                .workspace
                .tabs
                .iter_mut()
                .find_map(|slot| match slot {
                    crate::TabSlot::Parked(doc) => Some(doc),
                    crate::TabSlot::Active => None,
                })
                .expect("original signed host tab must be parked");
            parked_doc.core.tasks.saving = Some(crate::document_tasks::PendingSave {
                target: path.clone(),
                rx: rx_parked,
                quiet: false,
                used_dirty_graph: false,
                host: None,
                original: Some(path.clone()),
                adopted_encryption: None,
            });
            parked_doc.core.tasks.pending_save_requesters.push(guest_site);
        }
        tx_parked.send(Err("模拟后台签名保存失败".into())).unwrap();
        host.poll_save();
        let parked_err_deadline = Instant::now() + Duration::from_secs(5);
        while guest.doc.collab.delegated_save_pending.is_some()
            && Instant::now() < parked_err_deadline
        {
            guest.poll_net();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            guest.doc.collab.delegated_save_pending.is_none(),
            "async parked host save failure must send SaveRejected to waiting guests"
        );

        if let Some(n) = guest.net.take() {
            n.shutdown();
        }
        for slot in &mut host.workspace.tabs {
            if let crate::TabSlot::Parked(doc) = slot
                && let Some(n) = doc.core.net.take()
            {
                n.shutdown();
            }
        }
        if let Some(n) = host.net.take() {
            n.shutdown();
        }
        drop(env);
    }
}
