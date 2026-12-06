use super::*;

/// Zero-allocation ASCII-insensitive check mirroring `sheetcore::cell_images::resolve`
/// so visible-grid scans never allocate a `String` per formula cell on normal spreadsheets.
#[inline]
pub(crate) fn formula_might_be_cell_image(raw: &str) -> bool {
    let s = raw
        .trim_start()
        .trim_start_matches('=')
        .trim_start_matches('@');
    let Some((first, _)) = s.split_once('(') else {
        return false;
    };
    let name = first.trim().rsplit('.').next().unwrap_or("");
    name.eq_ignore_ascii_case("DISPIMG") || name.eq_ignore_ascii_case("IMAGE")
}

fn paint_shape_geometry(
    pt: &egui::Painter,
    r: Rect,
    kind: sheetcore::textbox::ShapeKind,
    fill_c: Option<Color32>,
    line_s: Option<Stroke>,
    fallback_line: Color32,
) {
    let w = r.width();
    let h = r.height();
    match kind {
        sheetcore::textbox::ShapeKind::TextBox | sheetcore::textbox::ShapeKind::Rect => {
            if let Some(fc) = fill_c {
                pt.rect_filled(r, 1.0, fc);
            }
            if let Some(st) = line_s {
                pt.rect_stroke(r, 1.0, st, egui::StrokeKind::Inside);
            }
        }
        sheetcore::textbox::ShapeKind::RoundedRect => {
            let rad = (w.min(h) * 0.22).clamp(6.0, 20.0);
            if let Some(fc) = fill_c {
                pt.rect_filled(r, rad, fc);
            }
            if let Some(st) = line_s {
                pt.rect_stroke(r, rad, st, egui::StrokeKind::Inside);
            }
        }
        sheetcore::textbox::ShapeKind::Line => {
            let st = line_s.unwrap_or_else(|| Stroke::new(2.0_f32, fallback_line));
            pt.line_segment(
                [egui::pos2(r.left() + 2.0, r.center().y), egui::pos2(r.right() - 2.0, r.center().y)],
                st,
            );
        }
        sheetcore::textbox::ShapeKind::Ellipse => {
            let cx = r.center().x;
            let cy = r.center().y;
            let rx = (w * 0.5 - 1.0).max(2.0);
            let ry = (h * 0.5 - 1.0).max(2.0);
            let pts: Vec<egui::Pos2> = (0..36)
                .map(|k| {
                    let a = (k as f32) * std::f32::consts::TAU / 36.0;
                    egui::pos2(cx + rx * a.cos(), cy + ry * a.sin())
                })
                .collect();
            pt.add(egui::Shape::convex_polygon(
                pts,
                fill_c.unwrap_or(Color32::TRANSPARENT),
                line_s.unwrap_or(Stroke::NONE),
            ));
        }
        sheetcore::textbox::ShapeKind::Diamond => {
            let pts = vec![
                egui::pos2(r.center().x, r.top() + 1.0),
                egui::pos2(r.right() - 1.0, r.center().y),
                egui::pos2(r.center().x, r.bottom() - 1.0),
                egui::pos2(r.left() + 1.0, r.center().y),
            ];
            pt.add(egui::Shape::convex_polygon(
                pts,
                fill_c.unwrap_or(Color32::TRANSPARENT),
                line_s.unwrap_or(Stroke::NONE),
            ));
        }
        sheetcore::textbox::ShapeKind::RightArrow => {
            let head_x = r.left() + w * 0.62;
            let shaft_top = r.top() + h * 0.25;
            let shaft_bot = r.bottom() - h * 0.25;
            if let Some(fc) = fill_c {
                let shaft = Rect::from_min_max(
                    egui::pos2(r.left() + 1.0, shaft_top),
                    egui::pos2(head_x, shaft_bot),
                );
                pt.rect_filled(shaft, 0.0, fc);
                let head = vec![
                    egui::pos2(head_x, r.top() + 1.0),
                    egui::pos2(r.right() - 1.0, r.center().y),
                    egui::pos2(head_x, r.bottom() - 1.0),
                ];
                pt.add(egui::Shape::convex_polygon(head, fc, Stroke::NONE));
            }
            if let Some(st) = line_s {
                let outline = vec![
                    egui::pos2(r.left() + 1.0, shaft_top),
                    egui::pos2(head_x, shaft_top),
                    egui::pos2(head_x, r.top() + 1.0),
                    egui::pos2(r.right() - 1.0, r.center().y),
                    egui::pos2(head_x, r.bottom() - 1.0),
                    egui::pos2(head_x, shaft_bot),
                    egui::pos2(r.left() + 1.0, shaft_bot),
                ];
                pt.add(egui::Shape::closed_line(outline, st));
            }
        }
        sheetcore::textbox::ShapeKind::Callout => {
            let body_h = (h * 0.78).max(16.0);
            let body = Rect::from_min_size(r.min, Vec2::new(w, body_h));
            let tail = vec![
                egui::pos2(r.left() + w * 0.18, body.bottom() - 1.0),
                egui::pos2(r.left() + w * 0.34, body.bottom() - 1.0),
                egui::pos2(r.left() + w * 0.12, r.bottom() - 1.0),
            ];
            if let Some(fc) = fill_c {
                pt.rect_filled(body, 6.0, fc);
                pt.add(egui::Shape::convex_polygon(tail.clone(), fc, Stroke::NONE));
            }
            if let Some(st) = line_s {
                pt.rect_stroke(body, 6.0, st, egui::StrokeKind::Inside);
                pt.line_segment([tail[0], tail[2]], st);
                pt.line_segment([tail[1], tail[2]], st);
            }
        }
    }
}

fn paint_arrow_head(pt: &egui::Painter, tip: egui::Pos2, from: egui::Pos2, color: Color32, width: f32) {
    let dir = tip - from;
    let len = dir.length();
    if len <= 2.0 {
        return;
    }
    let u = dir / len;
    let perp = Vec2::new(-u.y, u.x);
    let head_len = (7.0 + width * 1.5).min(len * 0.45);
    let half_w = 3.5 + width * 0.7;
    let base = tip - u * head_len;
    let tri = vec![tip, base + perp * half_w, base - perp * half_w];
    pt.add(egui::Shape::convex_polygon(tri, color, Stroke::NONE));
}

