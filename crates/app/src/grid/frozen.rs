use super::*;

pub(super) struct FrozenLayer<'a> {
    pub(super) visible: VisibleCells<'a>,
    pub(super) first_body: (u32,u32),
    pub(super) first_split: (u32,u32),
    pub(super) merges: &'a [(u32,u32,u32,u32)],
    pub(super) conditional: &'a std::collections::HashMap<(u32,u32),sheetcore::cf::Overlay>,
    pub(super) has_notes: bool,
    pub(super) filter_headers: &'a FilterHeaders,
    pub(super) font_zoom: f32,
    pub(super) viewport_hit: bool,
    pub(super) grid_line: Color32,
    pub(super) grid_stroke: Stroke,
    pub(super) live_preview: Option<&'a crate::wps_menus::LiveStylePreview>,
    pub(super) preview_rects: &'a [(u32, u32, u32, u32)],
    pub(super) preview_table_rect: Option<(u32, u32, u32, u32, bool)>,
}

impl SheetApp {
    pub(super) fn draw_frozen_cells(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, surface: &GridSurface,
        lines: &GridLines, layer: FrozenLayer, dumping:bool, dump: &mut Vec<String>) {
        let FrozenLayer { visible, first_body:(first_row,first_col), first_split:(first_split_row,first_split_col),
            merges:vis_merges, conditional:cf_map, has_notes,filter_headers,font_zoom,viewport_hit,grid_line,grid_stroke,
            live_preview, preview_rects, preview_table_rect } = layer;
        let VisibleCells {body_rows,body_cols,frozen_rows,frozen_cols} = visible;
        let (view,painter,readonly) = (surface.view,surface.painter,surface.readonly);
        let (avail,origin) = (view.rect.size(),view.rect.min);
        let (head_w,hh) = (view.header.x,view.header.y);
        let (cols,rows) = (view.x.axis,view.y.axis);
        let (fx,fy) = (view.x.frozen_index,view.y.frozen_index);
        let (body_x,body_y) = (view.x.body_start,view.y.body_start);
        let (off_x,is_split) = (view.x.scroll,view.split);
        let si = self.sheet_idx;
        let grid_pal = self.effective_grid_palette();
        let net_site = self.net.as_ref().map(|n| n.site);
        let ppp = ctx.pixels_per_point().max(1.0);
        // 冻结区单元格（覆盖在主体之上）
        if fx > 0 || fy > 0 {
            if viewport_hit {
                for (clip, shapes) in &self.caches.cf_inputs.grid.viewport.frozen_batches {
                    if !shapes.is_empty() {
                        painter.with_clip_rect(*clip).extend(shapes.iter().cloned());
                    }
                }
            } else if dumping {
                let base_clip = painter.clip_rect();
                let clip_left = Rect::from_min_max(egui::pos2(origin.x + head_w, body_y), egui::pos2(body_x, origin.y + avail.y)).intersect(base_clip);
                let clip_top = Rect::from_min_max(egui::pos2(body_x, origin.y + hh), egui::pos2(origin.x + avail.x, body_y)).intersect(base_clip);
                let clip_corner = Rect::from_min_max(egui::pos2(origin.x + head_w, origin.y + hh), egui::pos2(body_x, body_y)).intersect(base_clip);
                let clip_corner_spill = if !is_split && off_x <= 0.5 {
                    Rect::from_min_max(egui::pos2(origin.x + head_w, origin.y + hh), egui::pos2(origin.x + avail.x, body_y)).intersect(base_clip)
                } else {
                    clip_corner
                };
                let merge_in_left = |mc1: u32, mc2: u32| (!is_split && mc1 < fx) || (is_split && mc2 >= first_split_col && view.x.frozen(mc1) < body_x);
                let merge_in_top = |mr1: u32, mr2: u32| (!is_split && mr1 < fy) || (is_split && mr2 >= first_split_row && view.y.frozen(mr1) < body_y);
                if fx > 0 && clip_left.width() > 0.0 && clip_left.height() > 0.0 {
                    let p2 = painter.with_clip_rect(clip_left);
                    p2.rect_filled(clip_left, 0.0, grid_pal.grid_bg);
                    for cc in frozen_cols.iter().copied().chain(std::iter::once(if is_split { frozen_cols.last().map_or(0, |&c| c + 1) } else { fx })) {
                        let vx = super::headers::snap_hairline(view.x.frozen(cc), ppp);
                        p2.line_segment([egui::pos2(vx, body_y), egui::pos2(vx, origin.y + avail.y)], grid_stroke);
                    }
                    for &gr in body_rows {
                        let y = view.y.body(gr);
                        let h = rows.size(gr);
                        if h >= 1.0 && y + h > body_y {
                            let ly = super::headers::snap_hairline(y.max(body_y), ppp);
                            p2.line_segment([egui::pos2(origin.x + head_w, ly), egui::pos2(body_x, ly)], grid_stroke);
                        }
                    }
                    for &(mr1, mc1, mr2, mc2) in vis_merges.iter() {
                        if merge_in_left(mc1, mc2) && mr2 >= first_row {
                            let mx = view.x.frozen(mc1);
                            let my = view.y.body(mr1);
                            let mw = cols.pos(mc2 + 1) - cols.pos(mc1);
                            let mh = rows.pos(mr2 + 1) - rows.pos(mr1);
                            if mw >= 1.0 && mh >= 1.0 {
                                p2.rect_filled(Rect::from_min_size(egui::pos2(mx, my), Vec2::new(mw, mh)), 0.0, grid_pal.grid_bg);
                            }
                        }
                    }
                    for &(mr1, mc1, mr2, mc2) in vis_merges.iter() {
                        if merge_in_left(mc1, mc2) && mr2 >= first_row && (mr1 < first_row || (is_split && mc1 < first_split_col) || rows.size(mr1) == 0.0 || cols.size(mc1) == 0.0) {
                            let mx = view.x.frozen(mc1);
                            let my = view.y.body(mr1);
                            let mw = (cols.pos(mc2 + 1) - cols.pos(mc1)).max(cols.size(mc1));
                            let mh = (rows.pos(mr2 + 1) - rows.pos(mr1)).max(rows.size(mr1));
                            if mw >= 1.0 && mh >= 1.0 && my + mh > body_y {
                                let rect = Rect::from_min_size(egui::pos2(mx, my), Vec2::new(mw, mh));
                                let note = has_notes.then(|| self.wb.sheet(si).notes.get(&sheetcore::model::CellRef::new(mr1, mc1))).flatten();
                                self.paint_cell(&p2, rect, mr1, mc1, note, cf_map.get(&(mr1, mc1)), true, dump);
                            }
                        }
                    }
                    for &rr in body_rows {
                        let y = view.y.body(rr);
                        let h = rows.size(rr);
                        if h >= 1.0 && y + h > body_y {
                            for &cc in frozen_cols {
                                let mut rect = Rect::from_min_size(egui::pos2(view.x.frozen(cc), y), Vec2::new(cols.size(cc), h));
                                if let Some((mr1, mc1, mr2, mc2)) = self.caches.cf_inputs.merges.at(rr, cc) {
                                    if (rr, cc) != (mr1, mc1) { continue; }
                                    rect.set_width((cols.pos(mc2 + 1) - cols.pos(mc1)).max(rect.width()));
                                    rect.set_height((rows.pos(mr2 + 1) - rows.pos(mr1)).max(rect.height()));
                                }
                                let note = has_notes.then(|| self.wb.sheet(si).notes.get(&sheetcore::model::CellRef::new(rr, cc))).flatten();
                                self.paint_cell(&p2, rect, rr, cc, note, cf_map.get(&(rr, cc)), true, dump);
                            }
                        }
                    }
                }
                if fy > 0 && clip_top.width() > 0.0 && clip_top.height() > 0.0 {
                    let p2 = painter.with_clip_rect(clip_top);
                    p2.rect_filled(clip_top, 0.0, grid_pal.grid_bg);
                    for rr in frozen_rows.iter().copied().chain(std::iter::once(if is_split { frozen_rows.last().map_or(0, |&r| r + 1) } else { fy })) {
                        let hy = super::headers::snap_hairline(view.y.frozen(rr), ppp);
                        p2.line_segment([egui::pos2(body_x, hy), egui::pos2(origin.x + avail.x, hy)], grid_stroke);
                    }
                    for &gc in body_cols {
                        let x = view.x.body(gc);
                        let w = cols.size(gc);
                        if w >= 1.0 && x + w > body_x {
                            let lx = super::headers::snap_hairline(x.max(body_x), ppp);
                            p2.line_segment([egui::pos2(lx, origin.y + hh), egui::pos2(lx, body_y)], grid_stroke);
                        }
                    }
                    for &(mr1, mc1, mr2, mc2) in vis_merges.iter() {
                        if merge_in_top(mr1, mr2) && mc2 >= first_col {
                            let mx = view.x.body(mc1);
                            let my = view.y.frozen(mr1);
                            let mw = cols.pos(mc2 + 1) - cols.pos(mc1);
                            let mh = rows.pos(mr2 + 1) - rows.pos(mr1);
                            if mw >= 1.0 && mh >= 1.0 {
                                p2.rect_filled(Rect::from_min_size(egui::pos2(mx, my), Vec2::new(mw, mh)), 0.0, grid_pal.grid_bg);
                            }
                        }
                    }
                    for &(mr1, mc1, mr2, mc2) in vis_merges.iter() {
                        if merge_in_top(mr1, mr2) && mc2 >= first_col && (mc1 < first_col || (is_split && mr1 < first_split_row) || rows.size(mr1) == 0.0 || cols.size(mc1) == 0.0) {
                            let mx = view.x.body(mc1);
                            let my = view.y.frozen(mr1);
                            let mw = (cols.pos(mc2 + 1) - cols.pos(mc1)).max(cols.size(mc1));
                            let mh = (rows.pos(mr2 + 1) - rows.pos(mr1)).max(rows.size(mr1));
                            if mw >= 1.0 && mh >= 1.0 && mx + mw > body_x {
                                let rect = Rect::from_min_size(egui::pos2(mx, my), Vec2::new(mw, mh));
                                let note = has_notes.then(|| self.wb.sheet(si).notes.get(&sheetcore::model::CellRef::new(mr1, mc1))).flatten();
                                self.paint_cell(&p2, rect, mr1, mc1, note, cf_map.get(&(mr1, mc1)), true, dump);
                            }
                        }
                    }
                    for &cc in body_cols {
                        let x = view.x.body(cc);
                        let w = cols.size(cc);
                        if w >= 1.0 && x + w > body_x {
                            for &rr in frozen_rows {
                                let mut rect = Rect::from_min_size(egui::pos2(x, view.y.frozen(rr)), Vec2::new(w, rows.size(rr)));
                                if let Some((mr1, mc1, mr2, mc2)) = self.caches.cf_inputs.merges.at(rr, cc) {
                                    if (rr, cc) != (mr1, mc1) { continue; }
                                    rect.set_width((cols.pos(mc2 + 1) - cols.pos(mc1)).max(w));
                                    rect.set_height((rows.pos(mr2 + 1) - rows.pos(mr1)).max(rect.height()));
                                }
                                let note = has_notes.then(|| self.wb.sheet(si).notes.get(&sheetcore::model::CellRef::new(rr, cc))).flatten();
                                self.paint_cell(&p2, rect, rr, cc, note, cf_map.get(&(rr, cc)), true, dump);
                            }
                        }
                    }
                }
                if fx > 0 && fy > 0 && clip_corner.width() > 0.0 && clip_corner.height() > 0.0 {
                    let p3 = painter.with_clip_rect(clip_corner);
                    let p3_spill = painter.with_clip_rect(clip_corner_spill);
                    p3.rect_filled(clip_corner, 0.0, grid_pal.grid_bg);
                    for rr in frozen_rows.iter().copied().chain(std::iter::once(if is_split { frozen_rows.last().map_or(0, |&r| r + 1) } else { fy })) {
                        let hy = super::headers::snap_hairline(view.y.frozen(rr), ppp);
                        p3.line_segment([egui::pos2(origin.x + head_w, hy), egui::pos2(body_x, hy)], grid_stroke);
                    }
                    for cc in frozen_cols.iter().copied().chain(std::iter::once(if is_split { frozen_cols.last().map_or(0, |&c| c + 1) } else { fx })) {
                        let vx = super::headers::snap_hairline(view.x.frozen(cc), ppp);
                        p3.line_segment([egui::pos2(vx, origin.y + hh), egui::pos2(vx, body_y)], grid_stroke);
                    }
                    for &(mr1, mc1, mr2, mc2) in vis_merges.iter() {
                        if merge_in_top(mr1, mr2) && merge_in_left(mc1, mc2) {
                            let mx = view.x.frozen(mc1);
                            let my = view.y.frozen(mr1);
                            let mw = cols.pos(mc2 + 1) - cols.pos(mc1);
                            let mh = rows.pos(mr2 + 1) - rows.pos(mr1);
                            if mw >= 1.0 && mh >= 1.0 {
                                let rect = Rect::from_min_size(egui::pos2(mx, my), Vec2::new(mw, mh));
                                p3.rect_filled(rect, 0.0, grid_pal.grid_bg);
                                if (is_split && (mr1 < first_split_row || mc1 < first_split_col)) || rows.size(mr1) == 0.0 || cols.size(mc1) == 0.0 {
                                    let note = self.wb.sheet(si).notes.get(&sheetcore::model::CellRef::new(mr1, mc1));
                                    let target = if is_split || mc2 >= fx { &p3 } else { &p3_spill };
                                    self.paint_cell(target, rect, mr1, mc1, note, cf_map.get(&(mr1, mc1)), true, dump);
                                }
                            }
                        }
                    }
                    for &rr in frozen_rows {
                        for &cc in frozen_cols {
                            let mut rect = Rect::from_min_size(egui::pos2(view.x.frozen(cc), view.y.frozen(rr)), Vec2::new(cols.size(cc), rows.size(rr)));
                            let mut spans_right_freeze = is_split;
                            if let Some((mr1, mc1, mr2, mc2)) = self.caches.cf_inputs.merges.at(rr, cc) {
                                if (rr, cc) != (mr1, mc1) { continue; }
                                spans_right_freeze = is_split || mc2 >= fx;
                                rect.set_width((cols.pos(mc2 + 1) - cols.pos(mc1)).max(rect.width()));
                                rect.set_height((rows.pos(mr2 + 1) - rows.pos(mr1)).max(rect.height()));
                            }
                            let note = has_notes.then(|| self.wb.sheet(si).notes.get(&sheetcore::model::CellRef::new(rr, cc))).flatten();
                            let target_painter = if spans_right_freeze { &p3 } else { &p3_spill };
                            self.paint_cell(target_painter, rect, rr, cc, note, cf_map.get(&(rr, cc)), true, dump);
                        }
                    }
                }
                // The diagnostic paint path bypasses the retained batches below.
                let mut draw_headers = |clip: Rect, visible_rows: &[u32], visible_cols: &[u32],
                                        frozen_y: bool, frozen_x: bool| {
                    if clip.width() <= 0.0 || clip.height() <= 0.0 { return; }
                    let pane = painter.with_clip_rect(clip);
                    for &range in &filter_headers.ranges {
                        let r = range.0;
                        if !visible_rows.contains(&r) { continue; }
                        let y = if frozen_y { view.y.frozen(r) } else { view.y.body(r) };
                        for &c in visible_cols {
                            if !(range.1..=range.3).contains(&c) { continue; }
                            let x = if frozen_x { view.x.frozen(c) } else { view.x.body(c) };
                            let mut rect = Rect::from_min_size(egui::pos2(x, y), Vec2::new(cols.size(c), rows.size(r)));
                            if let Some((r1, c1, r2, c2)) = self.caches.cf_inputs.merges.at(r, c)
                                && !Self::filter_splits_horiz_merge(c1, c2, Some(range))
                            {
                                if c != c1 { continue; }
                                rect.set_width(cols.pos(c2 + 1) - cols.pos(c1));
                                if r == r1 { rect.set_height(rows.pos(r2 + 1) - rows.pos(r1)); }
                            }
                            Self::draw_filter_funnel_pal(&pane, rect, filter_headers.is_active(r, c), grid_pal);
                            dump.push(format!("filter-arrow ({},{})", r, c));
                        }
                    }
                };
                draw_headers(clip_left, body_rows, frozen_cols, false, true);
                draw_headers(clip_top, frozen_rows, body_cols, true, false);
                draw_headers(clip_corner, frozen_rows, frozen_cols, true, true);
            } else {
                // 冻结区 / 独立滚动拆分窗格（左、上、左上角）使用同一个保留式缓存与象限边框去重网格构建
                let base_clip = painter.clip_rect();
                let clip_left = Rect::from_min_max(egui::pos2(origin.x + head_w, body_y), egui::pos2(body_x, origin.y + avail.y)).intersect(base_clip);
                let clip_top = Rect::from_min_max(egui::pos2(body_x, origin.y + hh), egui::pos2(origin.x + avail.x, body_y)).intersect(base_clip);
                let clip_corner = Rect::from_min_max(egui::pos2(origin.x + head_w, origin.y + hh), egui::pos2(body_x, body_y)).intersect(base_clip);
                let clip_corner_spill = if !is_split && off_x <= 0.5 {
                    Rect::from_min_max(egui::pos2(origin.x + head_w, origin.y + hh), egui::pos2(origin.x + avail.x, body_y)).intersect(base_clip)
                } else {
                    clip_corner
                };
                let merge_in_left = |mc1: u32, mc2: u32| (!is_split && mc1 < fx) || (is_split && mc2 >= first_split_col && view.x.frozen(mc1) < body_x);
                let merge_in_top = |mr1: u32, mr2: u32| (!is_split && mr1 < fy) || (is_split && mr2 >= first_split_row && view.y.frozen(mr1) < body_y);
                let mut frozen_rec = grid_render_cache::BatchRecorder {
                    primary: None,
                    batches: {
                        let mut b = std::mem::take(&mut self.caches.cf_inputs.grid.viewport.frozen_batches);
                        b.clear();
                        b
                    },
                    overlays: Vec::new(),
                };
                let mut f_sparks = Vec::new();
                let mut f_icons = Vec::new();
                let mut scratch = std::mem::take(&mut self.caches.cf_inputs.grid.scratch);
                {
                    let rc = CellRenderCtx {
                        wb: &self.wb,
                        sheet_idx: si,
                        layout_zoom: self.doc.view.zoom.clamp(0.1, 4.0),
                        font_zoom,
                        paint_scale: self.interaction.paint_scale,
                        show_formulas: self.doc.view.show_formulas,
                        text_spill: self.app.text_spill,
                        tabular_nums: self.app.prefs.tabular_nums,
                        ec_bg: self.app.ec.background,
                        ec_color: Color32::from_rgb(self.app.ec.color[0], self.app.ec.color[1], self.app.ec.color[2]),
                        error_marks: &self.caches.error_marks,
                        net_site,
                        locks: &self.doc.collab.locks,
                        has_notes,
                        has_spanned_links: self.has_spanned_hyperlinks(),
                        cf_map: &cf_map,
                        grid_pal,
                        painter: &painter,
                        live_preview,
                        preview_rects,
                        preview_table_rect,
                    };
                    if fx > 0 && clip_left.width() > 0.0 && clip_left.height() > 0.0 {
                        let mut bg_mesh = egui::Mesh::default();
                        bg_mesh.add_colored_rect(clip_left, grid_pal.grid_bg);
                        if self.doc.view.show_gridlines {
                            for cc in frozen_cols.iter().copied().chain(std::iter::once(if is_split { frozen_cols.last().map_or(0, |&c| c + 1) } else { fx })) {
                                let vx = view.x.frozen(cc);
                                lines.vertical(&mut bg_mesh, vx, body_y, origin.y + avail.y, grid_line);
                            }
                            for &gr in body_rows {
                                let y = view.y.body(gr);
                                let h = rows.size(gr);
                                if h >= 1.0 && y + h > body_y {
                                    let ly = y.max(body_y);
                                    lines.horizontal(&mut bg_mesh, origin.x + head_w, body_x, ly, grid_line);
                                }
                            }
                        }
                        for &(mr1, mc1, mr2, mc2) in vis_merges.iter() {
                            if merge_in_left(mc1, mc2) && mr2 >= first_row {
                                let mx = view.x.frozen(mc1);
                                let my = view.y.body(mr1);
                                let mw = cols.pos(mc2 + 1) - cols.pos(mc1);
                                let mh = rows.pos(mr2 + 1) - rows.pos(mr1);
                                if mw >= 1.0 && mh >= 1.0 {
                                    bg_mesh.add_colored_rect(Rect::from_min_size(egui::pos2(mx, my), Vec2::new(mw, mh)), grid_pal.grid_bg);
                                }
                            }
                        }
                        frozen_rec.push(clip_left, egui::Shape::mesh(bg_mesh));
                        let mut fills = egui::Mesh::default();
                        let texts = &mut scratch.text_rec;
                        let bds = &mut scratch.border_builder;
                        for &(mr1, mc1, mr2, mc2) in vis_merges.iter() {
                            if merge_in_left(mc1, mc2) && mr2 >= first_row && (mr1 < first_row || (is_split && mc1 < first_split_col) || rows.size(mr1) == 0.0 || cols.size(mc1) == 0.0) {
                                let mx = view.x.frozen(mc1);
                                let my = view.y.body(mr1);
                                let mw = (cols.pos(mc2 + 1) - cols.pos(mc1)).max(cols.size(mc1));
                                let mh = (rows.pos(mr2 + 1) - rows.pos(mr1)).max(rows.size(mr1));
                                if mw >= 1.0 && mh >= 1.0 && my + mh > body_y {
                                    let rect = Rect::from_min_size(egui::pos2(mx, my), Vec2::new(mw, mh));
                                    Self::record_quadrant_cell(&rc, &mut self.caches.cf_inputs, clip_left, clip_left, rect, mr1, mc1, &mut fills, texts, bds, &mut f_sparks, &mut f_icons);
                                    let filter_range = filter_headers.in_merge(mr1, mc1, mr2);
                                    if ((is_split && mc1 < first_split_col) || cols.size(mc1) == 0.0)
                                        && !Self::filter_splits_horiz_merge(mc1, mc2, filter_range)
                                        && let Some((fr1, fc1, _, fc2)) = filter_range
                                        && (mr1..=mr2).contains(&fr1)
                                        && (fc1..=fc2).contains(&mc1)
                                    {
                                        let arrow_rect = if mr1 < fr1 {
                                            Rect::from_min_size(egui::pos2(mx, view.y.body(fr1)), Vec2::new(mw, rows.size(fr1)))
                                        } else {
                                            rect
                                        };
                                        Self::record_filter_funnel_pal(texts, clip_left, arrow_rect, filter_headers.is_active(fr1, mc1), grid_pal);
                                    }
                                }
                            }
                        }
                        for &rr in body_rows {
                            let y = view.y.body(rr);
                            let h = rows.size(rr);
                            if h >= 1.0 && y + h > body_y {
                                for &cc in frozen_cols {
                                    let cell_rect = Rect::from_min_size(egui::pos2(view.x.frozen(cc), y), Vec2::new(cols.size(cc), h));
                                    let mut rect = cell_rect;
                                    let filter_range = filter_headers.at(rr, cc);
                                    let mut split_horiz = false;
                                    if let Some((mr1, mc1, mr2, mc2)) = self.caches.cf_inputs.merges.at(rr, cc) {
                                        split_horiz = Self::filter_splits_horiz_merge(mc1, mc2, filter_range);
                                        if (rr, cc) != (mr1, mc1) {
                                            Self::record_merged_slave_borders(&rc, cell_rect, rr, cc, (mr1, mc1, mr2, mc2), bds);
                                            if (cc == mc1 || split_horiz)
                                                && let Some((fr1, fc1, _, fc2)) = filter_range
                                                && rr == fr1
                                                && (fc1..=fc2).contains(&cc)
                                            {
                                                let arrow_rect = if split_horiz {
                                                    cell_rect
                                                } else {
                                                    let mw = (cols.pos(mc2 + 1) - cols.pos(mc1)).max(rect.width());
                                                    Rect::from_min_size(egui::pos2(view.x.frozen(cc), y), Vec2::new(mw, h))
                                                };
                                                Self::record_filter_funnel_pal(texts, clip_left, arrow_rect, filter_headers.is_active(rr, cc), grid_pal);
                                            }
                                            continue;
                                        }
                                        rect.set_width((cols.pos(mc2 + 1) - cols.pos(mc1)).max(rect.width()));
                                        rect.set_height((rows.pos(mr2 + 1) - rows.pos(mr1)).max(rect.height()));
                                    }
                                    Self::record_quadrant_cell(&rc, &mut self.caches.cf_inputs, clip_left, clip_left, rect, rr, cc, &mut fills, texts, bds, &mut f_sparks, &mut f_icons);
                                    if let Some((fr1, fc1, _, fc2)) = filter_range {
                                        if rr == fr1 && cc >= fc1 && cc <= fc2 {
                                            Self::record_filter_funnel_pal(texts, clip_left, if split_horiz { cell_rect } else { rect }, filter_headers.is_active(rr, cc), grid_pal);
                                        }
                                    }
                                }
                            }
                        }
                        if !fills.is_empty() { frozen_rec.push(clip_left, egui::Shape::mesh(fills)); }
                        texts.flush_preserving_capacity(&mut frozen_rec);
                        if let Some(bm) = bds.finish_and_clear_with_palette(grid_pal) { frozen_rec.push(clip_left, egui::Shape::Mesh(bm)); }
                    }
                    if fy > 0 && clip_top.width() > 0.0 && clip_top.height() > 0.0 {
                        let mut bg_mesh = egui::Mesh::default();
                        bg_mesh.add_colored_rect(clip_top, grid_pal.grid_bg);
                        if self.doc.view.show_gridlines {
                            for rr in frozen_rows.iter().copied().chain(std::iter::once(if is_split { frozen_rows.last().map_or(0, |&r| r + 1) } else { fy })) {
                                let hy = view.y.frozen(rr);
                                lines.horizontal(&mut bg_mesh, body_x, origin.x + avail.x, hy, grid_line);
                            }
                            for &gc in body_cols {
                                let x = view.x.body(gc);
                                let w = cols.size(gc);
                                if w >= 1.0 && x + w > body_x {
                                    let lx = x.max(body_x);
                                    lines.vertical(&mut bg_mesh, lx, origin.y + hh, body_y, grid_line);
                                }
                            }
                        }
                        for &(mr1, mc1, mr2, mc2) in vis_merges.iter() {
                            if merge_in_top(mr1, mr2) && mc2 >= first_col {
                                let mx = view.x.body(mc1);
                                let my = view.y.frozen(mr1);
                                let mw = cols.pos(mc2 + 1) - cols.pos(mc1);
                                let mh = rows.pos(mr2 + 1) - rows.pos(mr1);
                                if mw >= 1.0 && mh >= 1.0 {
                                    bg_mesh.add_colored_rect(Rect::from_min_size(egui::pos2(mx, my), Vec2::new(mw, mh)), grid_pal.grid_bg);
                                }
                            }
                        }
                        frozen_rec.push(clip_top, egui::Shape::mesh(bg_mesh));
                        let mut fills = egui::Mesh::default();
                        let texts = &mut scratch.text_rec;
                        let bds = &mut scratch.border_builder;
                        for &(mr1, mc1, mr2, mc2) in vis_merges.iter() {
                            if merge_in_top(mr1, mr2) && mc2 >= first_col && (mc1 < first_col || (is_split && mr1 < first_split_row) || rows.size(mr1) == 0.0 || cols.size(mc1) == 0.0) {
                                let mx = view.x.body(mc1);
                                let my = view.y.frozen(mr1);
                                let mw = (cols.pos(mc2 + 1) - cols.pos(mc1)).max(cols.size(mc1));
                                let mh = (rows.pos(mr2 + 1) - rows.pos(mr1)).max(rows.size(mr1));
                                if mw >= 1.0 && mh >= 1.0 && mx + mw > body_x {
                                    let rect = Rect::from_min_size(egui::pos2(mx, my), Vec2::new(mw, mh));
                                    Self::record_quadrant_cell(&rc, &mut self.caches.cf_inputs, clip_top, clip_top, rect, mr1, mc1, &mut fills, texts, bds, &mut f_sparks, &mut f_icons);
                                    let filter_range = filter_headers.in_merge(mr1, mc1, mr2);
                                    if (mc1 < first_col || cols.size(mc1) == 0.0)
                                        && !Self::filter_splits_horiz_merge(mc1, mc2, filter_range)
                                        && let Some((fr1, fc1, _, fc2)) = filter_range
                                        && (mr1..=mr2).contains(&fr1)
                                        && (fc1..=fc2).contains(&mc1)
                                    {
                                        let arrow_rect = if mr1 < fr1 {
                                            Rect::from_min_size(egui::pos2(mx, view.y.frozen(fr1)), Vec2::new(mw, rows.size(fr1)))
                                        } else {
                                            rect
                                        };
                                        Self::record_filter_funnel_pal(texts, clip_top, arrow_rect, filter_headers.is_active(fr1, mc1), grid_pal);
                                    }
                                }
                            }
                        }
                        for &cc in body_cols {
                            let x = view.x.body(cc);
                            let w = cols.size(cc);
                            if w >= 1.0 && x + w > body_x {
                                for &rr in frozen_rows {
                                    let cell_rect = Rect::from_min_size(egui::pos2(x, view.y.frozen(rr)), Vec2::new(w, rows.size(rr)));
                                    let mut rect = cell_rect;
                                    let filter_range = filter_headers.at(rr, cc);
                                    let mut split_horiz = false;
                                    if let Some((mr1, mc1, mr2, mc2)) = self.caches.cf_inputs.merges.at(rr, cc) {
                                        split_horiz = Self::filter_splits_horiz_merge(mc1, mc2, filter_range);
                                        if (rr, cc) != (mr1, mc1) {
                                            Self::record_merged_slave_borders(&rc, cell_rect, rr, cc, (mr1, mc1, mr2, mc2), bds);
                                            if (cc == mc1 || split_horiz)
                                                && let Some((fr1, fc1, _, fc2)) = filter_range
                                                && rr == fr1
                                                && (fc1..=fc2).contains(&cc)
                                            {
                                                let arrow_rect = if split_horiz {
                                                    cell_rect
                                                } else {
                                                    let mw = (cols.pos(mc2 + 1) - cols.pos(mc1)).max(w);
                                                    Rect::from_min_size(egui::pos2(x, view.y.frozen(rr)), Vec2::new(mw, rows.size(rr)))
                                                };
                                                Self::record_filter_funnel_pal(texts, clip_top, arrow_rect, filter_headers.is_active(rr, cc), grid_pal);
                                            }
                                            continue;
                                        }
                                        rect.set_width((cols.pos(mc2 + 1) - cols.pos(mc1)).max(w));
                                        rect.set_height((rows.pos(mr2 + 1) - rows.pos(mr1)).max(rect.height()));
                                    }
                                    Self::record_quadrant_cell(&rc, &mut self.caches.cf_inputs, clip_top, clip_top, rect, rr, cc, &mut fills, texts, bds, &mut f_sparks, &mut f_icons);
                                    if let Some((fr1, fc1, _, fc2)) = filter_range {
                                        if rr == fr1 && cc >= fc1 && cc <= fc2 {
                                            Self::record_filter_funnel_pal(texts, clip_top, if split_horiz { cell_rect } else { rect }, filter_headers.is_active(rr, cc), grid_pal);
                                        }
                                    }
                                }
                            }
                        }
                        if !fills.is_empty() { frozen_rec.push(clip_top, egui::Shape::mesh(fills)); }
                        texts.flush_preserving_capacity(&mut frozen_rec);
                        if let Some(bm) = bds.finish_and_clear_with_palette(grid_pal) { frozen_rec.push(clip_top, egui::Shape::Mesh(bm)); }
                    }
                    if fx > 0 && fy > 0 && clip_corner.width() > 0.0 && clip_corner.height() > 0.0 {
                        let mut bg_mesh = egui::Mesh::default();
                        bg_mesh.add_colored_rect(clip_corner, grid_pal.grid_bg);
                        if self.doc.view.show_gridlines {
                            for rr in frozen_rows.iter().copied().chain(std::iter::once(if is_split { frozen_rows.last().map_or(0, |&r| r + 1) } else { fy })) {
                                let hy = view.y.frozen(rr);
                                lines.horizontal(&mut bg_mesh, origin.x + head_w, body_x, hy, grid_line);
                            }
                            for cc in frozen_cols.iter().copied().chain(std::iter::once(if is_split { frozen_cols.last().map_or(0, |&c| c + 1) } else { fx })) {
                                let vx = view.x.frozen(cc);
                                lines.vertical(&mut bg_mesh, vx, origin.y + hh, body_y, grid_line);
                            }
                        }
                        frozen_rec.push(clip_corner, egui::Shape::mesh(bg_mesh));
                        let mut fills = egui::Mesh::default();
                        let texts = &mut scratch.text_rec;
                        let bds = &mut scratch.border_builder;
                        for &(mr1, mc1, mr2, mc2) in vis_merges.iter() {
                            if merge_in_top(mr1, mr2) && merge_in_left(mc1, mc2) {
                                let mx = view.x.frozen(mc1);
                                let my = view.y.frozen(mr1);
                                let mw = cols.pos(mc2 + 1) - cols.pos(mc1);
                                let mh = rows.pos(mr2 + 1) - rows.pos(mr1);
                                if mw >= 1.0 && mh >= 1.0 {
                                    let rect = Rect::from_min_size(egui::pos2(mx, my), Vec2::new(mw, mh));
                                    frozen_rec.push(clip_corner, egui::Shape::rect_filled(rect, 0.0, grid_pal.grid_bg));
                                    if (is_split && (mr1 < first_split_row || mc1 < first_split_col)) || rows.size(mr1) == 0.0 || cols.size(mc1) == 0.0 {
                                        let qclip = if is_split || mc2 >= fx { clip_corner } else { clip_corner_spill };
                                        Self::record_quadrant_cell(&rc, &mut self.caches.cf_inputs, qclip, qclip, rect, mr1, mc1, &mut fills, texts, bds, &mut f_sparks, &mut f_icons);
                                        let filter_range = filter_headers.in_merge(mr1, mc1, mr2);
                                        if ((is_split && mc1 < first_split_col) || cols.size(mc1) == 0.0)
                                            && !Self::filter_splits_horiz_merge(mc1, mc2, filter_range)
                                            && let Some((fr1, fc1, _, fc2)) = filter_range
                                            && (mr1..=mr2).contains(&fr1)
                                            && (fc1..=fc2).contains(&mc1)
                                        {
                                            let arrow_rect = if mr1 < fr1 {
                                                Rect::from_min_size(egui::pos2(mx, view.y.frozen(fr1)), Vec2::new(mw, rows.size(fr1)))
                                            } else {
                                                rect
                                            };
                                            Self::record_filter_funnel_pal(texts, clip_corner, arrow_rect, filter_headers.is_active(fr1, mc1), grid_pal);
                                        }
                                    }
                                }
                            }
                        }
                        for &rr in frozen_rows {
                            for &cc in frozen_cols {
                                let cell_rect = Rect::from_min_size(egui::pos2(view.x.frozen(cc), view.y.frozen(rr)), Vec2::new(cols.size(cc), rows.size(rr)));
                                let mut rect = cell_rect;
                                let mut spans_right_freeze = is_split;
                                let filter_range = filter_headers.at(rr, cc);
                                let mut split_horiz = false;
                                if let Some((mr1, mc1, mr2, mc2)) = self.caches.cf_inputs.merges.at(rr, cc) {
                                    split_horiz = Self::filter_splits_horiz_merge(mc1, mc2, filter_range);
                                    if (rr, cc) != (mr1, mc1) {
                                        Self::record_merged_slave_borders(&rc, cell_rect, rr, cc, (mr1, mc1, mr2, mc2), bds);
                                        if (cc == mc1 || split_horiz)
                                            && let Some((fr1, fc1, _, fc2)) = filter_range
                                            && rr == fr1
                                            && (fc1..=fc2).contains(&cc)
                                        {
                                            let arrow_rect = if split_horiz {
                                                cell_rect
                                            } else {
                                                let mw = (cols.pos(mc2 + 1) - cols.pos(mc1)).max(rect.width());
                                                Rect::from_min_size(egui::pos2(view.x.frozen(cc), view.y.frozen(rr)), Vec2::new(mw, rows.size(rr)))
                                            };
                                            Self::record_filter_funnel_pal(texts, clip_corner, arrow_rect, filter_headers.is_active(rr, cc), grid_pal);
                                        }
                                        continue;
                                    }
                                    spans_right_freeze = is_split || mc2 >= fx;
                                    rect.set_width((cols.pos(mc2 + 1) - cols.pos(mc1)).max(rect.width()));
                                    rect.set_height((rows.pos(mr2 + 1) - rows.pos(mr1)).max(rect.height()));
                                }
                                let qclip = if spans_right_freeze { clip_corner } else { clip_corner_spill };
                                Self::record_quadrant_cell(&rc, &mut self.caches.cf_inputs, qclip, qclip, rect, rr, cc, &mut fills, texts, bds, &mut f_sparks, &mut f_icons);
                                if let Some((fr1, fc1, _, fc2)) = filter_range {
                                    if rr == fr1 && cc >= fc1 && cc <= fc2 {
                                        Self::record_filter_funnel_pal(texts, clip_corner, if split_horiz { cell_rect } else { rect }, filter_headers.is_active(rr, cc), grid_pal);
                                    }
                                }
                            }
                        }
                        if !fills.is_empty() { frozen_rec.push(clip_corner, egui::Shape::mesh(fills)); }
                        texts.flush_preserving_capacity(&mut frozen_rec);
                        if let Some(bm) = bds.finish_and_clear_with_palette(grid_pal) { frozen_rec.push(clip_corner, egui::Shape::Mesh(bm)); }
                    }
                }
                self.caches.cf_inputs.grid.scratch = scratch;
                frozen_rec.replay_into(&painter);
                self.caches.cf_inputs.grid.viewport.frozen_batches = frozen_rec.batches;
                self.caches.cf_inputs.grid.viewport.extra_sparks.extend(f_sparks);
                self.caches.cf_inputs.grid.viewport.extra_icons.extend(f_icons);
            }
            // 冻结线 vs 拆分窗格双实线（拆分窗格可拖动 / 双击取消）
            if is_split {
                let canvas_pal = grid_pal.canvas_ui_palette();
                let bar_fill = grid_pal.header_bg;
                let bar_edge = if grid_pal.theme == theme::AppTheme::HighContrast {
                    grid_pal.card_border
                } else {
                    canvas_pal.text_muted
                };
                if fx > 0 {
                    let bx = (body_x - 2.5).round();
                    let vbar = Rect::from_min_max(egui::pos2(bx, origin.y + hh), egui::pos2(bx + 5.0, origin.y + avail.y));
                    let mut v_hov = false;
                    if !readonly {
                        let sr = ui.interact(vbar.expand2(Vec2::new(3.0, 0.0)), egui::Id::new("split_bar_v"), Sense::click_and_drag());
                        v_hov = sr.hovered() || sr.dragged();
                        if v_hov {
                            ctx.set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
                        }
                        if sr.dragged() {
                            if let Some(p) = sr.interact_pointer_pos() {
                                let new_c = cols.index_at((p.x - (origin.x + head_w)).max(0.0)).clamp(1, 50);
                                if let Some((r0, _)) = self.doc.view.split_panes {
                                    self.doc.view.split_panes = Some((r0, new_c));
                                }
                            }
                        }
                        if sr.double_clicked() {
                            if let Some((r0, _)) = self.doc.view.split_panes {
                                self.doc.view.split_panes = if r0 == 0 { None } else { Some((r0, 0)) };
                            }
                        }
                    }
                    let vt = ui_kit::anim_hover(ctx, egui::Id::new("split_bar_v_hov"), v_hov);
                    let edge_col = ui_kit::lerp_color(bar_edge, canvas_pal.accent, vt);
                    let fill_col = ui_kit::lerp_color(bar_fill, canvas_pal.accent_tint, vt * 0.7);
                    painter.rect_filled(vbar, 0.0, fill_col);
                    let lx = super::headers::snap_hairline(vbar.left(), ppp);
                    let rx = super::headers::snap_hairline(vbar.right(), ppp);
                    painter.line_segment([egui::pos2(lx, vbar.top()), egui::pos2(lx, vbar.bottom())], Stroke::new(lines.pixel, edge_col));
                    painter.line_segment([egui::pos2(rx, vbar.top()), egui::pos2(rx, vbar.bottom())], Stroke::new(lines.pixel, edge_col));
                    if vbar.height() >= 36.0 {
                        let c = vbar.center();
                        let dot_col = ui_kit::lerp_color(canvas_pal.text_weak, canvas_pal.accent, vt);
                        for dy in [-5.0f32, 0.0, 5.0] {
                            painter.circle_filled(egui::pos2(c.x, c.y + dy), 1.1, dot_col);
                        }
                    }
                }
                if fy > 0 {
                    let by = (body_y - 2.5).round();
                    let hbar = Rect::from_min_max(egui::pos2(origin.x + head_w, by), egui::pos2(origin.x + avail.x, by + 5.0));
                    let mut h_hov = false;
                    if !readonly {
                        let sr = ui.interact(hbar.expand2(Vec2::new(0.0, 3.0)), egui::Id::new("split_bar_h"), Sense::click_and_drag());
                        h_hov = sr.hovered() || sr.dragged();
                        if h_hov {
                            ctx.set_cursor_icon(egui::CursorIcon::ResizeVertical);
                        }
                        if sr.dragged() {
                            if let Some(p) = sr.interact_pointer_pos() {
                                let new_r = rows.index_at((p.y - (origin.y + hh)).max(0.0)).clamp(1, 200);
                                if let Some((_, c0)) = self.doc.view.split_panes {
                                    self.doc.view.split_panes = Some((new_r, c0));
                                }
                            }
                        }
                        if sr.double_clicked() {
                            if let Some((_, c0)) = self.doc.view.split_panes {
                                self.doc.view.split_panes = if c0 == 0 { None } else { Some((0, c0)) };
                            }
                        }
                    }
                    let ht = ui_kit::anim_hover(ctx, egui::Id::new("split_bar_h_hov"), h_hov);
                    let edge_col = ui_kit::lerp_color(bar_edge, canvas_pal.accent, ht);
                    let fill_col = ui_kit::lerp_color(bar_fill, canvas_pal.accent_tint, ht * 0.7);
                    painter.rect_filled(hbar, 0.0, fill_col);
                    let ty = super::headers::snap_hairline(hbar.top(), ppp);
                    let by_e = super::headers::snap_hairline(hbar.bottom(), ppp);
                    painter.line_segment([egui::pos2(hbar.left(), ty), egui::pos2(hbar.right(), ty)], Stroke::new(lines.pixel, edge_col));
                    painter.line_segment([egui::pos2(hbar.left(), by_e), egui::pos2(hbar.right(), by_e)], Stroke::new(lines.pixel, edge_col));
                    if hbar.width() >= 36.0 {
                        let c = hbar.center();
                        let dot_col = ui_kit::lerp_color(canvas_pal.text_weak, canvas_pal.accent, ht);
                        for dx in [-5.0f32, 0.0, 5.0] {
                            painter.circle_filled(egui::pos2(c.x + dx, c.y), 1.1, dot_col);
                        }
                    }
                }
            } else {
                let canvas_pal = grid_pal.canvas_ui_palette();
                let edge = if grid_pal.theme == theme::AppTheme::HighContrast {
                    grid_pal.card_border
                } else {
                    canvas_pal.text_muted
                };
                let div_w = if grid_pal.theme == theme::AppTheme::HighContrast {
                    (2.0 / ppp).max(1.5)
                } else {
                    lines.pixel.max(1.0)
                };
                let dark_canvas = grid_pal.is_dark_canvas();
                let shadow_max_a = if grid_pal.theme == theme::AppTheme::HighContrast {
                    0.0_f32
                } else if dark_canvas {
                    64.0_f32
                } else {
                    26.0_f32
                };
                let shadow_rgb = if canvas_pal.theme == theme::AppTheme::EyeCare {
                    (15u8, 32u8, 20u8)
                } else {
                    (0u8, 0u8, 0u8)
                };
                let both_scrolled = fx > 0 && fy > 0 && view.x.scroll > 0.5 && view.y.scroll > 0.5;
                if fx > 0 {
                    if shadow_max_a > 0.0 && view.x.scroll > 0.5 {
                        let t = ((view.x.scroll - 0.5) / 12.0).clamp(0.0, 1.0);
                        let alpha = (shadow_max_a * t).round() as u8;
                        let x0 = body_x;
                        let x1 = (body_x + 4.0).min(origin.x + avail.x);
                        let y0 = origin.y + hh;
                        let y1 = origin.y + avail.y;
                        if alpha > 0 && x1 > x0 && y1 > y0 {
                            let mut sh_mesh = egui::Mesh::default();
                            let uv = egui::epaint::WHITE_UV;
                            let near = Color32::from_rgba_unmultiplied(
                                shadow_rgb.0,
                                shadow_rgb.1,
                                shadow_rgb.2,
                                alpha,
                            );
                            sh_mesh.vertices.extend_from_slice(&[
                                egui::epaint::Vertex { pos: egui::pos2(x0, y0), uv, color: near },
                                egui::epaint::Vertex { pos: egui::pos2(x1, y0), uv, color: Color32::TRANSPARENT },
                                egui::epaint::Vertex { pos: egui::pos2(x1, y1), uv, color: Color32::TRANSPARENT },
                                egui::epaint::Vertex { pos: egui::pos2(x0, y1), uv, color: near },
                            ]);
                            sh_mesh.indices.extend_from_slice(&[0, 1, 2, 0, 2, 3]);
                            painter.add(egui::Shape::mesh(sh_mesh));
                        }
                    }
                    let sx = super::headers::snap_hairline(body_x - lines.pixel * 0.5, ppp);
                    painter.line_segment(
                        [
                            egui::pos2(sx, origin.y + hh),
                            egui::pos2(sx, origin.y + avail.y),
                        ],
                        Stroke::new(div_w, edge),
                    );
                }
                if fy > 0 {
                    if shadow_max_a > 0.0 && view.y.scroll > 0.5 {
                        let t = ((view.y.scroll - 0.5) / 12.0).clamp(0.0, 1.0);
                        let alpha = (shadow_max_a * t).round() as u8;
                        let y0 = body_y;
                        let y1 = (body_y + 4.0).min(origin.y + avail.y);
                        if alpha > 0 && y1 > y0 {
                            let uv = egui::epaint::WHITE_UV;
                            let near = Color32::from_rgba_unmultiplied(
                                shadow_rgb.0,
                                shadow_rgb.1,
                                shadow_rgb.2,
                                alpha,
                            );
                            let emit_h_strip = |sx0: f32, sx1: f32| {
                                if sx1 <= sx0 {
                                    return;
                                }
                                let mut sh_mesh = egui::Mesh::default();
                                sh_mesh.vertices.extend_from_slice(&[
                                    egui::epaint::Vertex { pos: egui::pos2(sx0, y0), uv, color: near },
                                    egui::epaint::Vertex { pos: egui::pos2(sx1, y0), uv, color: near },
                                    egui::epaint::Vertex { pos: egui::pos2(sx1, y1), uv, color: Color32::TRANSPARENT },
                                    egui::epaint::Vertex { pos: egui::pos2(sx0, y1), uv, color: Color32::TRANSPARENT },
                                ]);
                                sh_mesh.indices.extend_from_slice(&[0, 1, 2, 0, 2, 3]);
                                painter.add(egui::Shape::mesh(sh_mesh));
                            };
                            if both_scrolled {
                                // Skip the 4x4 intersection already shaded by the vertical strip to prevent double-blending.
                                emit_h_strip(origin.x + head_w, body_x);
                                emit_h_strip((body_x + 4.0).min(origin.x + avail.x), origin.x + avail.x);
                            } else {
                                emit_h_strip(origin.x + head_w, origin.x + avail.x);
                            }
                        }
                    }
                    let sy = super::headers::snap_hairline(body_y - lines.pixel * 0.5, ppp);
                    painter.line_segment(
                        [
                            egui::pos2(origin.x + head_w, sy),
                            egui::pos2(origin.x + avail.x, sy),
                        ],
                        Stroke::new(div_w, edge),
                    );
                }
            }
            if dumping {
                dump.push(format!("freeze rows={fy} cols={fx} body=({:.0},{:.0})", body_x, body_y));
            }
        }
    }
}
