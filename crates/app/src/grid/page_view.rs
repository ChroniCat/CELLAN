use super::*;

/// Compute the half-open index range `lo..hi` of items at `origin + i * stride` with width `item_span`
/// that may intersect `[clip_min, clip_max]`, in O(1) time instead of scanning all `count` pages.
#[inline]
pub(crate) fn visible_page_index_range(
    origin: f32,
    stride: f32,
    item_span: f32,
    count: usize,
    clip_min: f32,
    clip_max: f32,
) -> std::ops::Range<usize> {
    if count == 0 || stride <= 0.0 || clip_max <= clip_min {
        return 0..0;
    }
    let lo_f = ((clip_min - origin - item_span) / stride).floor();
    let hi_f = ((clip_max - origin) / stride).ceil();
    if hi_f <= 0.0 {
        return 0..0;
    }
    let lo = if lo_f <= 0.0 { 0 } else { (lo_f as usize).min(count) };
    let hi = (hi_f as usize).min(count);
    if lo >= hi { 0..0 } else { lo..hi }
}

/// 页面布局 / 分页预览各视觉层的主题语义色。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PageViewColors {
    desk_bg: Color32,
    paper_bg: Color32,
    paper_border: Color32,
    hf_text: Color32,
    hf_hover_fill: Color32,
    hf_guide_stroke: Color32,
    hf_margin_stroke: Color32,
    pb_border: Color32,
    pb_watermark: Color32,
    pb_tag: Color32,
}

/// 按当前主题与深色纸张开关生成页面布局 / 分页预览的桌面底色、纸面色、描边、页眉页脚与分页水印色。
#[inline]
fn page_view_colors(pal: theme::ThemePalette, paper_canvas_in_dark: bool) -> PageViewColors {
    match pal.theme.resolve() {
        theme::AppTheme::Light | theme::AppTheme::System => PageViewColors {
            desk_bg: Color32::from_rgb(225, 230, 238),
            paper_bg: Color32::WHITE,
            paper_border: Color32::from_rgb(203, 211, 223),
            hf_text: pal.text_weak,
            hf_hover_fill: Color32::from_rgba_unmultiplied(
                pal.accent.r(),
                pal.accent.g(),
                pal.accent.b(),
                20,
            ),
            hf_guide_stroke: Color32::from_rgba_unmultiplied(
                pal.accent.r(),
                pal.accent.g(),
                pal.accent.b(),
                145,
            ),
            hf_margin_stroke: Color32::from_rgba_unmultiplied(
                pal.accent.r(),
                pal.accent.g(),
                pal.accent.b(),
                82,
            ),
            pb_border: pal.info_fg,
            pb_watermark: Color32::from_rgba_unmultiplied(
                pal.info_fg.r(),
                pal.info_fg.g(),
                pal.info_fg.b(),
                120,
            ),
            pb_tag: pal.info_fg,
        },
        theme::AppTheme::EyeCare => PageViewColors {
            desk_bg: Color32::from_rgb(206, 222, 208),
            paper_bg: pal.grid_bg,
            paper_border: pal.card_border,
            hf_text: pal.text_weak,
            hf_hover_fill: Color32::from_rgba_unmultiplied(
                pal.accent.r(),
                pal.accent.g(),
                pal.accent.b(),
                22,
            ),
            hf_guide_stroke: Color32::from_rgba_unmultiplied(
                pal.accent.r(),
                pal.accent.g(),
                pal.accent.b(),
                145,
            ),
            hf_margin_stroke: Color32::from_rgba_unmultiplied(
                pal.accent.r(),
                pal.accent.g(),
                pal.accent.b(),
                82,
            ),
            pb_border: pal.info_fg,
            pb_watermark: Color32::from_rgba_unmultiplied(
                pal.info_fg.r(),
                pal.info_fg.g(),
                pal.info_fg.b(),
                120,
            ),
            pb_tag: pal.info_fg,
        },
        theme::AppTheme::Dark => {
            let desk_bg = Color32::from_rgb(15, 18, 24);
            if paper_canvas_in_dark {
                let light = theme::palette_for_accent(theme::AppTheme::Light, pal.accent_preset);
                PageViewColors {
                    desk_bg,
                    paper_bg: Color32::WHITE,
                    paper_border: Color32::from_rgb(203, 211, 223),
                    hf_text: light.text_weak,
                    hf_hover_fill: Color32::from_rgba_unmultiplied(
                        light.accent.r(),
                        light.accent.g(),
                        light.accent.b(),
                        22,
                    ),
                    hf_guide_stroke: Color32::from_rgba_unmultiplied(
                        light.accent.r(),
                        light.accent.g(),
                        light.accent.b(),
                        150,
                    ),
                    hf_margin_stroke: Color32::from_rgba_unmultiplied(
                        light.accent.r(),
                        light.accent.g(),
                        light.accent.b(),
                        88,
                    ),
                    pb_border: light.info_fg,
                    pb_watermark: Color32::from_rgba_unmultiplied(
                        light.info_fg.r(),
                        light.info_fg.g(),
                        light.info_fg.b(),
                        48,
                    ),
                    pb_tag: pal.info_fg,
                }
            } else {
                PageViewColors {
                    desk_bg,
                    paper_bg: pal.grid_bg,
                    paper_border: pal.card_border,
                    hf_text: pal.text_weak,
                    hf_hover_fill: Color32::from_rgba_unmultiplied(
                        pal.accent.r(),
                        pal.accent.g(),
                        pal.accent.b(),
                        26,
                    ),
                    hf_guide_stroke: Color32::from_rgba_unmultiplied(
                        pal.accent.r(),
                        pal.accent.g(),
                        pal.accent.b(),
                        155,
                    ),
                    hf_margin_stroke: Color32::from_rgba_unmultiplied(
                        pal.accent.r(),
                        pal.accent.g(),
                        pal.accent.b(),
                        92,
                    ),
                    pb_border: pal.info_fg,
                    pb_watermark: Color32::from_rgba_unmultiplied(
                        pal.info_fg.r(),
                        pal.info_fg.g(),
                        pal.info_fg.b(),
                        48,
                    ),
                    pb_tag: pal.info_fg,
                }
            }
        }
        theme::AppTheme::HighContrast => PageViewColors {
            desk_bg: Color32::BLACK,
            paper_bg: pal.grid_bg,
            paper_border: pal.card_border,
            hf_text: pal.text,
            hf_hover_fill: pal.accent_tint,
            hf_guide_stroke: pal.accent,
            hf_margin_stroke: pal.accent,
            pb_border: pal.info_fg,
            pb_watermark: Color32::from_rgba_unmultiplied(
                pal.info_fg.r(),
                pal.info_fg.g(),
                pal.info_fg.b(),
                120,
            ),
            pb_tag: pal.info_fg,
        },
    }
}

