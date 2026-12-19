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
        let (Some(path), Some(digest)) = (&self.wb.path, self.wb.document_signature_source) else {
            return;
        };
        if self.dialogs.security.resign_dialog.as_ref().is_some_and(|s| s.matches(self)) {
            return;
        }
        let dialog = ResignDialog {
            uid: self.doc_uid,
            path: path.clone(),
            digest,
            loading: None,
            started: false,
            certificates: vec![],
            selected: None,
            use_wps_results: false,
            error: None,
        };
        self.dialogs.security.resign_dialog = Some(dialog);
    }

    pub(super) fn draw_resign_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dialog) = self.dialogs.security.resign_dialog.take() else {
            return;
        };
        if !dialog.matches(self) {
            self.cancel_resign(dialog.uid);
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
            self.cancel_resign(dialog.uid);
        } else if confirm {
            if let Some(cert) = dialog.selected.and_then(|i| dialog.certificates.get(i)) {
                self.save_with_certificate(
                    false,
                    Some(SignatureChoice {
                        thumbprint: cert.thumbprint.clone(),
                        use_wps_results: dialog.use_wps_results,
                    }),
                );
                if self.tasks.saving.is_none() && self.workspace.close_confirmed_uids.contains(&dialog.uid) {
                    self.pause_close(dialog.uid, Some(self.status.clone()));
                }
            }
        } else {
            self.dialogs.security.resign_dialog = Some(dialog);
        }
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
}