impl SheetApp {
    pub(super) fn draw_grid_textboxes(&mut self, surface: &GridSurface, dumping: bool, dump: &mut Vec<String>) -> Vec<(usize, Rect)> {
        let view = surface.view;
        let cols = surface.view.x.axis;
        let rows = surface.view.y.axis;
        let resp = surface.response;
        let painter = surface.painter;
        let grid_pal = theme::palette();
        // 文本框：画在格子与表格框之上、图表之下（严格裁剪到网格正文区，滚动时绝不溢出列标/行号）
        let grid_body_clip = Rect::from_min_max(
            egui::pos2(view.rect.min.x + view.header.x, view.rect.min.y + view.header.y),
            resp.rect.max,
        )
        .intersect(painter.clip_rect());
        let base_x = view.x.body(0);
        let base_y = view.y.body(0);
        // 连接线（cxnSp）与组合子形状（grpSp）只读渲染（绝不加入 tb_rects，避免误选/拆平写回）
        for (i, ds) in self.wb.sheet(self.sheet_idx).display_shapes.iter().enumerate() {
            let (x, y, w, h) = ds.rect_px(&cols, &rows);
            let r = Rect::from_min_size(egui::pos2(base_x + x, base_y + y), Vec2::new(w, h));
            if ds.is_connector {
                if !r.expand(ds.line_width_px + 8.0).intersects(grid_body_clip) {
                    continue;
                }
                let pt = painter.with_clip_rect(grid_body_clip);
                let mut p0 = egui::pos2(r.left(), r.top());
                let mut p1 = egui::pos2(r.right(), r.bottom());
                if ds.flip_h {
                    std::mem::swap(&mut p0.x, &mut p1.x);
                }
                if ds.flip_v {
                    std::mem::swap(&mut p0.y, &mut p1.y);
                }
                let lc = ds
                    .line
                    .map(|l| Color32::from_rgb(l[0], l[1], l[2]))
                    .unwrap_or(grid_pal.info_fg);
                let st = Stroke::new(ds.line_width_px, lc);
                pt.line_segment([p0, p1], st);
                if ds.head_arrow {
                    paint_arrow_head(&pt, p0, p1, lc, ds.line_width_px);
                }
                if ds.tail_arrow {
                    paint_arrow_head(&pt, p1, p0, lc, ds.line_width_px);
                }
            } else {
                if !r.intersects(grid_body_clip) {
                    continue;
                }
                let pt = painter.with_clip_rect(r.intersect(grid_body_clip));
                let fill_c = ds.fill.map(|f| Color32::from_rgb(f[0], f[1], f[2]));
                let line_s = ds
                    .line
                    .map(|l| Stroke::new(ds.line_width_px, Color32::from_rgb(l[0], l[1], l[2])));
                paint_shape_geometry(&pt, r, ds.kind, fill_c, line_s, grid_pal.info_fg);
                if !ds.text.is_empty() {
                    let fs = (ds.size * 4.0 / 3.0 * self.interaction.paint_scale * self.doc.view.zoom)
                        .max(6.0);
                    let (fam, fsz, _) = if ds.bold {
                        bold_font("", fs)
                    } else {
                        (cell_family(""), fs, false)
                    };
                    let font = FontId::new(fsz, fam);
                    let col = Color32::from_rgb(ds.color[0], ds.color[1], ds.color[2]);
                    let max_w = (w - 8.0).max(8.0);
                    let galley = pt.layout(ds.text.clone(), font, col, max_w);
                    let gx0 = match ds.align {
                        1 => r.center().x - galley.size().x / 2.0,
                        2 => r.right() - 4.0 - galley.size().x,
                        _ => r.left() + 4.0,
                    };
                    pt.galley(egui::pos2(gx0, r.top() + 3.0), galley, col);
                }
            }
            if dumping {
                dump.push(format!(
                    "display_shape ({i}) name={:?} conn={} rect=({:.0},{:.0},{:.0},{:.0}) 填充={:?} 边框={:?}",
                    ds.name,
                    ds.is_connector,
                    r.left(),
                    r.top(),
                    r.width(),
                    r.height(),
                    ds.fill,
                    ds.line
                ));
            }
        }
        let mut tb_rects: Vec<(usize, Rect)> =
            Vec::with_capacity(self.wb.sheet(self.sheet_idx).textboxes.len());
        for (i, tb) in self.wb.sheet(self.sheet_idx).textboxes.iter().enumerate() {
            let (x, y, w, h) = tb.rect_px(&cols, &rows);
            let r = Rect::from_min_size(
                egui::pos2(base_x + x, base_y + y),
                Vec2::new(w, h),
            );
            tb_rects.push((i, r));
            if !r.intersects(grid_body_clip) {
                continue;
            }
            let clip = r.intersect(grid_body_clip);
            let pt = painter.with_clip_rect(clip);
            let fill_c = tb.fill.map(|f| Color32::from_rgb(f[0], f[1], f[2]));
            let line_s = tb.line.map(|l| Stroke::new(1.25_f32, Color32::from_rgb(l[0], l[1], l[2])));
            paint_shape_geometry(&pt, r, tb.kind, fill_c, line_s, grid_pal.info_fg);
            if !tb.text.is_empty() {
                let fs = (tb.size * 4.0 / 3.0 * self.interaction.paint_scale * self.doc.view.zoom).max(6.0);
                let (fam, fsz, _) = if tb.bold { bold_font("", fs) } else { (cell_family(""), fs, false) };
                let font = FontId::new(fsz, fam);
                let col = Color32::from_rgb(tb.color[0], tb.color[1], tb.color[2]);
                let max_w = (w - 8.0).max(8.0);
                let galley = pt.layout(tb.text.clone(), font, col, max_w);
                let gx0 = match tb.align {
                    1 => r.center().x - galley.size().x / 2.0,
                    2 => r.right() - 4.0 - galley.size().x,
                    _ => r.left() + 4.0,
                };
                pt.galley(egui::pos2(gx0, r.top() + 3.0), galley, col);
            }
            if dumping {
                dump.push(format!(
                    "textbox ({i}) rect=({:.0},{:.0},{:.0},{:.0}) 文字={:?} 字号={:.1} 填充={:?} 边框={:?}",
                    r.left(),
                    r.top(),
                    r.width(),
                    r.height(),
                    tb.text,
                    tb.size,
                    tb.fill,
                    tb.line
                ));
            }
        }
        // 选中的文本框：虚线框 + 八个手柄（严格裁剪在网格正文区，绝不覆盖行/列表头）
        if let Some(i) = self.interaction.tb_sel {
            if let Some((_, r)) = tb_rects.iter().find(|(k, _)| *k == i) {
                let r = *r;
                if r.expand(4.0).intersects(grid_body_clip) {
                    let sel_p = painter.with_clip_rect(grid_body_clip);
                    sel_p.add(egui::Shape::dashed_line(
                        &[
                            r.left_top(),
                            r.right_top(),
                            r.right_bottom(),
                            r.left_bottom(),
                            r.left_top(),
                        ],
                        Stroke::new(1.0_f32, grid_pal.accent),
                        4.0,
                        3.0,
                    ));
                    for p in [
                        r.left_top(),
                        egui::pos2(r.center().x, r.top()),
                        r.right_top(),
                        egui::pos2(r.right(), r.center().y),
                        r.right_bottom(),
                        egui::pos2(r.center().x, r.bottom()),
                        r.left_bottom(),
                        egui::pos2(r.left(), r.center().y),
                    ] {
                        sel_p.rect_filled(
                            Rect::from_center_size(p, Vec2::splat(6.0)),
                            0.0,
                            grid_pal.card_bg,
                        );
                        sel_p.rect_stroke(
                            Rect::from_center_size(p, Vec2::splat(6.0)),
                            0.0,
                            Stroke::new(1.0_f32, grid_pal.accent),
                            egui::StrokeKind::Inside,
                        );
                    }
                }
            }
        }
        tb_rects
    }

