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
        let pal = crate::theme::palette();
        let mut preview = None;
        let mut export = None;
        let mut refresh = false;
        let mut close_panel = false;
        let count_pill = (!self.versions.is_empty()).then(|| format!("{} 版", self.versions.len()));

        crate::ui_kit::side_panel_card("workbook_version_history", 352.0, 286.0..=520.0)
            .outer_margin(egui::Margin {
                left: 6,
                right: 8,
                top: 6,
                bottom: 6,
            })
            .inner_margin(egui::Margin::ZERO)
            .fill(pal.surface_subtle())
            .with_shadow(true)
            .lock_height(true)
            .show(ctx, |ui, _inner_w| {
                let panel_rect = ui.max_rect();
                ui.spacing_mut().item_spacing = egui::Vec2::ZERO;

                let hdr_rect = crate::ui_kit::side_panel_header(
                    ui,
                    crate::ui_icons::Icon::Revision,
                    pal.info_bg,
                    pal.info_border(),
                    pal.brand_ink(),
                    "本地版本历史",
                    count_pill
                        .as_deref()
                        .map(|txt| (txt, pal.info_bg, pal.info_border(), pal.brand_ink())),
                    |ui| {
                        if crate::ui_kit::close_icon_button(ui, "关闭版本历史").clicked() {
                            close_panel = true;
                        }
                        ui.add_enabled_ui(self.task.is_none(), |ui| {
                            if crate::ui_kit::pill(ui, "刷新", "重新扫描当前工作簿的本地留存版本")
                                .clicked()
                            {
                                refresh = true;
                            }
                        });
                    },
                );

                let body_rect = egui::Rect::from_min_max(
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

                egui::ScrollArea::vertical()
                    .id_salt("version_history_body_scroll")
                    .max_height(body_rect.height())
                    .auto_shrink([false, false])
                    .show(&mut body_ui, |ui| {
                        egui::Frame::NONE
                            .inner_margin(egui::Margin::same(10))
                            .show(ui, |ui| {
                                let avail_w = ui.available_width().max(80.0);
                                ui.set_width(avail_w);
                                ui.spacing_mut().item_spacing.y = 8.0;

                                // 1. 工作簿摘要卡片
                                egui::Frame::NONE
                                    .fill(pal.card_bg)
                                    .stroke(egui::Stroke::new(1.0_f32, pal.card_border))
                                    .corner_radius(10.0)
                                    .shadow(crate::ui_kit::card_shadow(pal, 5, 1))
                                    .inner_margin(egui::Margin::symmetric(12, 10))
                                    .show(ui, |ui| {
                                        let cw = (avail_w - 26.0).max(60.0);
                                        ui.set_width(cw);
                                        ui.spacing_mut().item_spacing.y = 5.0;
                                        let file_name = self
                                            .source
                                            .file_name()
                                            .unwrap_or_default()
                                            .to_string_lossy()
                                            .into_owned();
                                        ui.horizontal(|ui| {
                                            ui.spacing_mut().item_spacing.x = 8.0;
                                            let (ir, _) = ui.allocate_exact_size(
                                                egui::Vec2::splat(26.0),
                                                egui::Sense::hover(),
                                            );
                                            ui.painter().rect(
                                                ir,
                                                7.0,
                                                pal.accent_tint,
                                                egui::Stroke::new(1.0_f32, pal.accent_border()),
                                                egui::StrokeKind::Inside,
                                            );
                                            crate::ui_icons::draw_excel(
                                                ui.painter(),
                                                ir.shrink(6.0),
                                                crate::ui_icons::Icon::Sheet,
                                                pal.accent,
                                                true,
                                            );
                                            ui.add(
                                                egui::Label::new(
                                                    egui::RichText::new(&file_name)
                                                        .font(crate::ui_kit::medium_in(
                                                            ui.ctx(),
                                                            13.0,
                                                        ))
                                                        .color(pal.text),
                                                )
                                                .truncate(),
                                            )
                                            .on_hover_text(self.source.display().to_string());
                                        });
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(
                                                    "每份工作簿最多留存 10 版（本机共用 512 MB），手动保存时留存，自动保存每 5 分钟留存一次。",
                                                )
                                                .size(11.0)
                                                .color(pal.text_weak),
                                            )
                                            .wrap(),
                                        );
                                        if self.task.is_some() {
                                            ui.horizontal(|ui| {
                                                ui.spacing_mut().item_spacing.x = 6.0;
                                                ui.spinner();
                                                ui.label(
                                                    egui::RichText::new("正在读取历史版本…")
                                                        .size(11.5)
                                                        .color(pal.text_weak),
                                                );
                                            });
                                        }
                                        if !self.message.is_empty() {
                                            egui::Frame::NONE
                                                .fill(pal.info_bg)
                                                .stroke(egui::Stroke::new(
                                                    1.0_f32,
                                                    pal.info_border(),
                                                ))
                                                .corner_radius(6.0)
                                                .inner_margin(egui::Margin::symmetric(8, 5))
                                                .show(ui, |ui| {
                                                    ui.set_width((cw - 18.0).max(48.0));
                                                    ui.add(
                                                        egui::Label::new(
                                                            egui::RichText::new(&self.message)
                                                                .size(11.5)
                                                                .color(pal.brand_ink()),
                                                        )
                                                        .wrap(),
                                                    );
                                                });
                                        }
                                    });

                                // 2. 加密版本解密卡片
                                if let Some((version, pw)) = &mut self.password {
                                    egui::Frame::NONE
                                        .fill(pal.warn_bg)
                                        .stroke(egui::Stroke::new(1.0_f32, pal.warn_border()))
                                        .corner_radius(10.0)
                                        .shadow(crate::ui_kit::card_shadow(pal, 5, 1))
                                        .inner_margin(egui::Margin::symmetric(12, 10))
                                        .show(ui, |ui| {
                                            let cw = (avail_w - 26.0).max(60.0);
                                            ui.set_width(cw);
                                            ui.spacing_mut().item_spacing.y = 6.0;
                                            ui.label(
                                                egui::RichText::new("输入工作簿的打开密码以预览此版本")
                                                    .font(crate::ui_kit::medium_in(ui.ctx(), 12.0))
                                                    .color(pal.warn_fg),
                                            );
                                            let r = ui.add(
                                                egui::TextEdit::singleline(pw)
                                                    .password(true)
                                                    .hint_text("输入打开密码")
                                                    .desired_width(cw),
                                            );
                                            if crate::ui_kit::primary_button(ui, "解密预览")
                                                .clicked()
                                                || (r.lost_focus()
                                                    && ui.input(|i| i.key_pressed(egui::Key::Enter)))
                                            {
                                                preview = Some((
                                                    version.clone(),
                                                    Some(std::mem::take(pw)),
                                                ));
                                            }
                                        });
                                }

                                // 3. 版本列表卡片
                                ui.add_enabled_ui(self.task.is_none(), |ui| {
                                    if self.versions.is_empty() && self.task.is_none() {
                                        egui::Frame::NONE
                                            .fill(pal.card_bg)
                                            .stroke(egui::Stroke::new(1.0_f32, pal.card_border))
                                            .corner_radius(10.0)
                                            .shadow(crate::ui_kit::card_shadow(pal, 5, 1))
                                            .inner_margin(egui::Margin::symmetric(14, 18))
                                            .show(ui, |ui| {
                                                ui.set_width((avail_w - 30.0).max(60.0));
                                                ui.vertical_centered(|ui| {
                                                    ui.spacing_mut().item_spacing.y = 6.0;
                                                    ui.label(
                                                        egui::RichText::new("当前没有已留存的版本")
                                                            .font(crate::ui_kit::medium_in(
                                                                ui.ctx(),
                                                                13.0,
                                                            ))
                                                            .color(pal.text),
                                                    );
                                                    ui.label(
                                                        egui::RichText::new(
                                                            "下次保存或自动保存后将在此显示历史快照。",
                                                        )
                                                        .size(11.5)
                                                        .color(pal.text_weak),
                                                    );
                                                });
                                            });
                                    } else {
                                        for (vi, version) in self.versions.iter().enumerate() {
                                            egui::Frame::NONE
                                                .fill(pal.card_bg)
                                                .stroke(egui::Stroke::new(1.0_f32, pal.card_border))
                                                .corner_radius(9.0)
                                                .shadow(crate::ui_kit::card_shadow(pal, 4, 1))
                                                .inner_margin(egui::Margin::symmetric(11, 9))
                                                .show(ui, |ui| {
                                                    let cw = (avail_w - 24.0).max(60.0);
                                                    ui.set_width(cw);
                                                    ui.spacing_mut().item_spacing.y = 7.0;
                                                    ui.horizontal(|ui| {
                                                        ui.spacing_mut().item_spacing.x = 6.0;
                                                        ui.label(
                                                            egui::RichText::new(&version.stamp)
                                                                .font(crate::ui_kit::medium_in(
                                                                    ui.ctx(),
                                                                    12.5,
                                                                ))
                                                                .color(pal.text),
                                                        );
                                                        if vi == 0 {
                                                            let g = ui.painter().layout_no_wrap(
                                                                "最新".into(),
                                                                egui::FontId::proportional(10.0),
                                                                pal.accent,
                                                            );
                                                            let (pr, _) = ui.allocate_exact_size(
                                                                egui::Vec2::new(
                                                                    g.size().x + 10.0,
                                                                    17.0,
                                                                ),
                                                                egui::Sense::hover(),
                                                            );
                                                            ui.painter().rect(
                                                                pr,
                                                                4.0,
                                                                pal.accent_tint,
                                                                egui::Stroke::new(
                                                                    1.0_f32,
                                                                    pal.accent_border(),
                                                                ),
                                                                egui::StrokeKind::Inside,
                                                            );
                                                            ui.painter().text(
                                                                pr.center(),
                                                                egui::Align2::CENTER_CENTER,
                                                                "最新",
                                                                egui::FontId::proportional(10.0),
                                                                pal.accent,
                                                            );
                                                        }
                                                        ui.with_layout(
                                                            egui::Layout::right_to_left(
                                                                egui::Align::Center,
                                                            ),
                                                            |ui| {
                                                                let sz_lbl = format!(
                                                                    "{:.1} KB",
                                                                    version.bytes as f64 / 1024.0
                                                                );
                                                                ui.label(
                                                                    egui::RichText::new(sz_lbl)
                                                                        .size(11.0)
                                                                        .color(pal.text_weak),
                                                                );
                                                            },
                                                        );
                                                    });
                                                    ui.horizontal(|ui| {
                                                        ui.spacing_mut().item_spacing.x = 6.0;
                                                        if crate::ui_kit::primary_button(
                                                            ui,
                                                            "预览",
                                                        )
                                                        .clicked()
                                                        {
                                                            preview =
                                                                Some((version.clone(), None));
                                                            self.password = None;
                                                        }
                                                        if crate::ui_kit::secondary_button(
                                                            ui,
                                                            "另存副本",
                                                        )
                                                        .clicked()
                                                        {
                                                            export = Some(version.clone());
                                                        }
                                                    });
                                                });
                                        }
                                    }
                                });

                                // 4. 工作表预览卡片
                                if !self.preview.is_empty() {
                                    egui::Frame::NONE
                                        .fill(pal.card_bg)
                                        .stroke(egui::Stroke::new(1.0_f32, pal.card_border))
                                        .corner_radius(10.0)
                                        .shadow(crate::ui_kit::card_shadow(pal, 5, 1))
                                        .inner_margin(egui::Margin::symmetric(11, 10))
                                        .show(ui, |ui| {
                                            let cw = (avail_w - 24.0).max(60.0);
                                            ui.set_width(cw);
                                            ui.spacing_mut().item_spacing.y = 6.0;
                                            ui.label(
                                                egui::RichText::new(
                                                    "工作表预览（各表使用区域的前 6 行、5 列）",
                                                )
                                                .font(crate::ui_kit::medium_in(ui.ctx(), 12.0))
                                                .color(pal.text),
                                            );
                                            egui::ScrollArea::both()
                                                .id_salt("saved_preview")
                                                .max_height(220.0)
                                                .auto_shrink([false, true])
                                                .show(ui, |ui| {
                                                    for (i, sheet) in
                                                        self.preview.iter().enumerate()
                                                    {
                                                        ui.collapsing(&sheet.name, |ui| {
                                                            egui::Grid::new(("version_sheet", i))
                                                                .striped(true)
                                                                .show(ui, |ui| {
                                                                    for row in &sheet.sample {
                                                                        for cell in row {
                                                                            ui.label(cell);
                                                                        }
                                                                        ui.end_row();
                                                                    }
                                                                });
                                                        });
                                                    }
                                                });
                                        });
                                }
                            });
                    });
            });
        if close_panel {
            self.open = false;
        }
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
        for tab in &mut self.workspace.tabs {
            if let TabSlot::Parked(doc) = tab
                && let Some(notice) = warning(doc.core.doc_uid, &mut doc.core.tasks)
            {
                doc.state.load.notice = Some(notice);
            }
        }
    }
}
