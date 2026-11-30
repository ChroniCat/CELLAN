use super::{NoticeBanner, NoticeLevel, SheetApp, TabSlot, egui};
use anyhow::Result;
use sheetcore::backup::timeline;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};

pub fn storage_root() -> Option<PathBuf> {
    let profile = crate::debug_flags::app_dir();
    #[cfg(test)]
    if !profile.starts_with(crate::test_env::run_root()) {
        return None;
    }
    Some(profile.join("versions"))
}

enum Response {
    List(Vec<timeline::Version>),
    Password(timeline::Version),
    Preview(Vec<SheetPreview>),
    Saved(PathBuf),
}

struct SheetPreview {
    name: String,
    sample: Vec<Vec<String>>,
}

#[derive(Default)]
pub(super) struct HistoryPanel {
    source: PathBuf,
    open: bool,
    versions: Vec<timeline::Version>,
    password: Option<(timeline::Version, String)>,
    preview: Vec<SheetPreview>,
    message: String,
    task: Option<Receiver<Result<Response, String>>>,
}

impl HistoryPanel {
    fn background(
        &mut self,
        ctx: &egui::Context,
        run: impl FnOnce() -> Result<Response> + Send + 'static,
    ) {
        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        self.task = Some(rx);
        self.message.clear();
        std::thread::spawn(move || {
            let result = run().map_err(|e| format!("{e:#}"));
            let _ = tx.send(result);
            wake.request_repaint();
        });
    }

    pub fn open(&mut self, ctx: &egui::Context, original: &Path) {
        let Some(root) = storage_root() else { return };
        *self = Self {
            source: original.to_owned(),
            open: true,
            ..Default::default()
        };
        let path = original.to_owned();
        self.background(ctx, move || {
            Ok(Response::List(timeline::list(&root, &path)?))
        });
    }

    fn preview(
        &mut self,
        ctx: &egui::Context,
        version: timeline::Version,
        password: Option<String>,
    ) {
        let original = self.source.clone();
        self.preview.clear();
        self.background(ctx, move || {
            version.preview(&original, |path| {
                let book = if sheetcore::crypto::needs_password(path) {
                    let Some(pw) = password else {
                        return Ok(Response::Password(version.clone()));
                    };
                    sheetcore::xlsx::load_with_password(path, &pw)?
                } else {
                    sheetcore::xlsx::load(path)?
                };
                let sheets = book
                    .sheets
                    .iter()
                    .map(|sheet| {
                        let mut sample = Vec::new();
                        if let Some((r1, c1, r2, c2)) = sheet.used_bounds() {
                            for r in r1..=r2.min(r1.saturating_add(5)) {
                                let cells = (c1..=c2.min(c1.saturating_add(4)))
                                    .map(|c| {
                                        sheetcore::style::format_cell_display(
                                            sheet,
                                            &book.styles,
                                            book.date_system,
                                            r,
                                            c,
                                        )
                                        .chars()
                                        .take(100)
                                        .collect()
                                    })
                                    .collect();
                                sample.push(cells);
                            }
                        }
                        SheetPreview {
                            name: sheet.name.clone(),
                            sample,
                        }
                    })
                    .collect();
                Ok(Response::Preview(sheets))
            })
        });
    }

    fn poll(&mut self) {
        let Some(rx) = &self.task else { return };
        let result = match rx.try_recv() {
            Ok(r) => r,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err("历史任务中断，请刷新后重试".into()),
        };
        self.task = None;
        match result {
            Ok(Response::List(versions)) => self.versions = versions,
            Ok(Response::Password(v)) => self.password = Some((v, String::new())),
            Ok(Response::Preview(sheets)) => {
                self.password = None;
                self.preview = sheets;
            }
            Ok(Response::Saved(path)) => self.message = format!("副本已保存到 {}", path.display()),
            Err(e) => self.message = e,
        }
    }