    pub(super) fn draw_canvas_objects(
        &mut self, ctx: &egui::Context, surface: &GridSurface,
        visible: VisibleCells, tb_rects: &[(usize, Rect)], viewport_hit: bool, dumping: bool, dump: &mut Vec<String>,
    ) -> bool {
        let view = surface.view;
        let resp = surface.response;
        let painter = surface.painter;
        let origin = surface.view.rect.min;
        let head_w = surface.view.header.x;
        let hh = surface.view.header.y;
        let avail = surface.view.rect.size();
        let readonly = surface.readonly;
        let grid_pal = theme::palette();
        let (base_x, base_y) = (view.x.body(0), view.y.body(0));
        let VisibleCells {body_rows, body_cols, frozen_rows, frozen_cols} = visible;
        // 图片（在单元格之上、图表之下；后台异步读 ZIP + 解码 + 64 张有界 LRU 纹理缓存）
        self.caches.img_cache.poll(ctx);
        if dumping {
            if self.wb.sheet(self.sheet_idx).has_formulas() {
                let image_painter = painter.with_clip_rect(
                    Rect::from_min_max(egui::pos2(origin.x + head_w, origin.y + hh), resp.rect.max)
                        .intersect(painter.clip_rect()),
                );
                for &r in frozen_rows.iter().chain(body_rows.iter()) {
                    for &c in frozen_cols.iter().chain(body_cols.iter()) {
                        let sh = self.wb.sheet(self.sheet_idx);
                        let Some(source) = sh.formula_of(r, c) else { continue };
                        if !formula_might_be_cell_image(source) { continue; }
                        let Some(spec) = sheetcore::cell_images::resolve(&self.wb, self.sheet_idx, r, c, source) else { continue };
                        let (r1, c1, r2, c2) = sh.merge_at(r, c).unwrap_or((r, c, r, c));
                        if (r1, c1) != (r, c) { continue; }
                        let cell = Rect::from_min_max(
                            egui::pos2(view.x.position(c1), view.y.position(r1)), egui::pos2(view.x.end_position(c2), view.y.end_position(r2)),
                        );
                        let bg = self.wb.styles.get(sh.style_of(r, c)).fill
                            .map(|[r, g, b]| Color32::from_rgb(r, g, b)).unwrap_or(grid_pal.grid_bg);
                        self.paint_cell_image(spec, cell, &image_painter, ctx, bg, dumping);
                    }
                }
            }
        } else {
            if !viewport_hit {
                self.caches.cf_inputs.grid.viewport.cell_images.clear();
                if self.wb.sheet(self.sheet_idx).has_formulas()
                    && !self.caches.cf_inputs.grid.viewport.cell_image_candidates.is_empty()
                {
                    let mut candidates =
                        std::mem::take(&mut self.caches.cf_inputs.grid.viewport.cell_image_candidates);
                    if candidates.len() > 1 {
                        candidates.sort_unstable();
                        candidates.dedup();
                    }
                    let mut found = Vec::with_capacity(candidates.len());
                    let sh = self.wb.sheet(self.sheet_idx);
                    for &(r, c) in &candidates {
                        let Some(source) = sh.formula_of(r, c) else { continue };
                        if !formula_might_be_cell_image(source) { continue; }
                        let Some(spec) = sheetcore::cell_images::resolve(&self.wb, self.sheet_idx, r, c, source) else { continue };
                        let (r1, c1, r2, c2) = sh.merge_at(r, c).unwrap_or((r, c, r, c));
                        if (r1, c1) != (r, c) { continue; }
                        let cell = Rect::from_min_max(
                            egui::pos2(view.x.position(c1), view.y.position(r1)), egui::pos2(view.x.end_position(c2), view.y.end_position(r2)),
                        );
                        let bg_rgb = self.wb.styles.get(sh.style_of(r, c)).fill;
                        found.push((spec, cell, bg_rgb));
                    }
                    self.caches.cf_inputs.grid.viewport.cell_images = found;
                }
            }
            if !self.caches.cf_inputs.grid.viewport.cell_images.is_empty() {
                let image_painter = painter.with_clip_rect(
                    Rect::from_min_max(egui::pos2(origin.x + head_w, origin.y + hh), resp.rect.max)
                        .intersect(painter.clip_rect()),
                );
                let img_count = self.caches.cf_inputs.grid.viewport.cell_images.len();
                for i in 0..img_count {
                    let (spec, cell, bg_rgb) = self.caches.cf_inputs.grid.viewport.cell_images[i].clone();
                    let bg = bg_rgb
                        .map(|[r, g, b]| Color32::from_rgb(r, g, b))
                        .unwrap_or(grid_pal.grid_bg);
                    self.paint_cell_image(spec, cell, &image_painter, ctx, bg, false);
                }
            }
        }

        let pic_count = self.wb.sheet(self.sheet_idx).pictures.len();
        let pic_preview = self
            .interaction.pic_drag
            .as_ref()
            .and_then(|d| d.preview.map(|p| (d.idx, p)));
        let pic_rect_for = |sh: &sheetcore::Sheet, pic_idx: usize| -> Option<Rect> {
            let pic = sh.pictures.get(pic_idx)?;
            if let Some((di, (pr, poff))) = pic_preview
                && di == pic_idx
            {
                let mut tmp = pic.clone();
                tmp.rect = pr;
                tmp.off = poff;
                Some(view.picture_rect(&tmp))
            } else {
                Some(view.picture_rect(pic))
            }
        };
        let paint_picture_idx = |app: &mut Self, pic_idx: usize, dump: &mut Vec<String>| {
            let clip = egui::Rect::from_min_max(
                egui::pos2(origin.x + head_w, origin.y + hh),
                egui::pos2(origin.x + avail.x, origin.y + avail.y),
            );
            let (rect, part, data, crop, rot_deg, pic_rect_coords) = {
                let sh = app.wb.sheet(app.sheet_idx);
                let Some(pic) = sh.pictures.get(pic_idx) else {
                    return;
                };
                let Some(effective_rect) = pic_rect_for(sh, pic_idx) else {
                    return;
                };
                if !effective_rect.intersects(clip) {
                    return;
                }
                (
                    effective_rect,
                    pic.part.clone(),
                    pic.data.clone(),
                    pic.crop,
                    pic.rot_deg,
                    pic.rect,
                )
            };
            let max_dim = ImgCache::bucket_dim(
                rect.width().max(rect.height()) * ctx.pixels_per_point(),
            );
            let wb_tag = app
                .wb
                .path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            let key = match data.as_ref() {
                Some(d) => format!("mem#{}#{}@{max_dim}", part, d.len()),
                None => format!("{wb_tag}#{}@{max_dim}", part),
            };
            let tex = match data.as_ref() {
                Some(d) => app.mem_texture_state(&key, d, max_dim, dumping, ctx),
                None => app.img_texture_state(&key, &part, max_dim, dumping, ctx),
            };
            let p2 = painter.with_clip_rect(clip);
            match tex {
                ImgTexState::Ready(t) => {
                    let u0 = crop[0].clamp(0.0, 0.9);
                    let v0 = crop[1].clamp(0.0, 0.9);
                    let u1 = (1.0 - crop[2]).clamp(u0 + 0.02, 1.0);
                    let v1 = (1.0 - crop[3]).clamp(v0 + 0.02, 1.0);
                    let uv = egui::Rect::from_min_max(egui::pos2(u0, v0), egui::pos2(u1, v1));
                    if rot_deg.abs() > 0.01 {
                        let rad = rot_deg.to_radians();
                        let (sin_a, cos_a) = rad.sin_cos();
                        let c = rect.center();
                        let rot = |pt: egui::Pos2| -> egui::Pos2 {
                            let dx = pt.x - c.x;
                            let dy = pt.y - c.y;
                            egui::pos2(c.x + dx * cos_a - dy * sin_a, c.y + dx * sin_a + dy * cos_a)
                        };
                        let mut mesh = egui::Mesh::with_texture(t.id());
                        mesh.vertices.push(egui::epaint::Vertex { pos: rot(rect.left_top()), uv: uv.left_top(), color: Color32::WHITE });
                        mesh.vertices.push(egui::epaint::Vertex { pos: rot(rect.right_top()), uv: uv.right_top(), color: Color32::WHITE });
                        mesh.vertices.push(egui::epaint::Vertex { pos: rot(rect.right_bottom()), uv: uv.right_bottom(), color: Color32::WHITE });
                        mesh.vertices.push(egui::epaint::Vertex { pos: rot(rect.left_bottom()), uv: uv.left_bottom(), color: Color32::WHITE });
                        mesh.add_triangle(0, 1, 2);
                        mesh.add_triangle(0, 2, 3);
                        p2.add(egui::Shape::mesh(mesh));
                    } else {
                        p2.image(t.id(), rect, uv, egui::Color32::WHITE);
                    }
                    if dumping {
                        dump.push(format!("pic {} at=({},{},{},{})", part, pic_rect_coords.0, pic_rect_coords.1, pic_rect_coords.2, pic_rect_coords.3));
                    }
                }
                ImgTexState::Loading => {
                    p2.rect_filled(rect, 2.0, grid_pal.surface_subtle());
                    p2.rect_stroke(
                        rect,
                        2.0,
                        Stroke::new(1.0_f32, grid_pal.card_border),
                        egui::StrokeKind::Inside,
                    );
                }
                ImgTexState::Failed => {
                    p2.rect_stroke(
                        rect,
                        0.0,
                        Stroke::new(1.0_f32, grid_pal.err_fg),
                        egui::StrokeKind::Inside,
                    );
                    if dumping {
                        dump.push(format!("pic-broken {} at=({},{},{},{})", part, pic_rect_coords.0, pic_rect_coords.1, pic_rect_coords.2, pic_rect_coords.3));
                    }
                }
            }
        };
        // 图表（浮在单元格之上；实时响应公式/筛选变动 + 源数据彩色高亮 + 零延迟交互浮层）
        self.sync_live_charts();
        let mut painted_pictures=0;
        let mut chart_ui_consumed = false;
        let mut pending_chart_interaction: Option<(usize, chart_view::ChartInteractionOut)> = None;
        let mut pending_pivot_chart_filter: Option<(u64, sheetcore::pivot_engine::PivotFilterTarget, egui::Pos2)> = None;
        if !self.wb.sheet(self.sheet_idx).charts.is_empty() {
            let clip = egui::Rect::from_min_max(
                egui::pos2(origin.x + head_w, origin.y + hh),
                egui::pos2(origin.x + avail.x, origin.y + avail.y),
            );
            if !dumping && self.interaction.chart_sel.is_some() {
                self.paint_selected_chart_source_highlight(&painter, clip, &|i| view.x.position(i), &|i| view.y.position(i));
            }
            let fonts_gen = system_fonts::generation();
            let date_sys = self.wb.date_system;
            let ptr_pos = (!dumping).then(|| resp.hover_pos()).flatten();
            let click_pos = (!dumping && !readonly && resp.clicked())
                .then(|| resp.interact_pointer_pos())
                .flatten();
            let dbl_pos = (!dumping && !readonly && resp.double_clicked())
                .then(|| resp.interact_pointer_pos())
                .flatten();
            let chart_len = self.wb.sheet(self.sheet_idx).charts.len();
            let sh = self.wb.sheet(self.sheet_idx);
            let mut chart_order: Vec<_> = (0..chart_len).collect();
            chart_order.sort_by_key(|&i| sh.charts[i].picture_depth.min(pic_count));
            let hovered_object = ptr_pos.and_then(|p| view.top_object(sh,p));
            for ci in chart_order {
                let depth = self.wb.sheet(self.sheet_idx).charts[ci].picture_depth.min(pic_count);
                while painted_pictures < depth {
                    paint_picture_idx(self, painted_pictures, dump);
                    painted_pictures += 1;
                }
                let chart = &self.wb.sheet(self.sheet_idx).charts[ci];
                let (r1, c1, r2, c2) = self.interaction.chart_drag.as_ref()
                    .filter(|d| d.uid == chart.uid.raw())
                    .and_then(|d| d.preview)
                    .unwrap_or(chart.anchor);
                let rect = Rect::from_min_max(
                    egui::pos2(view.x.position(c1), view.y.position(r1)),
                    egui::pos2(view.x.position(c2), view.y.position(r2)),
                );
                if rect.intersects(clip) {
                    let p2 = painter.with_clip_rect(clip);
                    if dumping {
                        let ch = &self.wb.sheet(self.sheet_idx).charts[ci];
                        chart_view::paint_chart(&p2, rect, ch);
                        dump.push(format!(
                            "chart {:?} 标题={:?} 系列={} 锚点=({},{},{},{})",
                            ch.kind, ch.title, ch.series.len(), r1, c1, r2, c2
                        ));
                    } else {
                        let sh = &self.wb.sheets[self.sheet_idx];
                        let ch = &sh.charts[ci];
                        let shapes = self.caches.cf_inputs.chart_shapes_in(
                            &p2,
                            sh,
                            self.doc_gen,
                            self.workspace.wb_epoch,
                            fonts_gen,
                            ci,
                            rect,
                            ch,
                            date_sys,
                        );
                        grid_render_cache::paint_translated_shapes(&p2, &shapes, rect.min.to_vec2());
                    }
                    if self.interaction.chart_sel == Some(ci) {
                        p2.rect_stroke(
                            rect,
                            4.0,
                            Stroke::new(1.5_f32, grid_pal.accent),
                            egui::StrokeKind::Inside,
                        );
                        for p in [
                            rect.left_top(),
                            rect.right_top(),
                            rect.left_bottom(),
                            rect.right_bottom(),
                            egui::pos2(rect.center().x, rect.top()),
                            egui::pos2(rect.center().x, rect.bottom()),
                            egui::pos2(rect.left(), rect.center().y),
                            egui::pos2(rect.right(), rect.center().y),
                        ] {
                            p2.rect_filled(
                                Rect::from_center_size(p, Vec2::splat(6.0)),
                                1.0,
                                grid_pal.card_bg,
                            );
                            p2.rect_stroke(
                                Rect::from_center_size(p, Vec2::splat(6.0)),
                                1.0,
                                Stroke::new(1.0_f32, grid_pal.accent),
                                egui::StrokeKind::Inside,
                            );
                        }
                    }
                    // WPS 数据透视图交互式字段筛选按钮（左上页筛选 / 左下行字段 / 右下列字段）
                    if !dumping
                        && self.interaction.chart_drag.is_none()
                        && !self.pivot_ui.hide_chart_field_buttons
                        && rect.width() >= 140.0
                        && rect.height() >= 90.0
                    {
                        let psrc = self.wb.sheets[self.sheet_idx].charts[ci].pivot_source.clone();
                        if !psrc.is_empty()
                            && let Some(pidx) = self.find_pivot_for_chart_source(&psrc)
                        {
                            let model = &self.wb.pivots[pidx];
                            let pid = model.id;
                            let pal = theme::palette();
                            let src_names = self
                                .wb
                                .sheets
                                .iter()
                                .find(|s| {
                                    model.source_sheet_id.is_some_and(|id| id == s.identity)
                                        || s.name.eq_ignore_ascii_case(&model.source_sheet)
                                })
                                .map(|s| {
                                    sheetcore::pivot_engine::source_field_names(s, model.spec.source)
                                })
                                .unwrap_or_default();
                            let fname_of = |col: u32| -> String {
                                col.checked_sub(model.spec.source.1)
                                    .and_then(|k| src_names.get(k as usize))
                                    .cloned()
                                    .unwrap_or_else(|| sheetcore::model::col_label(col))
                            };
                            let mut pills: Vec<(Rect, String, bool, sheetcore::pivot_engine::PivotFilterTarget)> = Vec::new();
                            // 左上角：页筛选字段（使用矢量下拉箭头，杜绝字形缺字方块）
                            let mut px = rect.left() + 8.0;
                            let py = rect.top() + 6.0;
                            for (fi, ff) in model.spec.filters.iter().enumerate().take(3) {
                                let txt = fname_of(ff.col);
                                let w = (txt.chars().count() as f32 * 9.5 + 24.0).clamp(48.0, 118.0);
                                if px + w > rect.right() - 8.0 { break; }
                                pills.push((
                                    Rect::from_min_size(egui::pos2(px, py), Vec2::new(w, 19.0)),
                                    txt,
                                    !ff.keep.is_empty(),
                                    sheetcore::pivot_engine::PivotFilterTarget::PageFilter(fi),
                                ));
                                px += w + 4.0;
                            }
                            // 左下角：行字段
                            let mut rx = rect.left() + 8.0;
                            let by = rect.bottom() - 25.0;
                            for (ri, rf) in model.spec.rows.iter().enumerate().take(3) {
                                let txt = fname_of(rf.col);
                                let w = (txt.chars().count() as f32 * 9.5 + 24.0).clamp(48.0, 118.0);
                                if rx + w > rect.center().x + 20.0 { break; }
                                let active = model.options.row_ext.get(ri).is_some_and(|e| e.is_filtered());
                                pills.push((
                                    Rect::from_min_size(egui::pos2(rx, by), Vec2::new(w, 19.0)),
                                    txt,
                                    active,
                                    sheetcore::pivot_engine::PivotFilterTarget::RowField(ri),
                                ));
                                rx += w + 4.0;
                            }
                            // 右下角：列字段
                            let mut cx = rect.right() - 8.0;
                            for (ci_f, cf) in model.spec.cols.iter().enumerate().take(2) {
                                let txt = fname_of(cf.col);
                                let w = (txt.chars().count() as f32 * 9.5 + 24.0).clamp(48.0, 118.0);
                                if cx - w < rx + 6.0 { break; }
                                let active = model.options.col_ext.get(ci_f).is_some_and(|e| e.is_filtered());
                                pills.push((
                                    Rect::from_min_size(egui::pos2(cx - w, by), Vec2::new(w, 19.0)),
                                    txt,
                                    active,
                                    sheetcore::pivot_engine::PivotFilterTarget::ColField(ci_f),
                                ));
                                cx -= w + 4.0;
                            }
                            for (pr, txt, active, target) in pills {
                                let hovered = ptr_pos.is_some_and(|p| pr.contains(p));
                                let bg = if active {
                                    pal.accent_tint
                                } else if hovered {
                                    pal.hover
                                } else {
                                    Color32::from_rgba_unmultiplied(pal.card_bg.r(), pal.card_bg.g(), pal.card_bg.b(), 236)
                                };
                                let border = if active || hovered { pal.accent } else { pal.card_border };
                                let fg = if active {
                                    if pal.theme == theme::AppTheme::HighContrast { pal.text } else { pal.accent }
                                } else {
                                    pal.text
                                };
                                p2.rect(pr, 3.0, bg, Stroke::new(1.0_f32, border), egui::StrokeKind::Inside);
                                let text_clip = Rect::from_min_max(
                                    egui::pos2(pr.left() + 5.0, pr.top()),
                                    egui::pos2((pr.right() - 15.0).max(pr.left() + 6.0), pr.bottom()),
                                )
                                .intersect(p2.clip_rect());
                                p2.with_clip_rect(text_clip).text(
                                    egui::pos2(pr.left() + 6.0, pr.center().y),
                                    Align2::LEFT_CENTER,
                                    &txt,
                                    FontId::proportional(11.0),
                                    fg,
                                );
                                let cc = egui::pos2(pr.right() - 8.5, pr.center().y);
                                let caret_col = if active { fg } else { pal.text_weak };
                                p2.add(egui::Shape::line(
                                    vec![
                                        cc + Vec2::new(-3.0, -1.3),
                                        cc + Vec2::new(0.0, 1.7),
                                        cc + Vec2::new(3.0, -1.3),
                                    ],
                                    Stroke::new(1.25_f32, caret_col),
                                ));
                                if active {
                                    p2.circle_filled(cc + Vec2::new(3.6, 3.0), 1.4, pal.accent);
                                }
                                if hovered {
                                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                }
                                if !readonly && click_pos.is_some_and(|p| pr.contains(p)) {
                                    chart_ui_consumed = true;
                                    pending_pivot_chart_filter = Some((pid, target, egui::pos2(pr.left(), pr.bottom() + 2.0)));
                                }
                            }
                        }
                    }
                    if !dumping && self.interaction.chart_drag.is_none() && (hovered_object == Some((true,ci)) || self.interaction.chart_sel == Some(ci)) {
                        let ch = &self.wb.sheets[self.sheet_idx].charts[ci];
                        let out = chart_view::paint_chart_interactive_overlay(
                            &p2,
                            rect,
                            ch,
                            ptr_pos.filter(|_| hovered_object == Some((true,ci))),
                            click_pos.filter(|_| hovered_object == Some((true,ci))),
                            dbl_pos.filter(|_| hovered_object == Some((true,ci))),
                            self.interaction.chart_sel == Some(ci),
                            date_sys,
                        );
                        if out.hovered {
                            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        if out.quick_action.is_some()
                            || out.toggled_legend_series.is_some()
                            || out.isolated_legend_series.is_some()
                            || out.title_double_clicked
                        {
                            chart_ui_consumed = true;
                            pending_chart_interaction = Some((ci, out));
                        }
                    }
                }
            }
        }
        for pi in painted_pictures..pic_count { paint_picture_idx(self, pi, dump); }
        // 选中的图片：8 向缩放手柄（严格裁剪在网格正文区）+ 悬浮快捷工具条（旋转/裁剪/置顶/置底/复制/删除）
        let mut pic_bar_act: Option<(usize, u8)> = None;
        if let Some(i) = self.interaction.pic_sel {
            if let Some(rect) = pic_rect_for(self.wb.sheet(self.sheet_idx), i) {
                let pic_clip = Rect::from_min_max(
                    egui::pos2(origin.x + head_w, origin.y + hh),
                    resp.rect.max,
                )
                .intersect(painter.clip_rect());
                if rect.expand(4.0).intersects(pic_clip) {
                    let pic_sel_p = painter.with_clip_rect(pic_clip);
                    let accent = grid_pal.accent;
                    pic_sel_p.rect_stroke(rect, 0.0, Stroke::new(1.5_f32, accent), egui::StrokeKind::Inside);
                    for pt in [
                        rect.left_top(),
                        egui::pos2(rect.center().x, rect.top()),
                        rect.right_top(),
                        egui::pos2(rect.right(), rect.center().y),
                        rect.right_bottom(),
                        egui::pos2(rect.center().x, rect.bottom()),
                        rect.left_bottom(),
                        egui::pos2(rect.left(), rect.center().y),
                    ] {
                        let hr = Rect::from_center_size(pt, Vec2::splat(7.0));
                        pic_sel_p.rect_filled(hr, 1.0, grid_pal.card_bg);
                        pic_sel_p.rect_stroke(hr, 1.0, Stroke::new(1.2_f32, accent), egui::StrokeKind::Inside);
                    }
                }
                if !readonly && !dumping && !self.chrome.dialog_modal && self.interaction.pic_drag.is_none() {
                    let bar_y = (rect.top() - 30.0).max(origin.y + hh + 2.0);
                    let bar_x = rect.left().clamp(origin.x + head_w + 2.0, (resp.rect.right() - 410.0).max(origin.x + head_w + 2.0));
                    egui::Area::new(egui::Id::new("pic_float_toolbar"))
                        .fixed_pos(egui::pos2(bar_x, bar_y))
                        .order(egui::Order::Foreground)
                        .show(ctx, |ui| {
                            let pal = crate::theme::palette();
                            egui::Frame::NONE
                                .fill(pal.card_bg)
                                .stroke(Stroke::new(1.0_f32, pal.card_border))
                                .corner_radius(4.0)
                                .inner_margin(egui::Margin::symmetric(6, 3))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 4.0;
                                        if ui.small_button("嵌入单元格").on_hover_text("转为单元格内嵌图片（随行排序筛选）").clicked() { pic_bar_act = Some((i, 7)); }
                                        if ui.small_button("贴合单元格").on_hover_text("保持比例居中贴合当前单元格").clicked() { pic_bar_act = Some((i, 8)); }
                                        if ui.small_button("旋转90°").clicked() { pic_bar_act = Some((i, 1)); }
                                        if ui.small_button("裁剪").clicked() { pic_bar_act = Some((i, 2)); }
                                        if ui.small_button("置顶").clicked() { pic_bar_act = Some((i, 3)); }
                                        if ui.small_button("置底").clicked() { pic_bar_act = Some((i, 4)); }
                                        if ui.small_button("复制").clicked() { pic_bar_act = Some((i, 5)); }
                                        if ui.small_button("删除").clicked() { pic_bar_act = Some((i, 6)); }
                                    });
                                });
                        });
                }
            }
        }
        if let Some((pi, act)) = pic_bar_act {
            match act {
                1 => self.pic_rotate_90(pi),
                2 => self.dialogs.collab_chart_app.pic_crop_dlg = Some(pi),
                3 => self.pic_zorder(pi, true),
                4 => self.pic_zorder(pi, false),
                5 => self.pic_duplicate(pi),
                6 => self.pic_delete(pi),
                7 => self.pic_embed_in_cell(pi),
                8 => self.pic_fit_to_cell(pi),
                _ => {}
            }
        }

        if let Some((pid, target, pos)) = pending_pivot_chart_filter {
            self.open_pivot_grid_filter(pid, target, pos);
        } else if let Some((ci, out)) = pending_chart_interaction {
            self.apply_chart_interaction(ci, out);
        }

        // 文本框：手柄缩放、本体拖动、双击编辑、绘制模式（屏幕坐标先换算到表格坐标）
        if !readonly {
            if self.interaction.tb_insert {
                ctx.set_cursor_icon(egui::CursorIcon::Crosshair);
            }
            let tb_sheet_rects: Vec<(usize, (f32, f32, f32, f32))> = tb_rects
                .iter()
                .map(|(i, r)| (*i, (r.left() - base_x, r.top() - base_y, r.width(), r.height())))
                .collect();
            if resp.drag_started() {
                if let Some(pos) = resp.interact_pointer_pos() {
                    let sp = egui::pos2(pos.x - base_x, pos.y - base_y);
                    let tbs = self.wb.sheet(self.sheet_idx).textboxes.clone();
                    self.interaction.tb_drag = self.tb_drag_begin(sp, &tb_sheet_rects, &tbs);
                }
            }
            if resp.dragged() {
                if let (Some(mut d), Some(pos)) = (self.interaction.tb_drag.take(), resp.interact_pointer_pos()) {
                    let sp = egui::pos2(pos.x - base_x, pos.y - base_y);
                    self.tb_drag_update(&mut d, sp);
                    self.interaction.tb_drag = Some(d);
                }
            }
            if resp.drag_stopped() {
                if let Some(d) = self.interaction.tb_drag.take() {
                    self.tb_drag_end(d);
                }
            }
            // 绘制模式下单击：按默认尺寸放一个
            if self.interaction.tb_insert && resp.clicked() {
                if let Some(pos) = resp.interact_pointer_pos() {
                    let (lx, ly) = (pos.x - base_x, pos.y - base_y);
                    self.interaction.tb_insert = false;
                    self.tb_create(lx, ly, 180.0, 60.0);
                    let idx = self.interaction.tb_sel.unwrap_or(0);
                    self.tb_open_edit(idx);
                }
            }
            // 双击文本框 → 编辑内容
            if resp.double_clicked() {
                if let Some(pos) = resp.interact_pointer_pos() {
                    let (lx, ly) = (pos.x - base_x, pos.y - base_y);
                    if let Some((i, _)) = tb_sheet_rects
                        .iter()
                        .rev()
                        .find(|(_, (x, y, w, h))| {
                            egui::Rect::from_min_size(egui::pos2(*x, *y), Vec2::new(*w, *h))
                                .contains(egui::pos2(lx, ly))
                        })
                        .map(|(i, r)| (*i, *r))
                    {
                        self.interaction.tb_sel = Some(i);
                        self.tb_open_edit(i);
                    }
                }
            }
        }

        // 图表拖动 / 缩放（手柄优先，其次拖图表本体；松手写入可撤销历史）
        if !readonly {
            if resp.drag_started() && !chart_ui_consumed {
                if let Some(pos) = ctx.input(|i| i.pointer.press_origin()).or(resp.interact_pointer_pos())
                    && !matches!(view.top_object(self.wb.sheet(self.sheet_idx),pos), Some((false,_))) {
                    let sh = self.wb.sheet(self.sheet_idx);
                    let mut started: Option<ChartDrag> = None;
                    if let Some(i) = self.interaction.chart_sel {
                        if let Some(ch) = sh.charts.get(i) {
                            let r = view.chart_rect(ch);
                            if let Some(mode) = chart_handle_at(r, pos) {
                                started = Some(ChartDrag {
                                    idx: i,
                                    mode,
                                    start: pos,
                                    rect: (r.left(), r.top(), r.right(), r.bottom()),
                                    anchor: ch.anchor,
                                    uid: ch.uid.raw(),
                                    preview: None,
                                });
                            }
                        }
                    }
                    if started.is_none() {
                        let hit = sh
                            .charts
                            .iter()
                            .enumerate()
                            .rev()
                            .find_map(|(i, ch)| {
                                let r = view.chart_rect(ch);
                                r.contains(pos).then(|| {
                                    (
                                        i,
                                        ChartDrag {
                                            idx: i,
                                            mode: 0,
                                            start: pos,
                                            rect: (r.left(), r.top(), r.right(), r.bottom()),
                                            anchor: ch.anchor,
                                            uid: ch.uid.raw(),
                                            preview: None,
                                        },
                                    )
                                })
                            });
                        if let Some((i, drag)) = hit {
                            self.interaction.chart_sel = Some(i);
                            started = Some(drag);
                        }
                    }
                    self.interaction.chart_drag = started.filter(|d| self.chart_edit_allowed(d.idx, "调整图表"));
                    if self.interaction.chart_drag.is_some() { self.bind_layout_drag(); }
                }
            }
            if resp.dragged() || resp.drag_stopped() {
                if let (Some(d), Some(pos)) = (self.interaction.chart_drag.clone(), resp.interact_pointer_pos()) {
                    let dx = pos.x - d.start.x;
                    let dy = pos.y - d.start.y;
                    let (mut x0, mut y0, mut x1, mut y1) = d.rect;
                    match d.mode {
                        0 => {
                            x0 += dx;
                            x1 += dx;
                            y0 += dy;
                            y1 += dy;
                        }
                        1 => {
                            x0 += dx;
                            y0 += dy;
                        }
                        2 => y0 += dy,
                        3 => {
                            x1 += dx;
                            y0 += dy;
                        }
                        4 => x1 += dx,
                        5 => {
                            x1 += dx;
                            y1 += dy;
                        }
                        6 => y1 += dy,
                        7 => {
                            x0 += dx;
                            y1 += dy;
                        }
                        _ => x0 += dx,
                    }
                    if x1 - x0 >= 48.0 && y1 - y0 >= 36.0 {
                        let nearest_col = |x: f32| {
                            let col = view.x.index_at(x);
                            if col < 16_383 && x - view.x.position(col) > view.x.end_position(col) - x { col+1 } else { col }
                        };
                        let nearest_row = |y: f32| {
                            let row = view.y.index_at(y);
                            if row < 1_048_575 && y - view.y.position(row) > view.y.end_position(row) - y { row+1 } else { row }
                        };
                        let c1 = nearest_col(x0);
                        let r1 = nearest_row(y0);
                        let c2 = nearest_col(x1).max(c1+1);
                        let r2 = nearest_row(y1).max(r1+1);
                        self.interaction.chart_drag.as_mut().unwrap().preview = Some((r1, c1, r2, c2));
                        self.status = format!(
                            "图表{} {}",
                            if d.mode == 0 { "移动" } else { "调整大小" },
                            cell_name(r1, c1)
                        );
                    }
                }
            }
            if resp.drag_stopped() {
                if let Some(d) = self.interaction.chart_drag.take() {
                    self.finish_chart_drag(d);
                }
            }

            // 图片拖动 / 缩放（和图表同一套手柄判定；松手进撤销栈）
            if resp.drag_started() && self.interaction.chart_drag.is_none() {
                if let Some(pos) = ctx.input(|i| i.pointer.press_origin()).or(resp.interact_pointer_pos()) {
                    let pics = self.wb.sheet(self.sheet_idx).pictures.clone();
                    let mut started: Option<PicDrag> = None;
                    if let Some(i) = self.interaction.pic_sel {
                        if let Some(pic) = pics.get(i) {
                            let r = view.picture_rect(pic);
                            if let Some(mode) = chart_handle_at(r, pos) {
                                started = Some(PicDrag {
                                    idx: i,
                                    mode,
                                    start: pos,
                                    rect: (r.left(), r.top(), r.right(), r.bottom()),
                                    before: pic.clone(),
                                    preview: None,
                                });
                            }
                        }
                    }
                    if started.is_none() {
                        for (i, pic) in pics.iter().enumerate().rev() {
                            let r = view.picture_rect(pic);
                            if r.contains(pos) {
                                self.interaction.pic_sel = Some(i);
                                started = Some(PicDrag {
                                    idx: i,
                                    mode: 0,
                                    start: pos,
                                    rect: (r.left(), r.top(), r.right(), r.bottom()),
                                    before: pic.clone(),
                                    preview: None,
                                });
                                break;
                            }
                        }
                    }
                    self.interaction.pic_drag = started.filter(|_| self.object_edit_allowed("调整图片"));
                    if self.interaction.pic_drag.is_some() { self.bind_layout_drag(); }
                }
            }
            if resp.dragged() || resp.drag_stopped() {
                if let (Some(d), Some(pos)) = (self.interaction.pic_drag.as_ref(), resp.interact_pointer_pos()) {
                    let dx = pos.x - d.start.x;
                    let dy = pos.y - d.start.y;
                    let (mut x0, mut y0, mut x1, mut y1) = d.rect;
                    match d.mode {
                        0 => {
                            x0 += dx;
                            x1 += dx;
                            y0 += dy;
                            y1 += dy;
                        }
                        1 => { x0 += dx; y0 += dy; }
                        2 => y0 += dy,
                        3 => { x1 += dx; y0 += dy; }
                        4 => x1 += dx,
                        5 => { x1 += dx; y1 += dy; }
                        6 => y1 += dy,
                        7 => { x0 += dx; y1 += dy; }
                        _ => x0 += dx,
                    }
                    if x1 - x0 >= 24.0 && y1 - y0 >= 16.0 {
                        let c1 = view.x.index_at(x0); let r1 = view.y.index_at(y0);
                        let c2 = view.x.index_at(x1); let r2 = view.y.index_at(y1);
                        let offs = [x0-view.x.position(c1),y0-view.y.position(r1),x1-view.x.position(c2),y1-view.y.position(r2)]
                            .map(|v| (v * 9525. / view.zoom.max(0.01)).round().max(0.) as i64);
                        let mode = d.mode;
                        self.interaction.pic_drag.as_mut().unwrap().preview = Some(((r1, c1, r2, c2), offs));
                        self.status = format!(
                            "图片{} {}",
                            if mode == 0 { "移动" } else { "缩放" },
                            cell_name(r1, c1)
                        );
                    }
                }
            }
            if resp.drag_stopped() {
                if let Some(d) = self.interaction.pic_drag.take() {
                    self.finish_picture_drag(d);
                }
            }
            let handle_cursor = |mode: u8| match mode {
                0 => egui::CursorIcon::Grabbing,
                1 | 5 => egui::CursorIcon::ResizeNwSe,
                3 | 7 => egui::CursorIcon::ResizeNeSw,
                2 | 6 => egui::CursorIcon::ResizeVertical,
                _ => egui::CursorIcon::ResizeHorizontal,
            };
            if let Some(d) = &self.interaction.chart_drag {
                ctx.set_cursor_icon(handle_cursor(d.mode));
            } else if let Some(d) = &self.interaction.pic_drag {
                ctx.set_cursor_icon(handle_cursor(d.mode));
            } else if self.interaction.tb_drag.is_some() {
                ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
            } else if resp.hovered() && !self.chrome.dialog_modal {
                if let Some(pos) = resp.hover_pos() {
                    let sh = self.wb.sheet(self.sheet_idx);
                    if let Some(ci) = self.interaction.chart_sel
                        && let Some(ch) = sh.charts.get(ci)
                        && let Some(m) = chart_handle_at(view.chart_rect(ch), pos)
                    {
                        ctx.set_cursor_icon(handle_cursor(m));
                    } else if let Some(pi) = self.interaction.pic_sel
                        && let Some(pic) = sh.pictures.get(pi)
                        && let Some(m) = chart_handle_at(view.picture_rect(pic), pos)
                    {
                        ctx.set_cursor_icon(handle_cursor(m));
                    }
                }
            }
        }

        chart_ui_consumed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cell_image_formula_zero_alloc_filter_matches_only_image_and_dispimg() {
        assert!(formula_might_be_cell_image("=IMAGE(\"https://example.com/a.png\")"));
        assert!(formula_might_be_cell_image("=_xlfn.DISPIMG(\"ID_123\",1)"));
        assert!(formula_might_be_cell_image("=@_xlfn._xlws.image(B1)"));
        assert!(formula_might_be_cell_image("=dispimg(\"id_1\", 1)"));
        assert!(!formula_might_be_cell_image("=IF(A1>0, image(B1), \"\")"));
        assert!(!formula_might_be_cell_image("=SUM(A1:A1000)"));
        assert!(!formula_might_be_cell_image("=VLOOKUP(A1,Sheet2!A:D,3,FALSE)"));
        assert!(!formula_might_be_cell_image("=A1+B1"));
        assert!(!formula_might_be_cell_image(""));
    }

    #[test]
    fn display_shapes_render_read_only_without_entering_tb_rects() {
        let _env = crate::test_env::TestEnv::new("canvas_display_shapes");
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures/qa01/formats/shapes.xlsx");
        let ctx = egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.wb = sheetcore::xlsx::load(&fixture).expect("load shapes.xlsx");
        app.sheet_idx = 0;

        let mut tb_rect_count = 0usize;
        let mut dump = Vec::new();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 800.0),
            )),
            ..Default::default()
        };
        let (cols, rows) = {
            let sh = app.wb.sheet(app.sheet_idx);
            (sh.cols.clone(), sh.rows.clone())
        };
        let _ = ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let rect = ui.available_rect_before_wrap();
                let (resp, painter) = ui.allocate_painter(rect.size(), egui::Sense::hover());
                let header = egui::vec2(48.0, 24.0);
                let body = rect.min + header;
                let view = super::GridViewport::new(
                    rect,
                    header,
                    body,
                    (&cols, &rows),
                    (0, 0),
                    egui::Vec2::ZERO,
                    egui::Vec2::ZERO,
                    false,
                    None,
                    1.0,
                );
                let surface = super::GridSurface {
                    view: &view,
                    response: &resp,
                    painter: &painter,
                    readonly: false,
                };
                let tb_rects = app.draw_grid_textboxes(&surface, true, &mut dump);
                tb_rect_count = tb_rects.len();
            });
        });

        assert_eq!(tb_rect_count, 1, "only editable BoxB should be in tb_rects");
        assert!(dump.iter().any(|l| l.contains("textbox (0)")), "BoxB must render: {dump:?}");
        assert!(
            dump.iter().any(|l| l.contains("display_shape") && l.contains("LinkAB") && l.contains("conn=true")),
            "LinkAB connector must render read-only: {dump:?}"
        );
        assert!(
            dump.iter().any(|l| l.contains("display_shape") && l.contains("BoxA") && l.contains("conn=false")),
            "GroupAC child BoxA must render read-only: {dump:?}"
        );
        assert!(
            dump.iter().any(|l| l.contains("display_shape") && l.contains("OvalC") && l.contains("conn=false")),
            "GroupAC child OvalC must render read-only: {dump:?}"
        );
    }
}
