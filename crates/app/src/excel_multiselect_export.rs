use super::SheetApp;
use eframe::egui;
use std::{path::PathBuf, sync::mpsc, time::Duration};

impl SheetApp {
    pub(super) fn pick_excel_multiselect_copy_path(&mut self) -> Option<PathBuf> {
        if self.tasks.multiselect_export.is_some() {
            self.status = "正在导出此工作簿的多选副本".into();
            return None;
        }
        if !self.finish_pending_edit() {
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
        let mut picker = rfd::FileDialog::new()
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

    pub(super) fn start_excel_multiselect_copy(&mut self, path: PathBuf) {
        if self.tasks.multiselect_export.is_some() {
            self.status = "正在导出此工作簿的多选副本".into();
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
        let (tx, rx) = mpsc::channel();
        self.tasks.multiselect_export = Some(rx);
        self.status = "正在生成 Excel 多选副本…".into();
        crate::bg_gate::spawn_named("cellan-excel-multiselect-export", move || {
            let result = sheetcore::excel_multiselect_file::export(&snapshot, &path)
                .map(|count| (path, count))
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(result);
        });
    }

    pub(super) fn poll_excel_multiselect_copy(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.tasks.multiselect_export else {
            return;
        };
        self.status = match rx.try_recv() {
            Ok(Ok((path, count))) => format!(
                "已导出含 {count} 个多选单元格的 Excel 副本：{}",
                path.display()
            ),
            Ok(Err(error)) => format!("多选副本导出失败：{error}"),
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(100));
                return;
            }
            Err(mpsc::TryRecvError::Disconnected) => "多选副本导出线程已中断".into(),
        };
        self.tasks.multiselect_export = None;
    }
}
