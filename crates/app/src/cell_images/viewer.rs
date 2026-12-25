//! Unified Full-Size Image Lightbox Viewer & Floating Picture Context Menu.
//!
//! Narrow-interface module: strictly zero references to `SheetApp`, `&mut Workbook`,
//! `&mut Sheet`, `&mut UndoStack`, or `&mut Net`.
//!
//! Supports both:
//! - In-cell embedded images (`DISPIMG`, nested image formulas, and remote `IMAGE("https://...")`)
//! - Floating worksheet pictures (`sheet.pictures[i]`, including lazy disk-backed & collab media)
//!
//! All textures are borrowed from the host's bounded `ImgCache` (M9 safe: zero leaked VRAM).

use eframe::egui::{self, Align2, Color32, FontId, Key, Pos2, Rect, Sense, Stroke, Vec2};
use sheetcore::model::cell_name;

use crate::i18n::{is_en, pick};
use crate::theme;
use crate::ui_icons::{self, Icon};
use crate::ui_kit;

/// Minimum and maximum viewer zoom factors.
pub(crate) const VIEWER_ZOOM_MIN: f32 = 0.10;
pub(crate) const VIEWER_ZOOM_MAX: f32 = 8.00;
const ZOOM_STEP: f32 = 1.25;

/// Target currently displayed in the Image Lightbox Viewer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ImageViewerTarget {
    /// Embedded or formula-resolved cell image at `(sheet, row, col)`.
    Embedded { sheet: usize, row: u32, col: u32 },
    /// Floating worksheet picture at `(sheet, index)` with identity fallback `(part, name)`.
    Floating {
        sheet: usize,
        index: usize,
        part: String,
        name: String,
    },
}

impl ImageViewerTarget {
    pub(crate) fn sheet(&self) -> usize {
        match *self {
            Self::Embedded { sheet, .. } | Self::Floating { sheet, .. } => sheet,
        }
    }
}

/// Ordered sheet gallery entry for Prev/Next navigation inside the lightbox.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ImageViewerEntry {
    pub(crate) target: ImageViewerTarget,
    pub(crate) sort_coord: (u32, u32),
}

/// Cached fingerprint for the sheet's image gallery list (avoids per-frame scanning).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct GalleryCacheStamp {
    pub(crate) doc_uid: u64,
    pub(crate) wb_epoch: u64,
    pub(crate) sheet_idx: usize,
    pub(crate) sheet_id: u64,
    pub(crate) cell_rev: u64,
    pub(crate) pics_fp: u64,
}

/// Texture / loading status resolved by the host for the currently viewed target.
pub(crate) enum ImageViewerMedia {
    /// Decoded GPU texture ready for display, with natural full-res pixel dimensions.
    Ready {
        texture_id: egui::TextureId,
        natural_size: (u32, u32),
    },
    /// Background decode or network/collab transfer in progress.
    Loading { message: String },
    /// Remote `IMAGE("https://...")` is blocked by default workbook link policy.
    RemoteBlocked { url: String },
    /// Unavailable / failed to decode / missing media asset.
    Error { title: String, detail: String },
}

/// Read-only metadata & permission snapshot passed by the host each frame.
pub(crate) struct ImageViewerView {
    pub(crate) title: String,
    pub(crate) badge_label: String,
    pub(crate) ext: String,
    pub(crate) byte_len: Option<usize>,
    pub(crate) natural_size: Option<(u32, u32)>,
    pub(crate) crop: [f32; 4],
    pub(crate) base_rot_deg: f32,
    pub(crate) media: ImageViewerMedia,
    /// True when viewing a local direct `DISPIMG` cell image that can be moved to floating.
    pub(crate) can_move_to_floating: bool,
    /// True when viewing a cell image that can be copied out as a floating picture (keeps cell).
    pub(crate) can_extract_to_floating: bool,
    /// Optional tooltip/reason why converting embedded -> floating is disabled.
    pub(crate) float_disabled_reason: Option<String>,
    /// True when viewing a floating picture that can be embedded into its anchor cell.
    pub(crate) can_embed_to_cell: bool,
    /// Optional tooltip/reason why embedding floating -> cell is disabled.
    pub(crate) embed_disabled_reason: Option<String>,
    /// True when viewing an embedded/formula cell so "Edit Formula" is available.
    pub(crate) is_cell_image: bool,
    /// True when raw bytes can be copied or saved to disk.
    pub(crate) has_exportable_bytes: bool,
    /// Current 1-based position and total count in the current sheet's image gallery.
    pub(crate) gallery_pos: Option<(usize, usize)>,
}

/// Actions emitted by [`ImageViewerModal::show`] for the host to execute.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ImageViewerEvent {
    None,
    Close,
    StepGallery(i32),
    EnableRemoteLinks,
    ConvertEmbeddedToFloating { clear_source: bool },
    EmbedFloatingToCell,
    CopyImage,
    SaveImageAs,
    EditCellFormula,
}

/// Modal state for the unified Image Lightbox Viewer.
#[derive(Clone, Debug)]
pub(crate) struct ImageViewerModal {
    pub(crate) doc_uid: u64,
    pub(crate) target: ImageViewerTarget,
    pub(crate) opened_pass: u64,
    pub(crate) fit_mode: bool,
    pub(crate) zoom: f32,
    pub(crate) pan: Vec2,
    pub(crate) view_rot_steps: u8,
    pub(crate) show_raw_uncropped: bool,
    pub(crate) gallery_stamp: GalleryCacheStamp,
    pub(crate) gallery: Vec<ImageViewerEntry>,
}