/// 纸张真实弥散投影（高对比主题下由 `ui_kit::card_shadow` 自动抑制为 `Shadow::NONE`）。
#[inline]
fn page_paper_shadow(pal: theme::ThemePalette) -> egui::epaint::Shadow {
    ui_kit::card_shadow(pal, 14, 4)
}

/// 计算页面布局模式下某页的页眉与页脚可视化引导区矩形（位于内容左右边距之间、上下页边距带内）。
fn header_footer_zones(
    paper_rect: Rect,
    ml: f32,
    mr: f32,
    mt: f32,
    mb: f32,
) -> (Option<Rect>, Option<Rect>) {
    let x0 = paper_rect.left() + ml;
    let x1 = paper_rect.right() - mr;
    if x1 - x0 <= 6.0 {
        return (None, None);
    }
    let header = if mt >= 8.0 {
        let top_pad = (mt * 0.12).clamp(2.0, 6.0);
        let bot_pad = (mt * 0.10).clamp(1.5, 4.0);
        let y0 = paper_rect.top() + top_pad;
        let y1 = paper_rect.top() + mt - bot_pad;
        (y1 - y0 >= 4.0).then(|| Rect::from_min_max(egui::pos2(x0, y0), egui::pos2(x1, y1)))
    } else {
        None
    };
    let footer = if mb >= 8.0 {
        let top_pad = (mb * 0.10).clamp(1.5, 4.0);
        let bot_pad = (mb * 0.12).clamp(2.0, 6.0);
        let y0 = paper_rect.bottom() - mb + top_pad;
        let y1 = paper_rect.bottom() - bot_pad;
        (y1 - y0 >= 4.0).then(|| Rect::from_min_max(egui::pos2(x0, y0), egui::pos2(x1, y1)))
    } else {
        None
    };
    (header, footer)
}

