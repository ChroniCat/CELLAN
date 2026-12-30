use super::SheetApp;
use eframe::egui;
use std::{path::PathBuf, sync::mpsc, time::Duration};

const PICTURES_MISSING: &str =
    "仍有远端图片或单元格图片尚未同步完成或拉取失败，已阻止导出不完整的 Excel 多选副本；请等待图片同步完成或重新连接后再试";

impl SheetApp {
    pub(super) fn pick_excel_multiselect_copy_path(&mut self) -> Option<PathBuf> {
        if self.tasks.multiselect_export.is_some() {
            self.status = "正在导出此工作簿的多选副本".into();
            return None;
        }
        if !self.finish_pending_edit() {
            return None;
        }
        if let Err(msg) = self.check_excel_multiselect_export_guards() {
            self.status = msg;
            return None;
        }
        let ext = if self.wb.has_vba { "xlsm" } else { "xlsx" };
        let stem = self
            .wb
            .path
            .as_deref()
            .and_then(|p| p.file_stem())
            .and_then(|s| s.to_str())
            .unwrap_or("工作簿");
        let title = if self.wb.calc_manual {
            "为使用自动计算的 Excel 多选副本选择新文件名"
        } else {
            "为 Excel 多选副本选择新文件名"
        };
        let mut picker = crate::native_dialog::FileDialog::new()
            .set_title(title)
            .add_filter("Excel 工作簿", &[ext])
            .set_file_name(format!("{stem}-多选.{ext}"));
        if let Some(parent) = self.wb.path.as_deref().and_then(|p| p.parent()) {
            picker = picker.set_directory(parent);
        }
        let path = picker.save_file()?;
        match path.try_exists() {
            Ok(false) => Some(path),
            Ok(true) => {
                self.status = "副本需要一个新文件名，已有文件已保留".into();
                None
            }
            Err(e) => {
                self.status = format!("无法核验目标文件：{e}");
                None
            }
        }
    }

    fn check_excel_multiselect_export_guards(&mut self) -> Result<(), String> {
        if self.wb.lacks_local_open_password() {
            return Err(
                "原协作工作簿设有打开密码，不能直接导出未加密的 Excel 多选副本；请先另存为带密码的本地副本，或在原文件取消密码后再导出"
                    .into(),
            );
        }
        // While the pictures are still being looked up, the export worker decides.
        if crate::doc_io::save::media_known_missing(
            &self.wb,
            &mut self.tasks,
            &self.doc.collab.media,
        ) {
            return Err(PICTURES_MISSING.into());
        }
        Ok(())
    }

    pub(super) fn start_excel_multiselect_copy(&mut self, path: PathBuf) {
        if self.tasks.multiselect_export.is_some() {
            self.status = "正在导出此工作簿的多选副本".into();
            return;
        }
        if let Err(msg) = self.check_excel_multiselect_export_guards() {
            self.status = msg;
            return;
        }
        if self
            .other_document_paths(self.workspace.active_tab)
            .iter()
            .any(|open| sheetcore::xlsx::same_file(open, &path))
        {
            self.status = "此文件正在另一个标签页中打开，请使用新的文件名".into();
            return;
        }
        let snapshot = self.wb.clone();
        let pictures = crate::doc_io::pictures::PictureGate::new(&self.wb);
        let (tx, rx) = mpsc::channel();
        self.tasks.multiselect_export = Some(rx);
        self.status = "正在生成 Excel 多选副本…".into();
        crate::bg_gate::spawn_named("cellan-excel-multiselect-export", move || {
            let result = if pictures.has_missing() {
                Err(PICTURES_MISSING.into())
            } else {
                sheetcore::excel_multiselect_file::export(&snapshot, &path)
                    .map(|count| (path, count))
                    .map_err(|e| format!("{e:#}"))
            };
            let _ = tx.send(result);
        });
    }

    pub(super) fn poll_excel_multiselect_copy(&mut self, ctx: &egui::Context) {
        let mut done = poll_copy(&mut self.tasks.multiselect_export, ctx);
        for tab in &mut self.workspace.tabs {
            if let crate::doc_session::TabSlot::Parked(doc) = tab {
                done = done.or(poll_copy(&mut doc.core.tasks.multiselect_export, ctx));
            }
        }
        let Some((ok, text)) = done else { return };
        self.status = text;
        if !ok {
            crate::doc_io::save::keep_window_open_after_failure(self);
        }
    }
}

/// `(succeeded, message)` once the worker is done.
fn poll_copy(
    slot: &mut Option<mpsc::Receiver<Result<(std::path::PathBuf, usize), String>>>,
    ctx: &egui::Context,
) -> Option<(bool, String)> {
        let rx = slot.as_ref()?;
        let done = match rx.try_recv() {
            Ok(Ok((path, count))) => (true, format!(
                "已导出含 {count} 个多选单元格的 Excel 副本：{}",
                path.display()
            )),
            Ok(Err(error)) => (false, format!("多选副本导出失败：{error}")),
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(100));
                return None;
            }
            Err(mpsc::TryRecvError::Disconnected) => (false, "多选副本导出线程已中断".into()),
        };
        *slot = None;
        Some(done)
}

#[cfg(test)]
mod save_ocr_h21_tests {
    use super::*;
    use sheetcore::model::{Cell, Value};

    #[test]
    fn h21_excel_multiselect_export_blocks_lacks_local_open_password_and_unhydrated_media() {
        let env = crate::test_env::TestEnv::new("save-ocr-h21-multiselect");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.has_open_workbook = true;
        app.wb.sheets[0].dv.push(sheetcore::dv::DataValidation {
            kind: sheetcore::dv::DvKind::List,
            f1: r#""甲,乙""#.into(),
            ranges: vec![(0, 0, 0, 0)],
            multi_select: true,
            show_dropdown: true,
            ..Default::default()
        });

        // 1) Guest lacking host open password must be rejected upfront before picker or worker spawn.
        app.wb.host_has_open_password = true;
        app.wb.encryption = None;
        assert!(
            app.pick_excel_multiselect_copy_path().is_none(),
            "H21: pick_excel_multiselect_copy_path must return None without opening file dialog"
        );
        assert!(app.status.contains("打开密码"), "unexpected status: {}", app.status);

        let out_pw = env.path("must_not_export_pw_multiselect.xlsx");
        app.start_excel_multiselect_copy(out_pw.clone());
        assert!(app.tasks.multiselect_export.is_none());
        assert!(app.status.contains("打开密码"), "unexpected status: {}", app.status);
        assert!(!out_pw.exists());

        // 2) Unhydrated remote DISPIMG also blocks multiselect export.
        app.wb.host_has_open_password = false;
        app.wb.sheets[0].set(
            0,
            1,
            Cell {
                value: Value::Empty,
                formula: Some(r#"=DISPIMG("ID_H21_MS",1)"#.into()),
            },
        );
        app.doc.collab.media.reset_from_manifest(
            3,
            true,
            Vec::new(),
            vec![crate::collab_media::PendingCellImageMeta {
                id: "ID_H21_MS".into(),
                ext: "png".into(),
                alt: "img".into(),
                width: 16,
                height: 16,
                sha256: [0x33; 32],
                byte_len: 32,
                needs_fetch: true,
            }],
            false,
        );
        let out_img = env.path("must_not_export_img_multiselect.xlsx");
        app.start_excel_multiselect_copy(out_img.clone());
        assert!(app.tasks.multiselect_export.is_none());
        assert!(app.status.contains("图片"), "unexpected status: {}", app.status);
        assert!(!out_img.exists());
    }
}