impl ImageViewerModal {
    pub(crate) fn new(doc_uid: u64, target: ImageViewerTarget, opened_pass: u64) -> Self {
        Self {
            doc_uid,
            target,
            opened_pass,
            fit_mode: true,
            zoom: 1.0,
            pan: Vec2::ZERO,
            view_rot_steps: 0,
            show_raw_uncropped: false,
            gallery_stamp: GalleryCacheStamp::default(),
            gallery: Vec::new(),
        }
    }

    /// Switch to a new target inside the same lightbox session, resetting pan/zoom/rotation.
    pub(crate) fn switch_target(&mut self, target: ImageViewerTarget) {
        self.target = target;
        self.reset_view();
    }

    pub(crate) fn reset_view(&mut self) {
        self.fit_mode = true;
        self.zoom = 1.0;
        self.pan = Vec2::ZERO;
        self.view_rot_steps = 0;
        self.show_raw_uncropped = false;
    }

    pub(crate) fn zoom_by(&mut self, factor: f32, current_effective_zoom: f32) {
        let base = if self.fit_mode {
            current_effective_zoom.max(VIEWER_ZOOM_MIN)
        } else {
            self.zoom
        };
        self.fit_mode = false;
        self.zoom = (base * factor).clamp(VIEWER_ZOOM_MIN, VIEWER_ZOOM_MAX);
    }

    pub(crate) fn set_actual_size(&mut self) {
        self.fit_mode = false;
        self.zoom = 1.0;
        self.pan = Vec2::ZERO;
    }

    pub(crate) fn set_fit_mode(&mut self) {
        self.fit_mode = true;
        self.pan = Vec2::ZERO;
    }

    pub(crate) fn rotate_cw(&mut self) {
        self.view_rot_steps = (self.view_rot_steps + 1) % 4;
    }

    pub(crate) fn rotate_ccw(&mut self) {
        self.view_rot_steps = (self.view_rot_steps + 3) % 4;
    }

    /// Desired max texture dimension in physical pixels for the current viewport and zoom.
    pub(crate) fn desired_texture_px(&self, ctx: &egui::Context) -> f32 {
        let screen = ctx.screen_rect().size();
        let base = (screen.x.max(screen.y) * 0.85).max(512.0);
        let scale = if self.fit_mode {
            1.0
        } else {
            self.zoom.clamp(1.0, 4.0)
        };
        (base * scale * ctx.pixels_per_point()).clamp(512.0, 4096.0)
    }

    /// Find current index in cached gallery.
    pub(crate) fn gallery_index(&self) -> Option<usize> {
        self.gallery.iter().position(|e| e.target == self.target)
    }

    /// Step to previous (`delta < 0`) or next (`delta > 0`) image in the sheet gallery (wrapping).
    pub(crate) fn step_gallery(&mut self, delta: i32) -> bool {
        let len = self.gallery.len();
        if len <= 1 {
            return false;
        }
        let cur = self.gallery_index().unwrap_or(0) as isize;
        let next = (cur + delta as isize).rem_euclid(len as isize) as usize;
        if let Some(entry) = self.gallery.get(next) {
            let target = entry.target.clone();
            self.switch_target(target);
            true
        } else {
            false
        }
    }