    pub fn show(&mut self, ctx: &egui::Context) {
        if !self.open {
            return;
        }
        self.poll();
        let mut preview = None;
        let mut export = None;
        let mut refresh = false;
        crate::ui_kit::side_panel_card("workbook_version_history", 330.0, 260.0..=520.0).show(ctx, |ui, _inner_w| {
            ui.horizontal(|ui| {
                ui.heading("本地版本历史");
                if ui.button("关闭").clicked() { self.open = false; }
            });
            ui.label(self.source.file_name().unwrap_or_default().to_string_lossy().as_ref());
            ui.label("每份工作簿最多 10 版，本机共用 512 MB。手动保存时留存，自动保存每 5 分钟留存一次。");
            if self.task.is_some() { ui.spinner(); }
            if !self.message.is_empty() { ui.label(&self.message); }
            ui.add_enabled_ui(self.task.is_none(), |ui| {
                if ui.button("刷新").clicked() { refresh = true; }
                if self.versions.is_empty() { ui.label("当前没有已留存的版本。"); }
                egui::ScrollArea::vertical()
                    .id_salt("saved_versions")
                    .max_height(ui.available_height() * 0.55)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                    for version in &self.versions {
                        ui.separator();
                        ui.label(&version.stamp);
                        ui.horizontal(|ui| {
                            if ui.button("预览").clicked() { preview = Some((version.clone(),None)); self.password = None; }
                            if ui.button("另存副本").clicked() { export = Some(version.clone()); }
                            ui.small(format!("{:.1} KB", version.bytes as f64 / 1024.0));
                        });
                    }
                });
                if let Some((version,pw)) = &mut self.password {
                    ui.label("输入工作簿的打开密码");
                    ui.add(egui::TextEdit::singleline(pw).password(true));
                    if ui.button("解密预览").clicked() {
                        preview = Some((version.clone(),Some(std::mem::take(pw))));
                    }
                }
            });
            if !self.preview.is_empty() {
                ui.separator();
                ui.label("工作表预览（各表使用区域的前 6 行、5 列）");
                egui::ScrollArea::both()
                    .id_salt("saved_preview")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                    for (i,sheet) in self.preview.iter().enumerate() {
                        ui.collapsing(&sheet.name, |ui| {
                            egui::Grid::new(("version_sheet",i)).striped(true).show(ui, |ui| {
                                for row in &sheet.sample {
                                    for cell in row { ui.label(cell); }
                                    ui.end_row();
                                }
                            });
                        });
                    }
                });
            }
        });
        if refresh {
            self.open(ctx, &self.source.clone());
        } else if let Some((v, pw)) = preview {
            self.preview(ctx, v, pw);
        } else if let Some(version) = export {
            let stem = self
                .source
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy();
            let ext = self
                .source
                .extension()
                .unwrap_or_default()
                .to_string_lossy();
            if let Some(path) = rfd::FileDialog::new()
                .set_file_name(format!("{stem}-历史副本.{ext}"))
                .save_file()
            {
                self.background(ctx, move || {
                    version.export_new(&path)?;
                    Ok(Response::Saved(path))
                });
            }
        }
    }
}

fn warning(uid: u64, tasks: &mut crate::DocumentTasks) -> Option<NoticeBanner> {
    let rx = tasks.history_warning.as_ref()?;
    let mut messages = Vec::new();
    loop {
        match rx.try_recv() {
            Ok(msg) => messages.push(msg),
            Err(mpsc::TryRecvError::Empty) => break,
            Err(mpsc::TryRecvError::Disconnected) => {
                tasks.history_warning = None;
                break;
            }
        }
    }
    (!messages.is_empty()).then(|| NoticeBanner {
        level: NoticeLevel::Warn,
        title: "本地版本历史提示".into(),
        detail: messages.join("；"),
        actions: vec![],
        tag: Some("local_history"),
        target_doc_uid: Some(uid),
    })
}

impl SheetApp {
    pub(super) fn poll_history_warnings(&mut self) {
        if let Some(notice) = warning(self.doc_uid, &mut self.tasks) {
            self.set_notice(notice);
        }
        for tab in &mut self.tabs {
            if let TabSlot::Parked(doc) = tab
                && let Some(notice) = warning(doc.doc_uid, &mut doc.tasks)
            {
                doc.notice = Some(notice);
            }
        }
    }
}
