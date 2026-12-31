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
    retention_note: &'static str,
    open_backup_center: bool,
    versions: Vec<timeline::Version>,
    password: Option<(timeline::Version, String)>,
    preview: Vec<SheetPreview>,
    previewing_version: Option<String>,
    preview_gen: u64,
    needs_reload: bool,
    message: String,
    message_is_error: bool,
    task: Option<Receiver<Result<Response, String>>>,
}

fn format_snapshot_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.2} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

fn history_retention_note(local: bool, vault: bool) -> &'static str {
    if !local {
        crate::i18n::pick("本地版本历史已关闭。已留存版本仍可查看。", "Local version history is off. Existing versions remain available.")
    } else if vault {
        crate::i18n::pick(
            "自动保存和大于 32 MiB 的文件由备份中心留存。较小的文件手动保存时也会在此留版。每份最多 10 版，本机共用 512 MB。",
            "Backup Center handles autosaves and files over 32 MiB. Manual saves of smaller files also appear here. Up to 10 versions per file, sharing 512 MB.",
        )
    } else {
        crate::i18n::pick(
            "手动保存时留版，自动保存每 5 分钟至多留一版。每份最多 10 版，本机共用 512 MB。",
            "Manual saves and at most one autosave per 5 minutes. Up to 10 versions per file, sharing 512 MB.",
        )
    }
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
        crate::bg_gate::spawn_named("cellan-version-history", move || {
            let result = run().map_err(|e| format!("{e:#}"));
            let _ = tx.send(result);
            wake.request_repaint();
        });
    }

    pub fn begin_load(&mut self, ctx: &egui::Context, original: &Path) -> bool {
        let Some(root) = storage_root() else { return false };
        *self = Self {
            source: original.to_owned(),
            ..Default::default()
        };
        let path = original.to_owned();
        self.background(ctx, move || {
            Ok(Response::List(timeline::list(&root, &path)?))
        });
        true
    }

    pub(crate) fn sync_source_path(&mut self, is_open: bool, active_path: Option<&Path>) {
        if !is_open {
            return;
        }
        let changed = match active_path {
            Some(p) => self.source.as_path() != p,
            None => !self.source.as_os_str().is_empty(),
        };
        if !changed {
            return;
        }
        self.versions.clear();
        self.password = None;
        self.preview.clear();
        self.previewing_version = None;
        self.preview_gen = self.preview_gen.wrapping_add(1);
        self.message.clear();
        self.message_is_error = false;
        self.task = None;
        match active_path {
            Some(p) => {
                self.source = p.to_path_buf();
                self.needs_reload = true;
            }
            None => {
                self.source.clear();
                self.needs_reload = false;
            }
        }
    }

    fn preview(
        &mut self,
        ctx: &egui::Context,
        version: timeline::Version,
        password: Option<String>,
    ) {
        let original = self.source.clone();
        self.message.clear();
        self.message_is_error = false;
        self.preview.clear();
        self.previewing_version = Some(version.id().to_owned());
        self.background(ctx, move || {
            version.preview(&original, |path| {
                match sheetcore::backup::vault::preview_ooxml_file(path, password.as_deref(), 6, 5) {
                    Ok(Some(streamed)) => {
                        let sheets = streamed
                            .into_iter()
                            .map(|sh| SheetPreview {
                                name: sh.name,
                                sample: sh
                                    .rows
                                    .into_iter()
                                    .map(|r| {
                                        r.into_iter()
                                            .map(|c| c.chars().take(100).collect())
                                            .collect()
                                    })
                                    .collect(),
                            })
                            .collect();
                        return Ok(Response::Preview(sheets));
                    }
                    Err(sheetcore::backup::vault::VaultError::NeedsPassword) => {
                        return Ok(Response::Password(version.clone()));
                    }
                    Err(sheetcore::backup::vault::VaultError::WrongPassword) => {
                        anyhow::bail!(crate::i18n::pick("打开密码不正确", "Incorrect password"));
                    }
                    Ok(None) | Err(_) => {}
                }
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
            Err(mpsc::TryRecvError::Disconnected) => Err(crate::i18n::pick("历史任务中断，请刷新后重试", "History task interrupted. Refresh to retry.").into()),
        };
        self.task = None;
        match result {
            Ok(Response::List(versions)) => self.versions = versions,
            Ok(Response::Password(v)) => self.password = Some((v, String::new())),
            Ok(Response::Preview(sheets)) => {
                self.password = None;
                self.preview = sheets;
                self.preview_gen = self.preview_gen.wrapping_add(1);
            }
            Ok(Response::Saved(path)) => {
                self.message = crate::i18n::format_ui!("副本已保存到 {}", "Copy saved to {}", path.display());
                self.message_is_error = false;
            }
            Err(e) => {
                self.message = e;
                self.message_is_error = true;
                if self.preview.is_empty() {
                    self.previewing_version = None;
                }
            }
        }
    }

    /// 渲染本地版本历史侧边栏；若用户点击关闭 `×` 则返回 `true`。
    pub fn show(&mut self, ctx: &egui::Context) -> bool {
        self.poll();
        if self.needs_reload && self.task.is_none() && !self.source.as_os_str().is_empty() {
            self.needs_reload = false;
            if let Some(root) = storage_root() {
                // Preserve any preview/export feedback while refreshing the list.
                let path = self.source.clone();
                self.background(ctx, move || {
                    Ok(Response::List(timeline::list(&root, &path)?))
                });
            }
        }
        let pal = crate::theme::palette();
        let mut preview = None;
        let mut export = None;
        let mut refresh = false;
        let mut close_panel = false;
        let count_pill = (!self.versions.is_empty()).then(|| crate::i18n::format_ui!("{} 版", "{} saved", self.versions.len()));

        crate::ui_kit::side_panel_card("workbook_version_history", 352.0, 286.0..=520.0)
            .with_header()
            .show(ctx, |ui, _inner_w| {
                let panel_rect = ui.max_rect();
                ui.spacing_mut().item_spacing = egui::Vec2::ZERO;

                let hdr_rect = crate::ui_kit::side_panel_header(
                    ui,
                    crate::ui_icons::Icon::Revision,
                    pal.info_bg,
                    pal.info_border(),
                    pal.brand_ink(),
                    crate::i18n::pick("本地版本历史", "Local version history"),
                    count_pill
                        .as_deref()
                        .map(|txt| (txt, pal.info_bg, pal.info_border(), pal.brand_ink())),
                    |ui| {
                        if crate::ui_kit::close_icon_button(ui, crate::i18n::pick("关闭版本历史", "Close version history")).clicked() {
                            close_panel = true;
                        }
                        ui.add_enabled_ui(
                            self.task.is_none() && !self.source.as_os_str().is_empty(),
                            |ui| {
                                if crate::ui_kit::pill(ui, crate::i18n::pick("刷新", "Refresh"), crate::i18n::pick("重新扫描当前工作簿的本地留存版本", "Rescan local versions of this workbook"))
                                    .clicked()
                                {
                                    refresh = true;
                                }
                            },
                        );
                    },
                );

                let Some(mut body_ui) = crate::ui_kit::side_panel_body(ui, panel_rect, hdr_rect) else {
                    return;
                };
                let body_rect = body_ui.max_rect();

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
                                        let file_name = if self.source.as_os_str().is_empty() {
                                            crate::i18n::pick("当前工作簿尚未保存", "This workbook has not been saved").to_string()
                                        } else {
                                            self.source
                                                .file_name()
                                                .unwrap_or_default()
                                                .to_string_lossy()
                                                .into_owned()
                                        };
                                        let hover_path = if self.source.as_os_str().is_empty() {
                                            crate::i18n::pick("请先保存工作簿，之后保存时将自动留存本地版本快照", "Save the workbook to start keeping local versions.").to_string()
                                        } else {
                                            self.source.display().to_string()
                                        };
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
                                            .on_hover_text(hover_path);
                                        });
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(self.retention_note)
                                                    .size(11.0)
                                                    .color(pal.text_weak),
                                            )
                                            .wrap(),
                                        );
                                        if crate::ui_kit::compact_button(
                                            ui,
                                            crate::i18n::pick("备份中心", "Backup Center"),
                                        ).clicked() {
                                            self.open_backup_center = true;
                                        }
                                        if self.task.is_some() {
                                            ui.horizontal(|ui| {
                                                ui.spacing_mut().item_spacing.x = 6.0;
                                                ui.spinner();
                                                ui.label(
                                                    egui::RichText::new(crate::i18n::pick("正在读取历史版本…", "Loading version history…"))
                                                        .size(11.0)
                                                        .color(pal.text_weak),
                                                );
                                            });
                                        }
                                        if !self.message.is_empty() {
                                            let (msg_bg, msg_border, msg_fg) =
                                                if self.message_is_error {
                                                    (pal.err_bg, pal.err_border(), pal.err_fg)
                                                } else {
                                                    (pal.info_bg, pal.info_border(), pal.brand_ink())
                                                };
                                            let mut dismiss_msg = false;
                                            egui::Frame::NONE
                                                .fill(msg_bg)
                                                .stroke(egui::Stroke::new(1.0_f32, msg_border))
                                                .corner_radius(6.0)
                                                .inner_margin(egui::Margin::symmetric(8, 5))
                                                .show(ui, |ui| {
                                                    ui.set_width((cw - 18.0).max(48.0));
                                                    ui.horizontal(|ui| {
                                                        ui.spacing_mut().item_spacing.x = 6.0;
                                                        let text_w =
                                                            (ui.available_width() - 30.0).max(40.0);
                                                        ui.allocate_ui_with_layout(
                                                            egui::Vec2::new(text_w, 0.0),
                                                            egui::Layout::top_down(
                                                                egui::Align::Min,
                                                            ),
                                                            |ui| {
                                                                ui.add(
                                                                    egui::Label::new(
                                                                        egui::RichText::new(
                                                                            &self.message,
                                                                        )
                                                                        .size(11.0)
                                                                        .color(msg_fg),
                                                                    )
                                                                    .wrap(),
                                                                );
                                                            },
                                                        );
                                                        ui.with_layout(
                                                            egui::Layout::right_to_left(
                                                                egui::Align::Center,
                                                            ),
                                                            |ui| {
                                                        dismiss_msg = crate::ui_kit::close_icon_button(ui, crate::i18n::pick("关闭提示", "Dismiss"))
                                                            .clicked();
                                                            },
                                                        );
                                                    });
                                                });
                                            if dismiss_msg {
                                                self.message.clear();
                                                self.message_is_error = false;
                                            }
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
                                                egui::RichText::new(crate::i18n::pick("输入工作簿的打开密码以预览此版本", "Enter the workbook password to preview this version"))
                                                    .font(crate::ui_kit::medium_in(ui.ctx(), 12.0))
                                                    .color(pal.warn_fg),
                                            );
                                            let r = crate::ui_kit::password_input(
                                                ui,
                                                "version_history_pw",
                                                pw,
                                                crate::i18n::pick("输入工作簿密码", "Workbook password"),
                                            );
                                            let submitted = crate::ui_kit::text_edit_enter_submitted(ui, &r);
                                            if (crate::ui_kit::compact_primary_button(ui, crate::i18n::pick("解密预览", "Unlock preview")).clicked()
                                                || submitted)
                                                && !close_panel
                                                && !refresh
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
                                            .inner_margin(egui::Margin::symmetric(14, 20))
                                            .show(ui, |ui| {
                                                ui.set_width((avail_w - 30.0).max(60.0));
                                                ui.vertical_centered(|ui| {
                                                    ui.spacing_mut().item_spacing.y = 8.0;
                                                    let (br, _) = ui.allocate_exact_size(
                                                        egui::Vec2::splat(38.0),
                                                        egui::Sense::hover(),
                                                    );
                                                    ui.painter().rect(
                                                        br,
                                                        10.0,
                                                        pal.info_bg,
                                                        egui::Stroke::new(
                                                            1.0_f32,
                                                            pal.info_border(),
                                                        ),
                                                        egui::StrokeKind::Inside,
                                                    );
                                                    crate::ui_icons::draw_excel(
                                                        ui.painter(),
                                                        br.shrink(9.0),
                                                        crate::ui_icons::Icon::Revision,
                                                        pal.brand_ink(),
                                                        true,
                                                    );
                                                    ui.label(
                                                        egui::RichText::new(crate::i18n::pick("当前没有已留存的版本", "No saved versions yet"))
                                                            .font(crate::ui_kit::medium_in(
                                                                ui.ctx(),
                                                                14.0,
                                                            ))
                                                            .color(pal.text),
                                                    );
                                                    ui.add(
                                                        egui::Label::new(
                                                            egui::RichText::new(
                                                                if self.source.as_os_str().is_empty()
                                                                {
                                                                    crate::i18n::pick("当前工作簿尚未保存到本地，保存后即可在此查看历史快照。", "Save the workbook locally to see snapshots here.")
                                                                } else {
                                                                    crate::i18n::pick("暂无本地历史。也可以到备份中心查看其他版本。", "No local versions. Check Backup Center for other copies.")
                                                                },
                                                            )
                                                            .size(11.0)
                                                            .color(pal.text_weak),
                                                        )
                                                        .wrap(),
                                                    );
                                                });
                                            });
                                    } else {
                                        for (vi, version) in self.versions.iter().enumerate() {
                                            let is_previewing = self.previewing_version.as_deref()
                                                == Some(version.id());
                                            egui::Frame::NONE
                                                .fill(pal.card_bg)
                                                .stroke(egui::Stroke::new(
                                                    if is_previewing { 1.5_f32 } else { 1.0_f32 },
                                                    if is_previewing {
                                                        pal.accent
                                                    } else {
                                                        pal.card_border
                                                    },
                                                ))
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
                                                                    12.0,
                                                                ))
                                                                .color(pal.text),
                                                        );
                                                        if vi == 0 {
                                                            let g = ui.painter().layout_no_wrap(
                                                                crate::i18n::pick("最新", "Latest").into(),
                                                                egui::FontId::proportional(11.0),
                                                                pal.accent,
                                                            );
                                                            let (pr, _) = ui.allocate_exact_size(
                                                                egui::Vec2::new(
                                                                    g.size().x + 10.0,
                                                                    18.0,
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
                                                                crate::i18n::pick("最新", "Latest"),
                                                                egui::FontId::proportional(11.0),
                                                                pal.accent,
                                                            );
                                                        }
                                                        if is_previewing {
                                                            let g = ui.painter().layout_no_wrap(
                                                                crate::i18n::pick("预览中", "Previewing").into(),
                                                                egui::FontId::proportional(11.0),
                                                                pal.on_accent(),
                                                            );
                                                            let (pr, _) = ui.allocate_exact_size(
                                                                egui::Vec2::new(
                                                                    g.size().x + 10.0,
                                                                    18.0,
                                                                ),
                                                                egui::Sense::hover(),
                                                            );
                                                            ui.painter().rect_filled(
                                                                pr,
                                                                4.0,
                                                                pal.accent,
                                                            );
                                                            ui.painter().text(
                                                                pr.center(),
                                                                egui::Align2::CENTER_CENTER,
                                                                crate::i18n::pick("预览中", "Previewing"),
                                                                egui::FontId::proportional(11.0),
                                                                pal.on_accent(),
                                                            );
                                                        }
                                                        ui.with_layout(
                                                            egui::Layout::right_to_left(
                                                                egui::Align::Center,
                                                            ),
                                                            |ui| {
                                                                let sz_lbl = format_snapshot_size(
                                                                    version.bytes as u64,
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
                                                        if crate::ui_kit::compact_toggle_button(
                                                            ui, crate::i18n::pick("预览", "Preview"), is_previewing,
                                                        )
                                                        .clicked()
                                                        {
                                                            preview =
                                                                Some((version.clone(), None));
                                                            self.password = None;
                                                        }
                                                        if crate::ui_kit::compact_button(ui, crate::i18n::pick("另存为", "Save As"))
                                                        .on_hover_text(
                                                            crate::i18n::pick("将该历史快照另存为独立工作簿副本", "Save this version as a separate workbook"),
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
                                                    crate::i18n::pick("工作表预览（各表使用区域的前 6 行、5 列）", "Worksheet preview (first 6 rows and 5 columns)"),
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
                                                        egui::CollapsingHeader::new(&sheet.name)
                                                            .id_salt((
                                                                "version_sheet_hdr",
                                                                self.preview_gen,
                                                                i,
                                                            ))
                                                            .default_open(i == 0)
                                                            .show(ui, |ui| {
                                                                if sheet.sample.is_empty() {
                                                                    ui.label(
                                                                        egui::RichText::new(
                                                                            crate::i18n::pick("（空工作表）", "(Empty sheet)"),
                                                                        )
                                                                        .size(11.0)
                                                                        .color(pal.text_weak),
                                                                    );
                                                                } else {
                                                                    egui::Grid::new((
                                                                        "version_sheet",
                                                                        i,
                                                                    ))
                                                                    .striped(true)
                                                                    .show(ui, |ui| {
                                                                        for row in &sheet.sample {
                                                                            for cell in row {
                                                                                ui.label(cell);
                                                                            }
                                                                            ui.end_row();
                                                                        }
                                                                    });
                                                                }
                                                            });
                                                    }
                                                });
                                        });
                                }
                            });
                    });
            });
        if close_panel {
            return true;
        }
        if refresh {
            let src = self.source.clone();
            let _ = self.begin_load(ctx, &src);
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
                .to_string_lossy()
                .into_owned();
            let mut dialog = crate::native_dialog::FileDialog::new()
                .set_file_name(crate::i18n::format_ui!("{stem}-历史副本.{ext}", "{stem}-copy.{ext}"));
            if !ext.is_empty() {
                let filter_name = crate::i18n::format_ui!(
                    "原始格式副本 (*.{ext})",
                    "Original format (*.{ext})"
                );
                dialog = dialog.add_filter(filter_name, &[ext.as_str()]);
            }
            if let Some(path) = dialog.save_file() {
                self.message.clear();
                self.message_is_error = false;
                self.background(ctx, move || {
                    version.export_new_with_expected_ext(&ext, &path)?;
                    Ok(Response::Saved(path))
                });
            }
        }
        false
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
        title: crate::i18n::pick("本地版本历史提示", "Local version history").into(),
        detail: messages.join("；"),
        actions: vec![],
        tag: Some("local_history"),
        target_doc_uid: Some(uid),
    })
}