    /// Render the full-viewport Lightbox overlay and return any host event triggered this frame.
    pub(crate) fn show(&mut self, ctx: &egui::Context, view: &ImageViewerView) -> ImageViewerEvent {
        let pal = theme::palette();
        let en = is_en();
        let screen = ctx.screen_rect();
        let mut event = ImageViewerEvent::None;

        // Keyboard shortcuts (viewer is modal while open, so handle directly).
        let (esc, left, right, zoom_in_k, zoom_out_k, fit_k, one_k, rot_k) = ctx.input(|i| {
            let no_ctrl_alt = !i.modifiers.ctrl && !i.modifiers.command && !i.modifiers.alt;
            (
                i.key_pressed(Key::Escape),
                no_ctrl_alt && i.key_pressed(Key::ArrowLeft),
                no_ctrl_alt && i.key_pressed(Key::ArrowRight),
                i.key_pressed(Key::Plus) || i.key_pressed(Key::Equals),
                i.key_pressed(Key::Minus),
                i.key_pressed(Key::Num0),
                i.key_pressed(Key::Num1),
                no_ctrl_alt && i.key_pressed(Key::R),
            )
        });
        if esc {
            return ImageViewerEvent::Close;
        }
        let has_gallery_nav = view.gallery_pos.is_some_and(|(_, total)| total > 1);
        if left && has_gallery_nav {
            return ImageViewerEvent::StepGallery(-1);
        }
        if right && has_gallery_nav {
            return ImageViewerEvent::StepGallery(1);
        }
        if rot_k {
            self.rotate_cw();
        }
        if fit_k {
            self.set_fit_mode();
        }
        if one_k {
            self.set_actual_size();
        }

        // Compute centered viewer card geometry.
        let card_w = (screen.width() * 0.88)
            .clamp(440.0_f32.min(screen.width() - 24.0), 1280.0)
            .min((screen.width() - 24.0).max(260.0));
        let card_h = (screen.height() * 0.88)
            .clamp(340.0_f32.min(screen.height() - 24.0), 860.0)
            .min((screen.height() - 24.0).max(220.0));
        let card_rect = Rect::from_center_size(screen.center(), Vec2::new(card_w, card_h));

        // 1) Full-viewport dimmed modal scrim that absorbs pointer input behind the viewer.
        let can_backdrop_close = ctx.cumulative_pass_nr() > self.opened_pass;
        let scrim_col = if pal.theme == theme::AppTheme::HighContrast {
            Color32::from_rgba_unmultiplied(0, 0, 0, 220)
        } else {
            Color32::from_rgba_unmultiplied(12, 16, 24, 172)
        };
        egui::Area::new(egui::Id::new("cellan_image_viewer_scrim"))
            .order(egui::Order::Foreground)
            .fixed_pos(screen.min)
            .interactable(true)
            .show(ctx, |ui| {
                let (rect, resp) = ui.allocate_exact_size(screen.size(), Sense::click());
                ui.painter().rect_filled(rect, 0.0, scrim_col);
                if can_backdrop_close
                    && resp.clicked()
                    && resp
                        .interact_pointer_pos()
                        .is_none_or(|p| !card_rect.contains(p))
                {
                    event = ImageViewerEvent::Close;
                }
            });
        if event != ImageViewerEvent::None {
            return event;
        }

        // Compute effective crop/rotation and natural dimensions for zoom math.
        let has_pic_transform =
            view.crop.iter().any(|&v| v > 1e-4) || view.base_rot_deg.rem_euclid(360.0).abs() > 0.5;
        let active_crop = if self.show_raw_uncropped {
            [0.0; 4]
        } else {
            view.crop
        };
        let active_rot_deg = if self.show_raw_uncropped {
            f32::from(self.view_rot_steps) * 90.0
        } else {
            (view.base_rot_deg + f32::from(self.view_rot_steps) * 90.0).rem_euclid(360.0)
        };

        // 2) Main Lightbox card on top of scrim.
        let mut effective_zoom_out = self.zoom;
        egui::Area::new(egui::Id::new("cellan_image_viewer_card"))
            .order(egui::Order::Foreground)
            .fixed_pos(card_rect.min)
            .default_size(card_rect.size())
            .show(ctx, |ui| {
                let frame = egui::Frame::NONE
                    .fill(pal.dialog_bg)
                    .stroke(Stroke::new(
                        if pal.theme == theme::AppTheme::HighContrast {
                            2.0_f32
                        } else {
                            1.0_f32
                        },
                        pal.card_border,
                    ))
                    .corner_radius(10.0)
                    .shadow(ui_kit::dialog_shadow(pal))
                    .inner_margin(egui::Margin::ZERO);
                frame.show(ui, |ui| {
                    ui.set_min_size(card_rect.size());
                    ui.set_max_size(card_rect.size());
                    ui.spacing_mut().item_spacing = Vec2::ZERO;

                    // --- Header Bar (44 px) ---
                    let header_h = 44.0;
                    let footer_h = 46.0;
                    let canvas_h = (card_rect.height() - header_h - footer_h).max(120.0);

                    ui.allocate_ui_with_layout(
                        Vec2::new(card_rect.width(), header_h),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.add_space(14.0);
                            let (ic_rect, _) = ui.allocate_exact_size(Vec2::splat(16.0), Sense::hover());
                            ui_icons::draw_mono(ui.painter(), ic_rect, Icon::Image, pal.accent);
                            ui.add_space(8.0);
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(&view.title)
                                        .font(ui_kit::medium_in(ctx, 13.0))
                                        .color(pal.text),
                                )
                                .truncate(),
                            );
                            ui.add_space(8.0);
                            ui_kit::StatusBadge::new(
                                ui,
                                &view.badge_label,
                                pal.accent_tint,
                                pal.accent,
                                pal.brand_ink(),
                                true,
                            )
                            .show(ui);

                            if let Some(meta) = format_image_meta(view.natural_size, &view.ext, view.byte_len) {
                                ui.add_space(10.0);
                                ui.label(
                                    egui::RichText::new(meta)
                                        .size(11.0)
                                        .color(pal.text_weak),
                                );
                            }

                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.add_space(10.0);
                                if ui_kit::close_icon_button(ui, pick("关闭 (Esc)", "Close (Esc)"))
                                    .clicked()
                                {
                                    event = ImageViewerEvent::Close;
                                }
                                if let Some((pos, total)) = view.gallery_pos
                                    && total > 1
                                {
                                    ui.add_space(8.0);
                                    ui.label(
                                        egui::RichText::new(format!("{pos} / {total}"))
                                            .size(12.0)
                                            .color(pal.text_weak),
                                    );
                                }
                            });
                        },
                    );

                    // Top hairline divider
                    let (div1, _) = ui.allocate_exact_size(Vec2::new(card_rect.width(), 1.0), Sense::hover());
                    ui.painter().hline(
                        div1.x_range(),
                        div1.center().y,
                        Stroke::new(1.0_f32, pal.card_border),
                    );

                    // --- Interactive Image Canvas ---
                    let canvas_size = Vec2::new(card_rect.width(), (canvas_h - 2.0).max(100.0));
                    let (canvas_rect, canvas_resp) =
                        ui.allocate_exact_size(canvas_size, Sense::click_and_drag());
                    let canvas_bg = if pal.theme.is_dark() {
                        Color32::from_rgb(18, 21, 27)
                    } else {
                        pal.surface_subtle()
                    };
                    let cp = ui.painter().with_clip_rect(canvas_rect);
                    cp.rect_filled(canvas_rect, 0.0, canvas_bg);