/// 在页面布局模式下悬停页眉/页脚区域时，绘制柔和着色的三区虚线引导框与打印边距参考线。
#[allow(clippy::too_many_arguments)]
fn paint_hf_hover_guide(
    pp: &egui::Painter,
    paper_rect: Rect,
    zone_rect: Rect,
    margin_y: f32,
    cols: PageViewColors,
    is_header: bool,
    is_empty: bool,
    is_hc: bool,
    hf_font: &FontId,
) {
    pp.rect_filled(zone_rect, 2.0, cols.hf_hover_fill);

    let guide = Stroke::new(1.0_f32, cols.hf_guide_stroke);
    let margin_stroke = Stroke::new(0.8_f32, cols.hf_margin_stroke);

    // 1. 引导区四边虚线框
    let edges = [
        [zone_rect.left_top(), zone_rect.right_top()],
        [zone_rect.right_top(), zone_rect.right_bottom()],
        [zone_rect.right_bottom(), zone_rect.left_bottom()],
        [zone_rect.left_bottom(), zone_rect.left_top()],
    ];
    for seg in edges {
        pp.add(egui::Shape::dashed_line(&seg, guide, 4.0, 3.0));
    }

    // 2. 左 / 中 / 右三区柔和虚线分隔
    if zone_rect.width() >= 72.0 {
        let third = zone_rect.width() / 3.0;
        for step in [1.0_f32, 2.0_f32] {
            let x = zone_rect.left() + third * step;
            pp.add(egui::Shape::dashed_line(
                &[
                    egui::pos2(x, zone_rect.top() + 2.0),
                    egui::pos2(x, zone_rect.bottom() - 2.0),
                ],
                margin_stroke,
                3.0,
                3.0,
            ));
        }
    }

    // 3. 左右页边距水平延展虚线 + 纵向边界引导线，直观呈现可打印边距边界
    if zone_rect.left() > paper_rect.left() + 2.0 {
        pp.add(egui::Shape::dashed_line(
            &[
                egui::pos2(paper_rect.left() + 1.0, margin_y),
                egui::pos2(zone_rect.left(), margin_y),
            ],
            margin_stroke,
            3.0,
            3.0,
        ));
    }
    if zone_rect.right() < paper_rect.right() - 2.0 {
        pp.add(egui::Shape::dashed_line(
            &[
                egui::pos2(zone_rect.right(), margin_y),
                egui::pos2(paper_rect.right() - 1.0, margin_y),
            ],
            margin_stroke,
            3.0,
            3.0,
        ));
    }
    let edge_y = if is_header { paper_rect.top() + 1.0 } else { paper_rect.bottom() - 1.0 };
    for mx in [zone_rect.left(), zone_rect.right()] {
        pp.add(egui::Shape::dashed_line(
            &[egui::pos2(mx, edge_y), egui::pos2(mx, margin_y)],
            margin_stroke,
            3.0,
            3.0,
        ));
    }

    // 4. 空页眉/页脚悬停时显示极轻的占位提示
    if is_empty && zone_rect.height() >= 14.0 && zone_rect.width() >= 56.0 {
        let hint = if is_header {
            crate::i18n::pick("页眉", "Header")
        } else {
            crate::i18n::pick("页脚", "Footer")
        };
        let hint_col = if is_hc {
            cols.hf_text
        } else {
            Color32::from_rgba_unmultiplied(
                cols.hf_text.r(),
                cols.hf_text.g(),
                cols.hf_text.b(),
                185,
            )
        };
        pp.text(
            zone_rect.center(),
            Align2::CENTER_CENTER,
            hint,
            hf_font.clone(),
            hint_col,
        );
    }
}

/// 在页缝与外围桌面重绘后，把被遮盖的纸张外侧弥散投影补回在严格互不重叠的页外条带内，
/// 既保证纸张四边投影自然融于桌面，又绝不触碰纸面内部单元格像素。
fn paint_gap_restored_paper_shadow(
    pp: &egui::Painter,
    body_clip: Rect,
    paper_rect: Rect,
    k: usize,
    j: usize,
    shadow: egui::epaint::Shadow,
) {
    if shadow == egui::epaint::Shadow::NONE {
        return;
    }
    let pad_side = 10.0_f32;
    let pad_top = 5.0_f32;
    let pad_bot = 13.0_f32;
    // 仅在被页缝/右外桌面/底外桌面覆盖的区域补绘阴影；k==0 左侧与 j==0 顶侧外围从未被 draw_page_gaps 重绘，
    // 因此避免在首列左外缘与首行顶外缘二次叠加造成暗边。
    let mut strips = [None; 4];
    strips[0] = Some(Rect::from_min_max(
        egui::pos2(paper_rect.right(), if j > 0 { paper_rect.top() - pad_top } else { paper_rect.top() }),
        egui::pos2(paper_rect.right() + pad_side, paper_rect.bottom() + pad_bot),
    ));
    strips[1] = Some(Rect::from_min_max(
        egui::pos2(if k > 0 { paper_rect.left() - pad_side } else { paper_rect.left() }, paper_rect.bottom()),
        egui::pos2(paper_rect.right(), paper_rect.bottom() + pad_bot),
    ));
    if k > 0 {
        strips[2] = Some(Rect::from_min_max(
            egui::pos2(paper_rect.left() - pad_side, if j > 0 { paper_rect.top() - pad_top } else { paper_rect.top() }),
            egui::pos2(paper_rect.left(), paper_rect.bottom()),
        ));
    }
    if j > 0 {
        strips[3] = Some(Rect::from_min_max(
            egui::pos2(paper_rect.left(), paper_rect.top() - pad_top),
            egui::pos2(paper_rect.right(), paper_rect.top()),
        ));
    }
    for strip in strips.into_iter().flatten() {
        let clip = strip.intersect(body_clip);
        if clip.width() > 0.0 && clip.height() > 0.0 {
            pp.with_clip_rect(clip)
                .add(shadow.as_shape(paper_rect, egui::CornerRadius::ZERO));
        }
    }
}