impl SheetApp {
    pub(crate) fn open_version_history_sidebar(&mut self, ctx: &egui::Context, original: &Path) {
        if self.app.version_history.begin_load(ctx, original) {
            self.open_non_ai_sidebar(crate::app_state::RightSidebarSlot::VersionHistory);
        }
    }

    pub(crate) fn draw_version_history_sidebar(&mut self, ctx: &egui::Context) {
        use crate::app_state::{CloseReason, RightSidebarSlot};
        if !self.is_non_ai_sidebar_open(RightSidebarSlot::VersionHistory) {
            return;
        }
        // An asynchronous timeline capture may outlive the workbook save itself.
        if self.tasks.history_warning.is_some() {
            ctx.request_repaint_after(std::time::Duration::from_millis(150));
        }
        let prefs = &self.app.prefs;
        self.app.version_history.retention_note = history_retention_note(
            prefs.local_history, prefs.backup_enabled && prefs.backup_on_save,
        );
        let close = self.app.version_history.show(ctx);
        if std::mem::take(&mut self.app.version_history.open_backup_center) {
            self.open_backup_center(None);
        }
        if close {
            self.close_non_ai_sidebar(RightSidebarSlot::VersionHistory, CloseReason::UserDismiss);
        }
    }

    pub(super) fn poll_history_warnings(&mut self) {
        let is_open = self.is_non_ai_sidebar_open(crate::app_state::RightSidebarSlot::VersionHistory);
        self.app
            .version_history
            .sync_source_path(is_open, self.wb.path.as_deref());
        // The save worker hands its last sender to the asynchronous history writer.
        // Only reload after both have finished, and never replace an in-flight preview.
        let waiting_for_save = is_open && self.tasks.history_warning.is_some();
        if let Some(notice) = warning(self.doc_uid, &mut self.tasks) {
            self.set_notice(notice);
        }
        if waiting_for_save && self.tasks.history_warning.is_none() {
            self.app.version_history.needs_reload = true;
        }
        for tab in &mut self.workspace.tabs {
            if let TabSlot::Parked(doc) = tab
                && let Some(notice) = warning(doc.core.doc_uid, &mut doc.core.tasks)
            {
                doc.state.load.push_notice(notice);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_history_refreshes_after_save_captures_complete() {
        let env = crate::test_env::TestEnv::new("open-history-save");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let path = env.path("history.xlsx");
        app.wb.path = Some(path.clone());
        sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
        app.open_version_history_sidebar(&ctx, &path);
        let (tx, rx) = mpsc::channel();
        app.tasks.history_warning = Some(rx);
        app.poll_history_warnings();
        assert!(!app.app.version_history.needs_reload);
        sheetcore::backup::timeline::capture(&storage_root().unwrap(), &path).unwrap();
        drop(tx);
        app.poll_history_warnings();
        assert!(app.app.version_history.needs_reload);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            let _ = ctx.run(Default::default(), |ctx| app.draw_version_history_sidebar(ctx));
            let history = &app.app.version_history;
            if !history.needs_reload && history.task.is_none() {
                assert_eq!(history.versions.len(), 1, "{}", history.message);
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("history list did not reload");
    }
}

#[cfg(test)]
#[test]
fn same_second_history_cards_highlight_only_the_displayed_snapshot() {
    use sheetcore::{Cell, Value, Workbook};
    let env = crate::test_env::TestEnv::new("history-one-card");
    let ctx = egui::Context::default();
    let path = env.path("ledger.xlsx");
    let root = storage_root().unwrap();
    for n in [10., 20., 30.] {
        let mut book = Workbook::new_blank();
        book.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Number(n),
                formula: None,
            },
        );
        sheetcore::xlsx::save_atomic(&path, &book).unwrap();
        timeline::capture(&root, &path).unwrap();
    }
    let mut panel = HistoryPanel {
        source: path.clone(),
        versions: timeline::list(&root, &path).unwrap(),
        ..Default::default()
    };
    assert_eq!(panel.versions.len(), 3);
    // 仅统一展示秒，底层版本各自独立。按卡片 Y 坐标核对选中行。
    let stamp = panel.versions[0].stamp.clone();
    for v in &mut panel.versions {
        v.stamp.clone_from(&stamp);
    }
    fn collect(s: &egui::Shape, needle: &str, ys: &mut Vec<f32>) {
        match s {
            egui::Shape::Text(t) if t.galley.text() == needle => ys.push(t.pos.y),
            egui::Shape::Vec(v) => v.iter().for_each(|s| collect(s, needle, ys)),
            _ => {}
        }
    }
    for (i, expected) in [(1, "20"), (0, "30"), (2, "10")] {
        panel.preview(&ctx, panel.versions[i].clone(), None);
        let start = std::time::Instant::now();
        while panel.task.is_some() {
            assert!(start.elapsed() < std::time::Duration::from_secs(10));
            panel.poll();
            std::thread::sleep(std::time::Duration::from_millis(3));
        }
        assert!(!panel.message_is_error, "{}", panel.message);
        assert_eq!(panel.preview[0].sample[0][0], expected);
        let mut render = || {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1420., 1520.),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    panel.show(ctx);
                },
            )
        };
        let _ = render();
        let out = render();
        let mut cards = Vec::new();
        let mut marks = Vec::new();
        for s in out.shapes {
            collect(&s.shape, &stamp, &mut cards);
            collect(
                &s.shape,
                crate::i18n::pick("预览中", "Previewing"),
                &mut marks,
            );
        }
        assert_eq!(cards.len(), 3);
        cards.sort_by(f32::total_cmp);
        assert_eq!(marks.len(), 1);
        assert!((cards[i] - marks[0]).abs() < 16., "{cards:?} {marks:?}");
    }
}

#[cfg(test)]
mod m5p2d_qa_history;
