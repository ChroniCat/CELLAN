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

/// 按当前主题生成页面布局 / 分页预览的桌面底色、纸面色、投影、描边与水印色。
#[inline]
fn page_view_colors(pal: theme::ThemePalette) -> (Color32, Color32, Color32, Color32, Color32, Color32) {
    match pal.theme.resolve() {
        theme::AppTheme::Light | theme::AppTheme::System => (
            Color32::from_rgb(191, 191, 191),
            Color32::WHITE,
            Color32::from_rgb(150, 150, 150),
            Color32::from_rgb(196, 196, 196),
            pal.text_weak,
            pal.info_fg,
        ),
        theme::AppTheme::EyeCare => (
            Color32::from_rgb(184, 198, 185),
            pal.grid_bg,
            Color32::from_rgb(142, 158, 144),
            pal.card_border,
            pal.text_weak,
            pal.info_fg,
        ),
        theme::AppTheme::Dark => (
            Color32::from_rgb(16, 19, 25),
            pal.grid_bg,
            Color32::from_black_alpha(120),
            pal.card_border,
            pal.text_weak,
            pal.info_fg,
        ),
        theme::AppTheme::HighContrast => (
            Color32::BLACK,
            pal.grid_bg,
            Color32::TRANSPARENT,
            pal.card_border,
            pal.text,
            pal.info_fg,
        ),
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
        // 页面布局：按主题适配桌面底色 + 页纸 + 页眉页脚
        if let Some(g) = view.page {
            let pal = theme::palette();
            let (desk_bg, paper_bg, paper_shadow, paper_border, hf_col, pb_col) = page_view_colors(pal);
            let body_clip = Rect::from_min_max(
                egui::pos2(origin.x + head_w, origin.y + hh),
                resp.rect.max,
            );
            let pp = painter.with_clip_rect(body_clip);
            pp.rect_filled(resp.rect, 0.0, desk_bg);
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
                    if paper_shadow != Color32::TRANSPARENT {
                        pp.rect_filled(
                            r.translate(Vec2::new(2.0, 2.0)),
                            0.0,
                            paper_shadow,
                        );
                    }
                    pp.rect_filled(r, 0.0, paper_bg);
                    pp.rect_stroke(
                        r,
                        0.0,
                        Stroke::new(1.0_f32, paper_border),
                        egui::StrokeKind::Inside,
                    );
                    if self.doc.view.view_mode == 2 {
                        pp.rect_stroke(
                            r,
                            0.0,
                            Stroke::new(1.5_f32, pb_col),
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
                        if !hdr_tpl.is_empty() {
                            let (hl, hc, hr) = sheetcore::print::header_parts_with_ctx(
                                hdr_tpl,
                                disp_no,
                                total_pg,
                                Some(hctx),
                            );
                            let hy = top + g.mt * 0.5;
                            if !hl.is_empty() {
                                pp.text(egui::pos2(left + g.ml, hy), Align2::LEFT_CENTER, hl, hf_font.clone(), hf_col);
                            }
                            if !hc.is_empty() {
                                pp.text(egui::pos2(left + g.paper_w * 0.5, hy), Align2::CENTER_CENTER, hc, hf_font.clone(), hf_col);
                            }
                            if !hr.is_empty() {
                                pp.text(egui::pos2(left + g.paper_w - g.mr, hy), Align2::RIGHT_CENTER, hr, hf_font.clone(), hf_col);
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
                                pp.text(egui::pos2(left + g.ml, fy), Align2::LEFT_CENTER, fl, hf_font.clone(), hf_col);
                            }
                            if !fc.is_empty() {
                                pp.text(egui::pos2(left + g.paper_w * 0.5, fy), Align2::CENTER_CENTER, fc, hf_font.clone(), hf_col);
                            }
                            if !fr.is_empty() {
                                pp.text(egui::pos2(left + g.paper_w - g.mr, fy), Align2::RIGHT_CENTER, fr, hf_font.clone(), hf_col);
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
            let (gray, _, _, _, _, pb_col) = page_view_colors(pal);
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
                    gray,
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
                    gray,
                );
            }
            // 最后一页右侧/下方也是灰底（网格线画到了整块画布）
            let right = body_x + PAGE_PAD + g.total_w - off_x;
            if right < resp.rect.max.x {
                pp.rect_filled(
                    Rect::from_min_max(
                        egui::pos2(right.max(body_clip.min.x), origin.y),
                        resp.rect.max,
                    ),
                    0.0,
                    gray,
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
                    gray,
                );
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
                let wm_font = FontId::new(34.0, family_named("default-bold"));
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
                                Color32::from_rgba_unmultiplied(pb_col.r(), pb_col.g(), pb_col.b(), 48),
                            );
                            // 页眉小标签
                            pp.text(
                                egui::pos2(r.center().x, r.top() - 8.0),
                                Align2::CENTER_CENTER,
                                label,
                                tag_font.clone(),
                                pb_col,
                            );
                        }
                    }
                }
            }
        }

    }
}