impl SheetApp {
    pub(super) fn draw_page_paper(&self, surface: &GridSurface) {
        let view = surface.view;
        let (resp,painter) = (surface.response,surface.painter);
        let (body_x,body_y) = (view.x.body_start, view.y.body_start);
        let (off_x,off_y) = (view.x.scroll, view.y.scroll);
        let (head_w,hh) = (view.header.x, view.header.y);
        let origin = view.rect.min;
        // 页面布局：按主题与深色纸张模式适配工作室桌面底色 + 弥散投影页纸 + 页眉页脚引导区
        if let Some(g) = view.page {
            let pal = theme::palette();
            let cols = page_view_colors(pal, self.app.prefs.paper_canvas_in_dark);
            let paper_shadow = page_paper_shadow(pal);
            let is_hc = pal.theme.resolve() == theme::AppTheme::HighContrast;
            let body_clip = Rect::from_min_max(
                egui::pos2(origin.x + head_w, origin.y + hh),
                resp.rect.max,
            );
            let pp = painter.with_clip_rect(body_clip);
            pp.rect_filled(resp.rect, 0.0, cols.desk_bg);
            let stride_x = g.paper_w + PAGE_GAP;
            let stride_y = g.paper_h + PAGE_GAP;
            let base_x = body_x + PAGE_PAD - off_x;
            let base_y = body_y + PAGE_PAD - off_y;
            let k_range = visible_page_index_range(
                base_x, stride_x, g.paper_w, g.pages_x, body_clip.min.x, body_clip.max.x,
            );
            let j_range = visible_page_index_range(
                base_y, stride_y, g.paper_h, g.pages_y, body_clip.min.y, body_clip.max.y,
            );
            if k_range.is_empty() || j_range.is_empty() {
                return;
            }
            let hctx = (self.doc.view.view_mode == 1).then(|| print_studio::make_header_ctx(&self.wb, self.sheet_idx));
            let hover_pos = (self.doc.view.view_mode == 1)
                .then(|| resp.hover_pos().filter(|p| body_clip.contains(*p)))
                .flatten();
            let hf_font = FontId::proportional(11.0);
            for k in k_range {
                let left = base_x + k as f32 * stride_x;
                if left >= body_clip.max.x || left + g.paper_w <= body_clip.min.x {
                    continue;
                }
                for j in j_range.clone() {
                    let top = base_y + j as f32 * stride_y;
                    if top >= body_clip.max.y || top + g.paper_h <= body_clip.min.y {
                        continue;
                    }
                    let r = Rect::from_min_size(
                        egui::pos2(left, top),
                        Vec2::new(g.paper_w, g.paper_h),
                    );
                    if paper_shadow != egui::epaint::Shadow::NONE {
                        pp.add(paper_shadow.as_shape(r, egui::CornerRadius::ZERO));
                    }
                    pp.rect_filled(r, 0.0, cols.paper_bg);
                    pp.rect_stroke(
                        r,
                        0.0,
                        Stroke::new(1.0_f32, cols.paper_border),
                        egui::StrokeKind::Inside,
                    );
                    if self.doc.view.view_mode == 2 {
                        pp.rect_stroke(
                            r,
                            0.0,
                            Stroke::new(1.5_f32, cols.pb_border),
                            egui::StrokeKind::Inside,
                        );
                    }
                    if let Some(hctx) = hctx.as_ref() {
                        let sh = self.wb.sheet(self.sheet_idx);
                        let total_pg = (g.pages_x * g.pages_y).max(1);
                        let p_idx_1 = if sh.page.page_order_over_then_down {
                            j * g.pages_x + k + 1
                        } else {
                            k * g.pages_y + j + 1
                        };
                        let disp_no = sh
                            .page
                            .first_page_number
                            .map(|f| f.saturating_sub(1) as usize + p_idx_1)
                            .unwrap_or(p_idx_1);
                        let (hdr_tpl, ftr_tpl) = sh.page.header_footer_for_page(p_idx_1);
                        if let Some(hp) = hover_pos {
                            let (hdr_zone, ftr_zone) = header_footer_zones(r, g.ml, g.mr, g.mt, g.mb);
                            if let Some(z) = hdr_zone {
                                let hit_band = Rect::from_min_max(
                                    egui::pos2(z.left(), r.top()),
                                    egui::pos2(z.right(), r.top() + g.mt),
                                );
                                if hit_band.contains(hp) {
                                    paint_hf_hover_guide(
                                        &pp,
                                        r,
                                        z,
                                        r.top() + g.mt,
                                        cols,
                                        true,
                                        hdr_tpl.is_empty(),
                                        is_hc,
                                        &hf_font,
                                    );
                                }
                            }
                            if let Some(z) = ftr_zone {
                                let hit_band = Rect::from_min_max(
                                    egui::pos2(z.left(), r.bottom() - g.mb),
                                    egui::pos2(z.right(), r.bottom()),
                                );
                                if hit_band.contains(hp) {
                                    paint_hf_hover_guide(
                                        &pp,
                                        r,
                                        z,
                                        r.bottom() - g.mb,
                                        cols,
                                        false,
                                        ftr_tpl.is_empty(),
                                        is_hc,
                                        &hf_font,
                                    );
                                }
                            }
                        }
                        if !hdr_tpl.is_empty() {
                            let (hl, hc, hr) = sheetcore::print::header_parts_with_ctx(
                                hdr_tpl,
                                disp_no,
                                total_pg,
                                Some(hctx),
                            );
                            let hy = top + g.mt * 0.5;
                            if !hl.is_empty() {
                                pp.text(egui::pos2(left + g.ml, hy), Align2::LEFT_CENTER, hl, hf_font.clone(), cols.hf_text);
                            }
                            if !hc.is_empty() {
                                pp.text(egui::pos2(left + g.paper_w * 0.5, hy), Align2::CENTER_CENTER, hc, hf_font.clone(), cols.hf_text);
                            }
                            if !hr.is_empty() {
                                pp.text(egui::pos2(left + g.paper_w - g.mr, hy), Align2::RIGHT_CENTER, hr, hf_font.clone(), cols.hf_text);
                            }
                        }
                        if !ftr_tpl.is_empty() {
                            let (fl, fc, fr) = sheetcore::print::header_parts_with_ctx(
                                ftr_tpl,
                                disp_no,
                                total_pg,
                                Some(hctx),
                            );
                            let fy = top + g.paper_h - g.mb * 0.5;
                            if !fl.is_empty() {
                                pp.text(egui::pos2(left + g.ml, fy), Align2::LEFT_CENTER, fl, hf_font.clone(), cols.hf_text);
                            }
                            if !fc.is_empty() {
                                pp.text(egui::pos2(left + g.paper_w * 0.5, fy), Align2::CENTER_CENTER, fc, hf_font.clone(), cols.hf_text);
                            }
                            if !fr.is_empty() {
                                pp.text(egui::pos2(left + g.paper_w - g.mr, fy), Align2::RIGHT_CENTER, fr, hf_font.clone(), cols.hf_text);
                            }
                        }
                    }
                }
            }
        }

    }
    pub(super) fn draw_page_gaps(&self, surface: &GridSurface) {
        let view = surface.view;
        let (resp,painter) = (surface.response,surface.painter);
        let (body_x,body_y) = (view.x.body_start, view.y.body_start);
        let (off_x,off_y) = (view.x.scroll, view.y.scroll);
        let (head_w,hh) = (view.header.x, view.header.y);
        let origin = view.rect.min;
        // 页间距：把落在页缝里的网格线、冻结线盖掉（页缝本身没有单元格）
        if let Some(g) = view.page {
            let pal = theme::palette();
            let cols = page_view_colors(pal, self.app.prefs.paper_canvas_in_dark);
            let paper_shadow = page_paper_shadow(pal);
            let body_clip = Rect::from_min_max(
                egui::pos2(origin.x + head_w, origin.y + hh),
                resp.rect.max,
            );
            let pp = painter.with_clip_rect(body_clip);
            let stride_x = g.paper_w + PAGE_GAP;
            let stride_y = g.paper_h + PAGE_GAP;
            let base_x = body_x + PAGE_PAD - off_x;
            let base_y = body_y + PAGE_PAD - off_y;
            let gap_k_range = visible_page_index_range(
                base_x + g.paper_w,
                stride_x,
                PAGE_GAP,
                g.pages_x.saturating_sub(1),
                body_clip.min.x,
                body_clip.max.x,
            );
            for k in gap_k_range {
                let x0 = base_x + k as f32 * stride_x + g.paper_w;
                if x0 + PAGE_GAP <= body_clip.min.x || x0 >= body_clip.max.x {
                    continue;
                }
                pp.rect_filled(
                    Rect::from_min_max(
                        egui::pos2(x0, origin.y),
                        egui::pos2(x0 + PAGE_GAP, resp.rect.max.y),
                    ),
                    0.0,
                    cols.desk_bg,
                );
            }
            let gap_j_range = visible_page_index_range(
                base_y + g.paper_h,
                stride_y,
                PAGE_GAP,
                g.pages_y.saturating_sub(1),
                body_clip.min.y,
                body_clip.max.y,
            );
            for j in gap_j_range {
                let y0 = base_y + j as f32 * stride_y + g.paper_h;
                if y0 + PAGE_GAP <= body_clip.min.y || y0 >= body_clip.max.y {
                    continue;
                }
                pp.rect_filled(
                    Rect::from_min_max(
                        egui::pos2(origin.x, y0),
                        egui::pos2(resp.rect.max.x, y0 + PAGE_GAP),
                    ),
                    0.0,
                    cols.desk_bg,
                );
            }
            // 最后一页右侧/下方也是工作室桌面底色（网格线画到了整块画布）
            let right = body_x + PAGE_PAD + g.total_w - off_x;
            if right < resp.rect.max.x {
                pp.rect_filled(
                    Rect::from_min_max(
                        egui::pos2(right.max(body_clip.min.x), origin.y),
                        resp.rect.max,
                    ),
                    0.0,
                    cols.desk_bg,
                );
            }
            let bottom = body_y + PAGE_PAD + g.total_h - off_y;
            if bottom < resp.rect.max.y {
                pp.rect_filled(
                    Rect::from_min_max(
                        egui::pos2(origin.x, bottom.max(body_clip.min.y)),
                        egui::pos2(resp.rect.max.x, resp.rect.max.y),
                    ),
                    0.0,
                    cols.desk_bg,
                );
            }
            if paper_shadow != egui::epaint::Shadow::NONE {
                let k_range = visible_page_index_range(
                    base_x - 10.0, stride_x, g.paper_w + 20.0, g.pages_x, body_clip.min.x, body_clip.max.x,
                );
                let j_range = visible_page_index_range(
                    base_y - 5.0, stride_y, g.paper_h + 18.0, g.pages_y, body_clip.min.y, body_clip.max.y,
                );
                for k in k_range {
                    let left = base_x + k as f32 * stride_x;
                    for j in j_range.clone() {
                        let top = base_y + j as f32 * stride_y;
                        let r = Rect::from_min_size(
                            egui::pos2(left, top),
                            Vec2::new(g.paper_w, g.paper_h),
                        );
                        paint_gap_restored_paper_shadow(&pp, body_clip, r, k, j, paper_shadow);
                    }
                }
            }
            if self.doc.view.view_mode == 2 {
                let over_then_down = self.wb.sheet(self.sheet_idx).page.page_order_over_then_down;
                let first_no = self.wb.sheet(self.sheet_idx).page.first_page_number;
                let k_range = visible_page_index_range(
                    base_x, stride_x, g.paper_w, g.pages_x, body_clip.min.x, body_clip.max.x,
                );
                let j_range = visible_page_index_range(
                    base_y, stride_y, g.paper_h, g.pages_y, body_clip.min.y, body_clip.max.y,
                );
                let wm_sz = (34.0 * view.zoom).clamp(16.0, 44.0).round();
                let wm_font = FontId::new(wm_sz, family_named("default-bold"));
                let tag_font = FontId::proportional(11.0);
                for k in k_range {
                    let left = base_x + k as f32 * stride_x;
                    for j in j_range.clone() {
                        let top = base_y + j as f32 * stride_y;
                        let r = Rect::from_min_size(
                            egui::pos2(left, top),
                            Vec2::new(g.paper_w, g.paper_h),
                        );
                        if r.intersects(body_clip) {
                            let idx_1 = if over_then_down {
                                j * g.pages_x + k + 1
                            } else {
                                k * g.pages_y + j + 1
                            };
                            let pg_no = first_no
                                .map(|f| f.saturating_sub(1) as usize + idx_1)
                                .unwrap_or(idx_1);
                            let label = format!("第 {} 页", pg_no);
                            // 居中半透明大水印（Excel/WPS 级分页预览标识）
                            pp.text(
                                r.center(),
                                Align2::CENTER_CENTER,
                                &label,
                                wm_font.clone(),
                                cols.pb_watermark,
                            );
                            // 页眉小标签
                            pp.text(
                                egui::pos2(r.center().x, r.top() - 8.0),
                                Align2::CENTER_CENTER,
                                label,
                                tag_font.clone(),
                                cols.pb_tag,
                            );
                        }
                    }
                }
            }
        }

    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_env::TestEnv;
    use sheetcore::model::{Cell, Value};

    fn collect_shapes_recursive<'a>(shape: &'a egui::Shape, out: &mut Vec<&'a egui::Shape>) {
        match shape {
            egui::Shape::Vec(v) => {
                for s in v {
                    collect_shapes_recursive(s, out);
                }
            }
            other => out.push(other),
        }
    }