                    match &view.media {
                        ImageViewerMedia::Ready {
                            texture_id,
                            natural_size,
                        } => {
                            let u0 = active_crop[0].clamp(0.0, 0.9);
                            let v0 = active_crop[1].clamp(0.0, 0.9);
                            let u1 = (1.0 - active_crop[2]).clamp((u0 + 0.02).min(1.0), 1.0);
                            let v1 = (1.0 - active_crop[3]).clamp((v0 + 0.02).min(1.0), 1.0);
                            let uv = Rect::from_min_max(Pos2::new(u0, v0), Pos2::new(u1, v1));

                            let eff_nat_w = (natural_size.0.max(1) as f32 * (u1 - u0)).max(1.0);
                            let eff_nat_h = (natural_size.1.max(1) as f32 * (v1 - v0)).max(1.0);
                            let rad = active_rot_deg.to_radians();
                            let (sin_a, cos_a) = (rad.sin().abs(), rad.cos().abs());
                            let rot_bbox_w = eff_nat_w * cos_a + eff_nat_h * sin_a;
                            let rot_bbox_h = eff_nat_w * sin_a + eff_nat_h * cos_a;

                            let avail_w = (canvas_rect.width() - 56.0).max(64.0);
                            let avail_h = (canvas_rect.height() - 40.0).max(64.0);
                            let fit_zoom = (avail_w / rot_bbox_w)
                                .min(avail_h / rot_bbox_h)
                                .clamp(VIEWER_ZOOM_MIN, VIEWER_ZOOM_MAX);

                            let cur_zoom = if self.fit_mode {
                                fit_zoom
                            } else {
                                self.zoom.clamp(VIEWER_ZOOM_MIN, VIEWER_ZOOM_MAX)
                            };

                            // Handle keyboard zoom +/- now that fit_zoom is known.
                            if zoom_in_k {
                                self.zoom_by(ZOOM_STEP, cur_zoom);
                            } else if zoom_out_k {
                                self.zoom_by(1.0 / ZOOM_STEP, cur_zoom);
                            }

                            // Mouse wheel zoom over canvas.
                            if canvas_resp.hovered() {
                                let scroll_y = ctx.input(|i| i.smooth_scroll_delta.y);
                                if scroll_y.abs() > 0.5 {
                                    let factor = if scroll_y > 0.0 { 1.15 } else { 1.0 / 1.15 };
                                    self.zoom_by(factor, cur_zoom);
                                }
                            }

                            // Double-click canvas toggles Fit <-> 100% (or 200% if image is tiny).
                            if canvas_resp.double_clicked() {
                                if self.fit_mode {
                                    self.fit_mode = false;
                                    self.zoom = if fit_zoom >= 0.95 && fit_zoom <= 1.05 {
                                        2.0
                                    } else {
                                        1.0
                                    };
                                    self.pan = Vec2::ZERO;
                                } else {
                                    self.set_fit_mode();
                                }
                            }

                            // Drag to pan image.
                            if canvas_resp.dragged() {
                                let delta = canvas_resp.drag_delta();
                                if delta != Vec2::ZERO {
                                    self.pan += delta;
                                    let max_x = ((rot_bbox_w * cur_zoom) * 0.65).max(canvas_rect.width() * 0.45);
                                    let max_y = ((rot_bbox_h * cur_zoom) * 0.65).max(canvas_rect.height() * 0.45);
                                    self.pan.x = self.pan.x.clamp(-max_x, max_x);
                                    self.pan.y = self.pan.y.clamp(-max_y, max_y);
                                }
                                ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
                            } else if canvas_resp.hovered() && !self.fit_mode {
                                ctx.set_cursor_icon(egui::CursorIcon::Grab);
                            }

                            let draw_zoom = if self.fit_mode { fit_zoom } else { self.zoom };
                            effective_zoom_out = draw_zoom;
                            let draw_size = Vec2::new(eff_nat_w * draw_zoom, eff_nat_h * draw_zoom);
                            let center = canvas_rect.center() + self.pan;
                            let img_rect = Rect::from_center_size(center, draw_size);

                            // Subtle checkerboard matte behind transparent images.
                            let bbox_rect = Rect::from_center_size(
                                center,
                                Vec2::new(rot_bbox_w * draw_zoom, rot_bbox_h * draw_zoom),
                            )
                            .intersect(canvas_rect);
                            if bbox_rect.is_positive() {
                                paint_checkerboard(&cp, bbox_rect, pal);
                            }

                            if active_rot_deg.abs() > 0.01 {
                                let (sin_r, cos_r) = active_rot_deg.to_radians().sin_cos();
                                let rot = |pt: Pos2| -> Pos2 {
                                    let dx = pt.x - center.x;
                                    let dy = pt.y - center.y;
                                    Pos2::new(
                                        center.x + dx * cos_r - dy * sin_r,
                                        center.y + dx * sin_r + dy * cos_r,
                                    )
                                };
                                let mut mesh = egui::Mesh::with_texture(*texture_id);
                                mesh.vertices.push(egui::epaint::Vertex {
                                    pos: rot(img_rect.left_top()),
                                    uv: uv.left_top(),
                                    color: Color32::WHITE,
                                });
                                mesh.vertices.push(egui::epaint::Vertex {
                                    pos: rot(img_rect.right_top()),
                                    uv: uv.right_top(),
                                    color: Color32::WHITE,
                                });
                                mesh.vertices.push(egui::epaint::Vertex {
                                    pos: rot(img_rect.right_bottom()),
                                    uv: uv.right_bottom(),
                                    color: Color32::WHITE,
                                });
                                mesh.vertices.push(egui::epaint::Vertex {
                                    pos: rot(img_rect.left_bottom()),
                                    uv: uv.left_bottom(),
                                    color: Color32::WHITE,
                                });
                                mesh.add_triangle(0, 1, 2);
                                mesh.add_triangle(0, 2, 3);
                                cp.add(egui::Shape::mesh(mesh));
                            } else {
                                cp.image(*texture_id, img_rect, uv, Color32::WHITE);
                                cp.rect_stroke(
                                    img_rect,
                                    0.0,
                                    Stroke::new(1.0_f32, pal.card_border),
                                    egui::StrokeKind::Outside,
                                );
                            }
                        }
                        ImageViewerMedia::Loading { message } => {
                            cp.text(
                                canvas_rect.center(),
                                Align2::CENTER_CENTER,
                                message,
                                FontId::proportional(13.0),
                                pal.text_weak,
                            );
                        }
                        ImageViewerMedia::RemoteBlocked { url } => {
                            let box_w = (canvas_rect.width() - 64.0).clamp(240.0, 520.0);
                            let box_rect = Rect::from_center_size(
                                canvas_rect.center(),
                                Vec2::new(box_w, 160.0),
                            );
                            let mut child = ui.new_child(
                                egui::UiBuilder::new()
                                    .max_rect(box_rect)
                                    .layout(egui::Layout::top_down(egui::Align::Center)),
                            );
                            child.spacing_mut().item_spacing.y = 10.0;
                            ui_kit::state_banner(
                                &mut child,
                                ui_kit::StateKind::Warn,
                                pick("远程 HTTPS 图片默认已阻止加载", "Remote HTTPS Image Blocked"),
                                &format!(
                                    "{}\n{url}",
                                    pick(
                                        "出于安全保护，当前工作簿尚未允许加载外部 HTTPS 图片。",
                                        "External HTTPS images are blocked until allowed for this workbook."
                                    )
                                ),
                            );
                            child.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
                                if ui_kit::compact_primary_button(
                                    ui,
                                    pick("允许加载此工作簿 HTTPS 图片", "Allow HTTPS Images"),
                                )
                                .clicked()
                                {
                                    event = ImageViewerEvent::EnableRemoteLinks;
                                }
                                if ui_kit::compact_button(ui, pick("编辑公式", "Edit Formula"))
                                    .clicked()
                                {
                                    event = ImageViewerEvent::EditCellFormula;
                                }
                            });
                        }
                        ImageViewerMedia::Error { title, detail } => {
                            let box_w = (canvas_rect.width() - 64.0).clamp(240.0, 480.0);
                            let box_rect = Rect::from_center_size(
                                canvas_rect.center(),
                                Vec2::new(box_w, 130.0),
                            );
                            let mut child = ui.new_child(
                                egui::UiBuilder::new()
                                    .max_rect(box_rect)
                                    .layout(egui::Layout::top_down(egui::Align::Center)),
                            );
                            child.spacing_mut().item_spacing.y = 10.0;
                            ui_kit::state_banner(
                                &mut child,
                                ui_kit::StateKind::Error,
                                title,
                                detail,
                            );
                            if view.is_cell_image
                                && ui_kit::compact_button(&mut child, pick("编辑公式", "Edit Formula"))
                                    .clicked()
                            {
                                event = ImageViewerEvent::EditCellFormula;
                            }
                        }
                    }

                    // Overlay Prev / Next chevrons when the sheet has multiple images.
                    if has_gallery_nav {
                        let btn_sz = Vec2::new(32.0, 56.0);
                        let prev_rect = Rect::from_center_size(
                            Pos2::new(canvas_rect.left() + 24.0, canvas_rect.center().y),
                            btn_sz,
                        );
                        let next_rect = Rect::from_center_size(
                            Pos2::new(canvas_rect.right() - 24.0, canvas_rect.center().y),
                            btn_sz,
                        );
                        if draw_canvas_nav_chevron(
                            ui,
                            prev_rect,
                            true,
                            pick("上一张 (←)", "Previous (←)"),
                        ) {
                            event = ImageViewerEvent::StepGallery(-1);
                        }
                        if draw_canvas_nav_chevron(
                            ui,
                            next_rect,
                            false,
                            pick("下一张 (→)", "Next (→)"),
                        ) {
                            event = ImageViewerEvent::StepGallery(1);
                        }
                    }

                    // Bottom hairline divider
                    let (div2, _) = ui.allocate_exact_size(Vec2::new(card_rect.width(), 1.0), Sense::hover());
                    ui.painter().hline(
                        div2.x_range(),
                        div2.center().y,
                        Stroke::new(1.0_f32, pal.card_border),
                    );

                    // --- Bottom Action Toolbar (46 px) ---
                    ui.allocate_ui_with_layout(
                        Vec2::new(card_rect.width(), footer_h),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.add_space(12.0);
                            ui.spacing_mut().item_spacing.x = 6.0;

                            let ready = matches!(view.media, ImageViewerMedia::Ready { .. });
                            ui.add_enabled_ui(ready, |ui| {
                                if ui_kit::compact_button(ui, "−")
                                    .on_hover_text(pick("缩小 (-)", "Zoom Out (-)"))
                                    .clicked()
                                {
                                    self.zoom_by(1.0 / ZOOM_STEP, effective_zoom_out);
                                }
                                let pct_lbl = format!("{:.0}%", (effective_zoom_out * 100.0).round());
                                ui.label(
                                    egui::RichText::new(pct_lbl)
                                        .size(12.0)
                                        .color(pal.text),
                                );
                                if ui_kit::compact_button(ui, "+")
                                    .on_hover_text(pick("放大 (+)", "Zoom In (+)"))
                                    .clicked()
                                {
                                    self.zoom_by(ZOOM_STEP, effective_zoom_out);
                                }
                                if ui_kit::compact_toggle_button(
                                    ui,
                                    pick("适应窗口", "Fit"),
                                    self.fit_mode,
                                )
                                .on_hover_text(pick("缩放以完整适应窗口 (0)", "Fit to Window (0)"))
                                .clicked()
                                {
                                    self.set_fit_mode();
                                }
                                let is_100 = !self.fit_mode && (self.zoom - 1.0).abs() < 0.02;
                                if ui_kit::compact_toggle_button(
                                    ui,
                                    pick("1:1 原图", "1:1"),
                                    is_100,
                                )
                                .on_hover_text(pick("按原始像素大小查看 (1)", "Actual Pixels (1)"))
                                .clicked()
                                {
                                    self.set_actual_size();
                                }
                                if ui_kit::compact_button(ui, pick("左转90°", "Rotate L"))
                                    .on_hover_text(pick("仅预览旋转，不修改工作簿", "Preview rotation only"))
                                    .clicked()
                                {
                                    self.rotate_ccw();
                                }
                                if ui_kit::compact_button(ui, pick("右转90°", "Rotate R"))
                                    .on_hover_text(pick("仅预览旋转，不修改工作簿 (R)", "Preview rotation only (R)"))
                                    .clicked()
                                {
                                    self.rotate_cw();
                                }
                                if !view.is_cell_image && has_pic_transform {
                                    let raw_lbl = if en { "Original" } else { "未裁剪原图" };
                                    if ui_kit::compact_toggle_button(
                                        ui,
                                        raw_lbl,
                                        self.show_raw_uncropped,
                                    )
                                    .on_hover_text(pick(
                                        "切换查看未裁剪/未旋转的原始图片",
                                        "Toggle uncropped original image",
                                    ))
                                    .clicked()
                                    {
                                        self.show_raw_uncropped = !self.show_raw_uncropped;
                                        self.pan = Vec2::ZERO;
                                    }
                                }
                            });

                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.add_space(12.0);
                                ui.spacing_mut().item_spacing.x = 6.0;

                                // Primary object-conversion action
                                if view.is_cell_image {
                                    if view.can_move_to_floating {
                                        let enabled = view.float_disabled_reason.is_none();
                                        let resp = ui.add_enabled_ui(enabled, |ui| {
                                            ui_kit::compact_primary_button(
                                                ui,
                                                pick("转为浮动图片", "Float Over Cells"),
                                            )
                                        }).inner;
                                        let tip = view.float_disabled_reason.as_deref().unwrap_or(pick(
                                            "将图片从单元格移出为可自由拖动缩放的浮动图片（可撤销）",
                                            "Convert in-cell image to a floating picture (undoable)",
                                        ));
                                        if resp.on_hover_text(tip).clicked() && enabled {
                                            event = ImageViewerEvent::ConvertEmbeddedToFloating {
                                                clear_source: true,
                                            };
                                        }
                                    } else if view.can_extract_to_floating {
                                        let enabled = view.float_disabled_reason.is_none();
                                        let resp = ui.add_enabled_ui(enabled, |ui| {
                                            ui_kit::compact_primary_button(
                                                ui,
                                                pick("提取为浮动图片", "Extract as Floating"),
                                            )
                                        }).inner;
                                        let tip = view.float_disabled_reason.as_deref().unwrap_or(pick(
                                            "生成浮动图片副本并保留原单元格内容/公式",
                                            "Create a floating picture copy while keeping the cell formula",
                                        ));
                                        if resp.on_hover_text(tip).clicked() && enabled {
                                            event = ImageViewerEvent::ConvertEmbeddedToFloating {
                                                clear_source: false,
                                            };
                                        }
                                    }
                                } else {
                                    let enabled = view.can_embed_to_cell
                                        && view.embed_disabled_reason.is_none();
                                    let resp = ui.add_enabled_ui(enabled, |ui| {
                                        ui_kit::compact_primary_button(
                                            ui,
                                            pick("嵌入单元格", "Place in Cell"),
                                        )
                                    }).inner;
                                    let tip = view.embed_disabled_reason.as_deref().unwrap_or(pick(
                                        "将此浮动图片嵌入锚点单元格（随行排序筛选，可撤销）",
                                        "Embed this floating picture into its anchor cell (undoable)",
                                    ));
                                    if resp.on_hover_text(tip).clicked() && enabled {
                                        event = ImageViewerEvent::EmbedFloatingToCell;
                                    }
                                }

                                // Save As & Copy
                                ui.add_enabled_ui(view.has_exportable_bytes, |ui| {
                                    if ui_kit::compact_button(ui, pick("另存为图片…", "Save As…"))
                                        .clicked()
                                    {
                                        event = ImageViewerEvent::SaveImageAs;
                                    }
                                    if ui_kit::compact_button(ui, pick("复制图片", "Copy"))
                                        .on_hover_text(pick(
                                            "复制到系统剪贴板，可粘贴到表格或其他软件",
                                            "Copy image to system clipboard",
                                        ))
                                        .clicked()
                                    {
                                        event = ImageViewerEvent::CopyImage;
                                    }
                                });

                                if view.is_cell_image {
                                    if ui_kit::compact_button(ui, pick("编辑公式", "Formula"))
                                        .on_hover_text(pick(
                                            "关闭预览并编辑该单元格的公式（也可按 F2 或点击编辑栏）",
                                            "Close preview and edit the cell formula (or press F2)",
                                        ))
                                        .clicked()
                                    {
                                        event = ImageViewerEvent::EditCellFormula;
                                    }
                                }
                            });
                        },
                    );
                });
            });

        event
    }
}

