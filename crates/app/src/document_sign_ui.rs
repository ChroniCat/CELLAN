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
        std::thread::spawn(move || {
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
        let mut open = true;
        let mut cancel = false;
        let mut confirm = false;
        ui_kit::window(ctx, "保存并重新签名", 520.0).open(&mut open).show(ctx, |ui| {
            ui.label(dialog.path.display().to_string());
            ui.label("保存本次修改后，原有整簿签名将由所选证书的签名替换。");
            if dialog.path.extension().is_some_and(|e| e.eq_ignore_ascii_case("et") || e.eq_ignore_ascii_case("ett")) {
                ui.checkbox(&mut dialog.use_wps_results, "仅按 WPS 当前结果签署");
                if dialog.use_wps_results {
                    ui.label("将保留当前公式结果和计算设置。Excel 若在打开时自动重算，可能提示签名无效。");
                } else {
                    ui.label("已安装 Excel 时会核对两者的重算结果。其他版本的 Excel 若再次重算，签名状态可能变化。");
                }
            }
            ui.separator();
            if dialog.loading.is_some() {
                ui.label("正在读取当前用户的签名证书…");
            } else if let Some(error) = &dialog.error {
                ui.label(error);
            } else if dialog.certificates.is_empty() {
                ui.label("未找到可用的 RSA 文档签名证书。请确认 Windows 当前用户的“个人”证书库中有有效证书及其私钥，然后刷新。");
            } else {
                egui::ScrollArea::vertical()
                    .max_height(240.0)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                    for (index, cert) in dialog.certificates.iter().enumerate() {
                        ui.radio_value(&mut dialog.selected, Some(index), &cert.subject);
                        ui.small(format!("有效期至 {}　指纹 {}", cert.expires, cert.thumbprint));
                    }
                });
            }
            ui.separator();
            ui.horizontal(|ui| {
                if ui.add_enabled(dialog.loading.is_none(), egui::Button::new("刷新证书")).clicked() {
                    dialog.refresh();
                }
                cancel = ui.button("取消").clicked();
                confirm = ui.add_enabled(dialog.selected.is_some(), egui::Button::new("确认签名并保存")).clicked();
            });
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
