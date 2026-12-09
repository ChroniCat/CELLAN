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
    versions: Vec<timeline::Version>,
    password: Option<(timeline::Version, String)>,
    preview: Vec<SheetPreview>,
    previewing_stamp: Option<String>,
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

fn compact_history_button(
    ui: &mut egui::Ui,
    label: &str,
    subtle: bool,
    active: bool,
) -> egui::Response {
    let pal = crate::theme::palette();
    let font = if active {
        crate::ui_kit::medium_in(ui.ctx(), crate::ui_kit::T_BODY)
    } else {
        egui::FontId::proportional(crate::ui_kit::T_BODY)
    };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font, egui::Color32::PLACEHOLDER);
    let (rect, resp) = ui.allocate_exact_size(
        egui::Vec2::new((galley.size().x + 20.0).max(58.0), 26.0),
        egui::Sense::click(),
    );
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let hov_t = crate::ui_kit::anim_hover(ui.ctx(), resp.id.with("vh_btn"), resp.hovered());
    let (fill, border, ink) = if active {
        (
            crate::ui_kit::lerp_color(pal.accent_tint, pal.hover, hov_t * 0.4),
            pal.accent,
            pal.accent,
        )
    } else if subtle {
        (
            if resp.is_pointer_button_down_on() {
                pal.pressed
            } else {
                crate::ui_kit::lerp_color(pal.surface_subtle(), pal.hover, hov_t)
            },
            crate::ui_kit::lerp_color(pal.chrome_separator(), pal.card_border, hov_t),
            crate::ui_kit::lerp_color(pal.text_weak, pal.text, hov_t),
        )
    } else {
        (
            if resp.is_pointer_button_down_on() {
                pal.pressed
            } else {
                crate::ui_kit::lerp_color(pal.card_bg, pal.hover, hov_t)
            },
            crate::ui_kit::lerp_color(pal.card_border, pal.accent, hov_t * 0.7),
            pal.text,
        )
    };
    ui.painter().rect(
        rect,
        5.0,
        fill,
        egui::Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    );
    let pos = egui::Align2::CENTER_CENTER
        .anchor_size(rect.center(), galley.size())
        .min;
    ui.painter().galley_with_override_text_color(pos, galley, ink);
    crate::ui_kit::focus_ring(ui, &resp, rect, 5.0);
    resp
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
        self.message_is_error = false;
        std::thread::spawn(move || {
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
        self.previewing_stamp = None;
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
        self.preview.clear();
        self.previewing_stamp = Some(version.stamp.clone());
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
                self.preview_gen = self.preview_gen.wrapping_add(1);
            }
            Ok(Response::Saved(path)) => {
                self.message = format!("副本已保存到 {}", path.display());
                self.message_is_error = false;
            }
            Err(e) => {
                self.message = e;
                self.message_is_error = true;
                if self.preview.is_empty() {
                    self.previewing_stamp = None;
                }
            }
        }
    }

    /// 渲染本地版本历史侧边栏；若用户点击关闭 `×` 则返回 `true`。
    pub fn show(&mut self, ctx: &egui::Context) -> bool {
        if self.needs_reload && !self.source.as_os_str().is_empty() {
            self.needs_reload = false;
            if let Some(root) = storage_root() {
                let path = self.source.clone();
                self.background(ctx, move || {
                    Ok(Response::List(timeline::list(&root, &path)?))
                });
            }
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
                        ui.add_enabled_ui(
                            self.task.is_none() && !self.source.as_os_str().is_empty(),
                            |ui| {
                                if crate::ui_kit::pill(ui, "刷新", "重新扫描当前工作簿的本地留存版本")
                                    .clicked()
                                {
                                    refresh = true;
                                }
                            },
                        );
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
                                        let file_name = if self.source.as_os_str().is_empty() {
                                            "当前工作簿尚未保存".to_string()
                                        } else {
                                            self.source
                                                .file_name()
                                                .unwrap_or_default()
                                                .to_string_lossy()
                                                .into_owned()
                                        };
                                        let hover_path = if self.source.as_os_str().is_empty() {
                                            "请先保存工作簿，之后保存时将自动留存本地版本快照".to_string()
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
                                                            (ui.available_width() - 24.0).max(40.0);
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
                                                                let (xr, xresp) =
                                                                    ui.allocate_exact_size(
                                                                        egui::Vec2::splat(18.0),
                                                                        egui::Sense::click(),
                                                                    );
                                                                if xresp.hovered() {
                                                                    ui.ctx().set_cursor_icon(
                                                                        egui::CursorIcon::PointingHand,
                                                                    );
                                                                    ui.painter().rect_filled(
                                                                        xr,
                                                                        4.0,
                                                                        msg_fg.gamma_multiply(0.14),
                                                                    );
                                                                }
                                                                crate::ui_icons::draw_mono(
                                                                    ui.painter(),
                                                                    xr.shrink(2.0),
                                                                    crate::ui_icons::Icon::Close,
                                                                    msg_fg,
                                                                );
                                                                if xresp
                                                                    .on_hover_text("关闭提示")
                                                                    .clicked()
                                                                {
                                                                    dismiss_msg = true;
                                                                }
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
                                                egui::RichText::new("输入工作簿的打开密码以预览此版本")
                                                    .font(crate::ui_kit::medium_in(ui.ctx(), 12.0))
                                                    .color(pal.warn_fg),
                                            );
                                            let r = crate::ui_kit::password_input(
                                                ui,
                                                "version_history_pw",
                                                pw,
                                                "输入工作簿密码",
                                            );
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
                                            if compact_history_button(ui, "解密预览", false, true)
                                                .clicked()
                                                || (!ime_composing
                                                    && r.lost_focus()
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
                                                        egui::RichText::new("当前没有已留存的版本")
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
                                                                    "当前工作簿尚未保存到本地，保存后即可在此查看历史快照。"
                                                                } else {
                                                                    "下次保存或自动保存后将在此显示历史快照。"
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
                                            let is_previewing = self.previewing_stamp.as_deref()
                                                == Some(version.stamp.as_str());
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
                                                                "最新".into(),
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
                                                                "最新",
                                                                egui::FontId::proportional(11.0),
                                                                pal.accent,
                                                            );
                                                        }
                                                        if is_previewing {
                                                            let g = ui.painter().layout_no_wrap(
                                                                "预览中".into(),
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
                                                                "预览中",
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
                                                        if compact_history_button(
                                                            ui,
                                                            "预览",
                                                            false,
                                                            is_previewing,
                                                        )
                                                        .clicked()
                                                        {
                                                            preview =
                                                                Some((version.clone(), None));
                                                            self.password = None;
                                                        }
                                                        if compact_history_button(
                                                            ui,
                                                            "另存为",
                                                            true,
                                                            false,
                                                        )
                                                        .on_hover_text(
                                                            "将该历史快照另存为独立工作簿副本",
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
                                                                            "（空工作表）",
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
        close_panel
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
        if self.app.version_history.show(ctx) {
            self.close_non_ai_sidebar(RightSidebarSlot::VersionHistory, CloseReason::UserDismiss);
        }
    }

    pub(super) fn poll_history_warnings(&mut self) {
        let is_open = self.is_non_ai_sidebar_open(crate::app_state::RightSidebarSlot::VersionHistory);
        self.app
            .version_history
            .sync_source_path(is_open, self.wb.path.as_deref());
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