fn format_image_meta(size: Option<(u32, u32)>, ext: &str, byte_len: Option<usize>) -> Option<String> {
    let mut parts = Vec::new();
    if let Some((w, h)) = size
        && w > 0
        && h > 0
    {
        parts.push(format!("{w} × {h} px"));
    }
    let ext_up = ext.trim().to_ascii_uppercase();
    if !ext_up.is_empty() {
        parts.push(ext_up);
    }
    if let Some(bytes) = byte_len
        && bytes > 0
    {
        if bytes >= 1024 * 1024 {
            parts.push(format!("{:.2} MB", bytes as f64 / (1024.0 * 1024.0)));
        } else if bytes >= 1024 {
            parts.push(format!("{:.1} KB", bytes as f64 / 1024.0));
        } else {
            parts.push(format!("{bytes} B"));
        }
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

fn paint_checkerboard(painter: &egui::Painter, rect: Rect, pal: theme::ThemePalette) {
    if pal.theme == theme::AppTheme::HighContrast {
        painter.rect_filled(rect, 0.0, pal.grid_bg);
        return;
    }
    let (c_a, c_b) = if pal.theme.is_dark() {
        (Color32::from_rgb(36, 40, 48), Color32::from_rgb(46, 51, 61))
    } else {
        (Color32::from_rgb(245, 246, 248), Color32::from_rgb(230, 233, 238))
    };
    painter.rect_filled(rect, 0.0, c_a);
    let tile = 12.0_f32;
    let cols = ((rect.width() / tile).ceil() as usize).min(140);
    let rows = ((rect.height() / tile).ceil() as usize).min(100);
    let step_x = if cols > 0 { (rect.width() / cols as f32).max(tile) } else { tile };
    let step_y = if rows > 0 { (rect.height() / rows as f32).max(tile) } else { tile };
    let mut y = rect.top();
    let mut r_idx = 0usize;
    while y < rect.bottom() {
        let y2 = (y + step_y).min(rect.bottom());
        let mut x = rect.left();
        let mut c_idx = 0usize;
        while x < rect.right() {
            if (r_idx + c_idx) % 2 == 1 {
                let x2 = (x + step_x).min(rect.right());
                painter.rect_filled(
                    Rect::from_min_max(Pos2::new(x, y), Pos2::new(x2, y2)),
                    0.0,
                    c_b,
                );
            }
            x += step_x;
            c_idx += 1;
        }
        y += step_y;
        r_idx += 1;
    }
}

fn draw_canvas_nav_chevron(
    ui: &mut egui::Ui,
    rect: Rect,
    is_left: bool,
    tip: &str,
) -> bool {
    let pal = theme::palette();
    let resp = ui.interact(
        rect,
        ui.id().with(if is_left { "img_viewer_prev" } else { "img_viewer_next" }),
        Sense::click(),
    );
    let bg = if resp.is_pointer_button_down_on() {
        pal.pressed
    } else if resp.hovered() {
        pal.hover
    } else {
        Color32::from_rgba_unmultiplied(pal.card_bg.r(), pal.card_bg.g(), pal.card_bg.b(), 210)
    };
    ui.painter().rect(
        rect,
        6.0,
        bg,
        Stroke::new(1.0_f32, if resp.hovered() { pal.accent } else { pal.card_border }),
        egui::StrokeKind::Inside,
    );
    let c = rect.center();
    let dx = if is_left { -4.0 } else { 4.0 };
    ui.painter().add(egui::Shape::line(
        vec![
            Pos2::new(c.x - dx, c.y - 7.0),
            Pos2::new(c.x + dx, c.y),
            Pos2::new(c.x - dx, c.y + 7.0),
        ],
        Stroke::new(2.0_f32, if resp.hovered() { pal.accent } else { pal.text }),
    ));
    ui_kit::a11y_name(&resp, tip, true, None);
    resp.on_hover_text(tip).clicked()
}

// ============================================================================
// Floating Picture Context Menu
// ============================================================================

/// Actions available from the floating picture right-click context menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PicCtxAction {
    PreviewLarge,
    EmbedInCell,
    FitToCell,
    Rotate90,
    OpenCropDialog,
    BringToFront,
    SendToBack,
    Copy,
    Duplicate,
    SaveAs,
    Delete,
}

/// Floating picture dedicated right-click context menu (mirrors `shape_ui::draw_shape_context_menu`).
/// Returns `(selected_action, should_close, occupied_rect)`.
pub(crate) fn draw_picture_context_menu(
    ctx: &egui::Context,
    pos: Pos2,
    can_edit_objects: bool,
    anchor: (u32, u32),
) -> (Option<PicCtxAction>, bool, Rect) {
    let mut act: Option<PicCtxAction> = None;
    let mut close = false;
    let screen = ctx.screen_rect().shrink(6.0);
    let anchor_lbl = cell_name(anchor.0, anchor.1);
    let embed_label = if is_en() {
        format!("Place in Cell ({anchor_lbl})")
    } else {
        format!("嵌入单元格 ({anchor_lbl})")
    };

    let area = egui::Area::new(egui::Id::new("pic_ctx_menu_popup"))
        .fixed_pos(pos)
        .constrain_to(screen)
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            ui_kit::popup_frame(ui.style()).show(ui, |ui| {
                ui.set_width(214.0);
                ui.spacing_mut().item_spacing.y = 2.0;
                let mut item = |ui: &mut egui::Ui,
                                icon: Icon,
                                label: &str,
                                shortcut: &str,
                                enabled: bool,
                                out_act: PicCtxAction| {
                    let pal = theme::palette();
                    let sense = if enabled { Sense::click() } else { Sense::hover() };
                    let (r, resp) = ui.allocate_exact_size(Vec2::new(206.0, 26.0), sense);
                    if enabled && resp.hovered() {
                        ui.painter().rect_filled(r, 4.0, pal.hover);
                    }
                    let fg = if enabled { pal.text } else { pal.text_muted };
                    let sub_fg = if enabled { pal.text_weak } else { pal.text_muted };
                    let glyph = Rect::from_center_size(
                        Pos2::new(r.left() + 14.0, r.center().y),
                        Vec2::splat(14.0),
                    );
                    ui_icons::draw_mono(ui.painter(), glyph, icon, fg);
                    ui.painter().text(
                        Pos2::new(r.left() + 28.0, r.center().y),
                        Align2::LEFT_CENTER,
                        label,
                        FontId::proportional(12.0),
                        fg,
                    );
                    if !shortcut.is_empty() {
                        ui.painter().text(
                            Pos2::new(r.right() - 8.0, r.center().y),
                            Align2::RIGHT_CENTER,
                            shortcut,
                            FontId::proportional(11.0),
                            sub_fg,
                        );
                    }
                    ui_kit::a11y_name(&resp, label, enabled, None);
                    if enabled && resp.clicked() {
                        act = Some(out_act);
                        close = true;
                    }
                };

                item(
                    ui,
                    Icon::ZoomIn,
                    pick("查看大图", "View Full Image"),
                    pick("双击", "Dbl-click"),
                    true,
                    PicCtxAction::PreviewLarge,
                );
                item(
                    ui,
                    Icon::Image,
                    &embed_label,
                    "",
                    can_edit_objects,
                    PicCtxAction::EmbedInCell,
                );
                item(
                    ui,
                    Icon::Grid,
                    pick("贴合单元格", "Fit to Cell"),
                    "",
                    can_edit_objects,
                    PicCtxAction::FitToCell,
                );
                ui.separator();
                item(
                    ui,
                    Icon::Refresh,
                    pick("向右旋转 90°", "Rotate Right 90°"),
                    "",
                    can_edit_objects,
                    PicCtxAction::Rotate90,
                );
                item(
                    ui,
                    Icon::FormatCells,
                    pick("裁剪与旋转…", "Crop & Rotate…"),
                    "",
                    can_edit_objects,
                    PicCtxAction::OpenCropDialog,
                );
                item(
                    ui,
                    Icon::Top,
                    pick("置于顶层", "Bring to Front"),
                    "",
                    can_edit_objects,
                    PicCtxAction::BringToFront,
                );
                item(
                    ui,
                    Icon::Bottom,
                    pick("置于底层", "Send to Back"),
                    "",
                    can_edit_objects,
                    PicCtxAction::SendToBack,
                );
                ui.separator();
                item(
                    ui,
                    Icon::Copy,
                    pick("复制图片", "Copy Picture"),
                    "Ctrl+C",
                    true,
                    PicCtxAction::Copy,
                );
                item(
                    ui,
                    Icon::Plus,
                    pick("复制一份", "Duplicate"),
                    "",
                    can_edit_objects,
                    PicCtxAction::Duplicate,
                );
                item(
                    ui,
                    Icon::SaveAs,
                    pick("另存为图片…", "Save Picture As…"),
                    "",
                    true,
                    PicCtxAction::SaveAs,
                );
                ui.separator();
                item(
                    ui,
                    Icon::Eraser,
                    pick("删除", "Delete"),
                    "Del",
                    can_edit_objects,
                    PicCtxAction::Delete,
                );
            });
        });

    let rect = area.response.rect;
    let clicked_outside = ctx.input(|i| {
        (i.pointer.primary_pressed() || i.pointer.secondary_pressed())
            && i.pointer
                .interact_pos()
                .is_some_and(|p| !rect.contains(p))
    });
    if clicked_outside || ctx.input(|i| i.key_pressed(Key::Escape)) {
        close = true;
    }
    (act, close, rect)
}