    fn run_page_layout_shapes(
        ctx: &egui::Context,
        app: &mut SheetApp,
        hover_pos: Option<egui::Pos2>,
    ) -> Vec<egui::Shape> {
        let mut input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1200.0, 900.0))),
            ..Default::default()
        };
        if let Some(pos) = hover_pos {
            input.events.push(egui::Event::PointerMoved(pos));
        }
        let out = ctx.run(input, |c| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(c, |ui| {
                    app.draw_grid_pane(ui, c, false);
                });
        });
        out.shapes.into_iter().map(|cs| cs.shape).collect()
    }

    #[test]
    fn page_view_colors_respects_studio_desk_paper_canvas_in_dark_and_high_contrast() {
        let light_pal = theme::palette_for_accent(theme::AppTheme::Light, theme::AppAccent::Cobalt);
        let light_cols = page_view_colors(light_pal, false);
        assert_eq!(light_cols.desk_bg, Color32::from_rgb(225, 230, 238));
        assert_ne!(light_cols.desk_bg, Color32::from_rgb(191, 191, 191));
        assert_eq!(light_cols.paper_bg, Color32::WHITE);
        assert_eq!(page_view_colors(light_pal, true), light_cols);

        let eye_pal = theme::palette_for_accent(theme::AppTheme::EyeCare, theme::AppAccent::Cobalt);
        let eye_cols = page_view_colors(eye_pal, false);
        assert_eq!(eye_cols.desk_bg, Color32::from_rgb(206, 222, 208));
        assert_eq!(eye_cols.paper_bg, eye_pal.grid_bg);
        assert_eq!(page_view_colors(eye_pal, true), eye_cols);

        let dark_pal = theme::palette_for_accent(theme::AppTheme::Dark, theme::AppAccent::Cobalt);
        let dark_pure = page_view_colors(dark_pal, false);
        let dark_paper = page_view_colors(dark_pal, true);
        assert_eq!(dark_pure.desk_bg, Color32::from_rgb(15, 18, 24));
        assert_eq!(dark_pure.paper_bg, dark_pal.grid_bg);
        assert_ne!(dark_pure.paper_bg, Color32::WHITE);
        assert_eq!(dark_paper.desk_bg, dark_pure.desk_bg);
        assert_eq!(dark_paper.paper_bg, Color32::WHITE);
        assert_eq!(dark_paper.hf_text, light_pal.text_weak);

        let hc_pal =
            theme::palette_for_accent(theme::AppTheme::HighContrast, theme::AppAccent::Cobalt);
        let hc_off = page_view_colors(hc_pal, false);
        let hc_on = page_view_colors(hc_pal, true);
        assert_eq!(hc_off, hc_on, "HighContrast must ignore paper_canvas_in_dark");
        assert_eq!(hc_off.desk_bg, Color32::BLACK);
        assert_eq!(hc_off.paper_bg, Color32::BLACK);
    }

    #[test]
    fn page_paper_shadow_is_diffused_and_suppressed_in_high_contrast() {
        for th in [
            theme::AppTheme::Light,
            theme::AppTheme::EyeCare,
            theme::AppTheme::Dark,
        ] {
            let pal = theme::palette_for(th);
            let s = page_paper_shadow(pal);
            assert_eq!(s.blur, 14, "{th:?} must use diffused blur=14 paper shadow");
            assert_eq!(s.offset, [0, 4], "{th:?} must use y_offset=4 paper shadow");
            assert!(s.color.a() > 0, "{th:?} shadow color must be visible");
        }
        let hc_shadow = page_paper_shadow(theme::palette_for(theme::AppTheme::HighContrast));
        assert_eq!(
            hc_shadow,
            egui::epaint::Shadow::NONE,
            "HighContrast must suppress diffused paper shadow"
        );
    }

    #[test]
    fn page_layout_renders_diffused_shadow_paper_canvas_hover_guides_and_hc_invariance() {
        let _env = TestEnv::new("page_view_diffused_shadow_hc");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Text("季度营收".into()),
                formula: None,
            },
        );
        app.wb.sheets[0].page.header = "&C财务季报".into();
        app.doc.view.view_mode = 1;

        // 1. Light: diffused blurred paper shadow + cool studio desk + white paper
        theme::apply_app_theme(&ctx, theme::AppTheme::Light);
        app.app.prefs.paper_canvas_in_dark = false;
        let shapes = run_page_layout_shapes(&ctx, &mut app, None);
        let mut flat = Vec::new();
        for s in &shapes {
            collect_shapes_recursive(s, &mut flat);
        }
        let light_cols = page_view_colors(theme::palette(), false);
        assert!(
            flat.iter()
                .any(|s| matches!(s, egui::Shape::Rect(r) if r.blur_width >= 14.0)),
            "Light Page Layout must emit diffused paper shadow shape (blur_width >= 14)"
        );
        assert!(
            flat.iter()
                .any(|s| matches!(s, egui::Shape::Rect(r) if r.fill == light_cols.desk_bg)),
            "Light Page Layout must paint refined cool-neutral studio desk"
        );

        // 2. Hover over header zone in view_mode == 1 -> subtle hover tint + dashed guides
        let paper_rect = flat
            .iter()
            .find_map(|s| match s {
                egui::Shape::Rect(r)
                    if r.fill == Color32::WHITE
                        && r.blur_width == 0.0
                        && r.rect.left() > 20.0
                        && r.rect.top() > 20.0
                        && r.rect.width() > 300.0 =>
                {
                    Some(r.rect)
                }
                _ => None,
            })
            .expect("Light Page Layout must paint a crisp white paper sheet");
        let header_probe = egui::pos2(paper_rect.center().x, paper_rect.top() + 24.0);
        let hovered_shapes = run_page_layout_shapes(&ctx, &mut app, Some(header_probe));
        let mut hovered_flat = Vec::new();
        for s in &hovered_shapes {
            collect_shapes_recursive(s, &mut hovered_flat);
        }
        assert!(
            hovered_flat
                .iter()
                .any(|s| matches!(s, egui::Shape::Rect(r) if r.fill == light_cols.hf_hover_fill)),
            "Hovering header band at {header_probe:?} inside paper {paper_rect:?} must paint subtle header guide tint"
        );
        let dashed_segs = hovered_flat
            .iter()
            .filter(|s| matches!(s, egui::Shape::LineSegment { stroke, .. } if stroke.color == light_cols.hf_guide_stroke))
            .count();
        assert!(
            dashed_segs >= 4,
            "Hovering header band must paint dashed header guide outline, got {dashed_segs} segments"
        );

        // 3. Dark mode: pure dark paper vs Dark+Paper crisp white paper
        theme::apply_app_theme(&ctx, theme::AppTheme::Dark);
        app.app.prefs.paper_canvas_in_dark = false;
        let dark_shapes = run_page_layout_shapes(&ctx, &mut app, None);
        let mut dark_flat = Vec::new();
        for s in &dark_shapes {
            collect_shapes_recursive(s, &mut dark_flat);
        }
        assert!(
            !dark_flat.iter().any(|s| matches!(
                s,
                egui::Shape::Rect(r)
                    if r.fill == Color32::WHITE
                        && r.blur_width == 0.0
                        && r.rect.left() > 20.0
                        && r.rect.top() > 20.0
                        && r.rect.width() > 300.0
            )),
            "Pure Dark Page Layout must keep dark paper when paper_canvas_in_dark=false"
        );
        assert!(
            dark_flat
                .iter()
                .any(|s| matches!(s, egui::Shape::Rect(r) if r.blur_width >= 14.0)),
            "Dark Page Layout must emit diffused paper shadow"
        );

        app.app.prefs.paper_canvas_in_dark = true;
        let dark_paper_shapes = run_page_layout_shapes(&ctx, &mut app, None);
        let mut dark_paper_flat = Vec::new();
        for s in &dark_paper_shapes {
            collect_shapes_recursive(s, &mut dark_paper_flat);
        }
        assert!(
            dark_paper_flat.iter().any(|s| matches!(
                s,
                egui::Shape::Rect(r)
                    if r.fill == Color32::WHITE
                        && r.blur_width == 0.0
                        && r.rect.left() > 20.0
                        && r.rect.top() > 20.0
                        && r.rect.width() > 300.0
            )),
            "Dark+Paper Page Layout must paint crisp white paper when paper_canvas_in_dark=true"
        );

        // 4. HighContrast: zero diffused shadows, pure black desk & paper even if paper_canvas_in_dark=true
        theme::apply_app_theme(&ctx, theme::AppTheme::HighContrast);
        app.app.prefs.paper_canvas_in_dark = true;
        let hc_shapes = run_page_layout_shapes(&ctx, &mut app, None);
        let mut hc_flat = Vec::new();
        for s in &hc_shapes {
            collect_shapes_recursive(s, &mut hc_flat);
        }
        assert!(
            !hc_flat
                .iter()
                .any(|s| matches!(s, egui::Shape::Rect(r) if r.blur_width > 0.0)),
            "HighContrast Page Layout must emit zero diffused paper shadows"
        );
        assert!(
            !hc_flat.iter().any(|s| matches!(
                s,
                egui::Shape::Rect(r)
                    if r.fill == Color32::WHITE
                        && r.blur_width == 0.0
                        && r.rect.left() > 20.0
                        && r.rect.top() > 20.0
                        && r.rect.width() > 300.0
            )),
            "HighContrast must never flip paper to white when paper_canvas_in_dark=true"
        );

        theme::apply_app_theme(&ctx, theme::AppTheme::Light);
    }
}
