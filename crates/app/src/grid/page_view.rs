use super::*;

impl SheetApp {
    pub(super) fn draw_page_paper(&self, surface: &GridSurface) {
        let view = surface.view;
        let (resp,painter) = (surface.response,surface.painter);
        let (body_x,body_y) = (view.x.body_start, view.y.body_start);
        let (off_x,off_y) = (view.x.scroll, view.y.scroll);
        let (head_w,hh) = (view.header.x, view.header.y);
        let origin = view.rect.min;
        // 页面布局：灰底 + 白色页纸 + 页眉页脚
        if let Some(g) = view.page {
            let body_clip = Rect::from_min_max(
                egui::pos2(origin.x + head_w, origin.y + hh),
                resp.rect.max,
            );
            let pp = painter.with_clip_rect(body_clip);
            pp.rect_filled(resp.rect, 0.0, Color32::from_rgb(191, 191, 191));
            for k in 0..g.pages_x {
                let left = body_x + PAGE_PAD + k as f32 * (g.paper_w + PAGE_GAP) - off_x;
                if left >= body_clip.max.x || left + g.paper_w <= body_clip.min.x {
                    continue;
                }
                for j in 0..g.pages_y {
                    let top = body_y + PAGE_PAD + j as f32 * (g.paper_h + PAGE_GAP) - off_y;
                    if top >= body_clip.max.y || top + g.paper_h <= body_clip.min.y {
                        continue;
                    }
                    let r = Rect::from_min_size(
                        egui::pos2(left, top),
                        Vec2::new(g.paper_w, g.paper_h),
                    );
                    pp.rect_filled(
                        r.translate(Vec2::new(2.0, 2.0)),
                        0.0,
                        Color32::from_rgb(150, 150, 150),
                    );
                    pp.rect_filled(r, 0.0, Color32::WHITE);
                    pp.rect_stroke(
                        r,
                        0.0,
                        Stroke::new(1.0, Color32::from_rgb(196, 196, 196)),
                        egui::StrokeKind::Inside,
                    );
                    if self.view_mode == 2 {
                        pp.rect_stroke(
                            r,
                            0.0,
                            Stroke::new(1.5, Color32::from_rgb(37, 99, 235)),
                            egui::StrokeKind::Inside,
                        );
                    }
                    if self.view_mode == 1 {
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
                        let hctx = print_studio::make_header_ctx(&self.wb, self.sheet_idx);
                        let hf_col = Color32::from_rgb(100, 116, 139);
                        let hf_font = FontId::proportional(11.0);
                        if !hdr_tpl.is_empty() {
                            let (hl, hc, hr) = sheetcore::print::header_parts_with_ctx(
                                hdr_tpl,
                                disp_no,
                                total_pg,
                                Some(&hctx),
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
                                Some(&hctx),
                            );
                            let fy = top + g.paper_h - g.mb * 0.5;
                            if !fl.is_empty() {
                                pp.text(egui::pos2(left + g.ml, fy), Align2::LEFT_CENTER, fl, hf_font.clone(), hf_col);
                            }
                            if !fc.is_empty() {
                                pp.text(egui::pos2(left + g.paper_w * 0.5, fy), Align2::CENTER_CENTER, fc, hf_font.clone(), hf_col);
                            }
                            if !fr.is_empty() {
                                pp.text(egui::pos2(left + g.paper_w - g.mr, fy), Align2::RIGHT_CENTER, fr, hf_font, hf_col);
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
            let body_clip = Rect::from_min_max(
                egui::pos2(origin.x + head_w, origin.y + hh),
                resp.rect.max,
            );
            let pp = painter.with_clip_rect(body_clip);
            let gray = Color32::from_rgb(191, 191, 191);
            for k in 0..g.pages_x.saturating_sub(1) {
                let x0 =
                    body_x + PAGE_PAD + k as f32 * (g.paper_w + PAGE_GAP) + g.paper_w - off_x;
                pp.rect_filled(
                    Rect::from_min_max(
                        egui::pos2(x0, origin.y),
                        egui::pos2(x0 + PAGE_GAP, resp.rect.max.y),
                    ),
                    0.0,
                    gray,
                );
            }
            for j in 0..g.pages_y.saturating_sub(1) {
                let y0 =
                    body_y + PAGE_PAD + j as f32 * (g.paper_h + PAGE_GAP) + g.paper_h - off_y;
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
            if self.view_mode == 2 {
                let over_then_down = self.wb.sheet(self.sheet_idx).page.page_order_over_then_down;
                let first_no = self.wb.sheet(self.sheet_idx).page.first_page_number;
                for k in 0..g.pages_x {
                    let left = body_x + PAGE_PAD + k as f32 * (g.paper_w + PAGE_GAP) - off_x;
                    for j in 0..g.pages_y {
                        let top = body_y + PAGE_PAD + j as f32 * (g.paper_h + PAGE_GAP) - off_y;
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
                                FontId::new(34.0, family_named("default-bold")),
                                Color32::from_rgba_unmultiplied(37, 99, 235, 42),
                            );
                            // 页眉小标签
                            pp.text(
                                egui::pos2(r.center().x, r.top() - 8.0),
                                Align2::CENTER_CENTER,
                                label,
                                FontId::proportional(11.0),
                                Color32::from_rgb(37, 99, 235),
                            );
                        }
                    }
                }
            }
        }

    }
}
