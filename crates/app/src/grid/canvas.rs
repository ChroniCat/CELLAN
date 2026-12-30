use super::*;

#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct CanvasCacheCounters {
    galley_builds: usize,
    pivot_field_builds: usize,
}

#[cfg(test)]
thread_local! {
    static CANVAS_CACHE_COUNTERS: std::cell::Cell<CanvasCacheCounters> =
        const { std::cell::Cell::new(CanvasCacheCounters { galley_builds: 0, pivot_field_builds: 0 }) };
}

#[cfg(test)]
fn bump_canvas_counter(f: impl FnOnce(&mut CanvasCacheCounters)) {
    CANVAS_CACHE_COUNTERS.with(|c| {
        let mut v = c.get();
        f(&mut v);
        c.set(v);
    });
}

#[cfg(test)]
fn read_canvas_counters() -> CanvasCacheCounters {
    CANVAS_CACHE_COUNTERS.with(|c| c.get())
}

const CANVAS_GALLEY_CACHE_CAP: usize = 64;
const PIVOT_FIELD_NAMES_CACHE_CAP: usize = 16;

#[derive(Clone, Default)]
struct TbDragPreview {
    start_bits: (u32, u32),
    last_input: (u32, u32, bool, bool, bool),
    overrides: std::collections::HashMap<usize, sheetcore::textbox::TextBox>,
    appended: Option<(usize, sheetcore::textbox::TextBox)>,
}

#[derive(Clone, PartialEq)]
struct CanvasGalleyKey {
    text_hash: u64,
    text_len: usize,
    font_size_bits: u32,
    bold: bool,
    italic: bool,
    underline: bool,
    align: u8,
    wrap: bool,
    max_w_q: i32,
    color: Color32,
    fonts_gen: u64,
    ppp_q: u32,
    font_atlas: crate::grid_render_cache::FontAtlasId,
    is_display_shape: bool,
}

struct CanvasGalleyEntry {
    key: CanvasGalleyKey,
    text: String,
    galley: std::sync::Arc<egui::Galley>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct PivotFieldNamesKey {
    sheet_id: u64,
    cell_rev: u64,
    style_rev: u64,
    source: (u32, u32, u32, u32),
}

struct PivotFieldNamesEntry {
    key: PivotFieldNamesKey,
    names: std::sync::Arc<Vec<String>>,
}

thread_local! {
    static CANVAS_GALLEY_CACHE: std::cell::RefCell<Vec<CanvasGalleyEntry>> =
        const { std::cell::RefCell::new(Vec::new()) };
    static PIVOT_FIELD_NAMES_CACHE: std::cell::RefCell<Vec<PivotFieldNamesEntry>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

#[inline]
fn hash_canvas_text(text: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut h);
    h.finish()
}

#[allow(clippy::too_many_arguments)]
fn cached_canvas_galley(
    tpt: &egui::Painter,
    text: &str,
    font: FontId,
    col: Color32,
    bold: bool,
    italic: bool,
    underline: bool,
    align: u8,
    wrap: bool,
    max_w: f32,
    is_display_shape: bool,
) -> std::sync::Arc<egui::Galley> {
    let max_w_q = if max_w.is_finite() {
        (max_w * 4.0).round() as i32
    } else {
        i32::MAX
    };
    let key = CanvasGalleyKey {
        text_hash: hash_canvas_text(text),
        text_len: text.len(),
        font_size_bits: font.size.to_bits(),
        bold,
        italic,
        underline,
        align,
        wrap,
        max_w_q,
        color: col,
        fonts_gen: system_fonts::generation(),
        ppp_q: (tpt.ctx().pixels_per_point() * 100.0).round() as u32,
        font_atlas: crate::grid_render_cache::FontAtlasId::current(tpt.ctx()),
        is_display_shape,
    };
    let hit = CANVAS_GALLEY_CACHE.with(|cell| {
        let mut list = cell.borrow_mut();
        if let Some(pos) = list
            .iter()
            .position(|e| e.key == key && e.text.as_str() == text)
        {
            if pos + 1 != list.len() {
                let entry = list.remove(pos);
                list.push(entry);
            }
            return Some(list.last().unwrap().galley.clone());
        }
        None
    });
    if let Some(galley) = hit {
        return galley;
    }
    #[cfg(test)]
    bump_canvas_counter(|c| c.galley_builds += 1);
    let eff_max_w = if max_w.is_finite() {
        (max_w_q as f32 * 0.25).max(8.0)
    } else {
        f32::INFINITY
    };
    let galley = if is_display_shape {
        tpt.layout(text.to_owned(), font, col, eff_max_w)
    } else {
        let fsz = font.size;
        let mut job = egui::text::LayoutJob::default();
        job.wrap.max_width = eff_max_w;
        job.halign = match align {
            1 => egui::Align::Center,
            2 => egui::Align::Max,
            _ => egui::Align::Min,
        };
        let mut fmt = egui::text::TextFormat::simple(font, col);
        fmt.italics = italic;
        if underline {
            fmt.underline = Stroke::new((fsz * 0.07).max(1.0), col);
        }
        job.append(text, 0.0, fmt);
        tpt.layout_job(job)
    };
    CANVAS_GALLEY_CACHE.with(|cell| {
        let mut list = cell.borrow_mut();
        if list.len() >= CANVAS_GALLEY_CACHE_CAP {
            list.remove(0);
        }
        list.push(CanvasGalleyEntry {
            key,
            text: text.to_owned(),
            galley: galley.clone(),
        });
    });
    galley
}

fn cached_pivot_source_field_names(
    s: &sheetcore::Sheet,
    source: (u32, u32, u32, u32),
) -> std::sync::Arc<Vec<String>> {
    let key = PivotFieldNamesKey {
        sheet_id: s.identity,
        cell_rev: s.cell_revision(),
        style_rev: s.display_style_revision(),
        source,
    };
    let hit = PIVOT_FIELD_NAMES_CACHE.with(|cell| {
        let mut list = cell.borrow_mut();
        if let Some(pos) = list.iter().position(|e| e.key == key) {
            if pos + 1 != list.len() {
                let entry = list.remove(pos);
                list.push(entry);
            }
            return Some(list.last().unwrap().names.clone());
        }
        None
    });
    if let Some(names) = hit {
        return names;
    }
    #[cfg(test)]
    bump_canvas_counter(|c| c.pivot_field_builds += 1);
    let names = std::sync::Arc::new(sheetcore::pivot_engine::source_field_names(s, source));
    PIVOT_FIELD_NAMES_CACHE.with(|cell| {
        let mut list = cell.borrow_mut();
        if list.len() >= PIVOT_FIELD_NAMES_CACHE_CAP {
            list.remove(0);
        }
        list.push(PivotFieldNamesEntry {
            key,
            names: names.clone(),
        });
    });
    names
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum TextboxDragHit {
    Handle { idx: usize, rect: Rect, mode: u8 },
    Body { idx: usize, rect: Rect },
}

fn hit_test_textbox_drag(
    textboxes: &[sheetcore::textbox::TextBox],
    tb_rects: &[(usize, Rect)],
    selected_shape: Option<usize>,
    start_pos: egui::Pos2,
) -> Option<TextboxDragHit> {
    if let Some(sel_i) = selected_shape
        && let Some((_, r)) = tb_rects.iter().find(|(k, _)| *k == sel_i)
        && let Some(tb) = textboxes.get(sel_i)
        && let Some(handle) = crate::shape_geometry::hit_test_handles(*r, tb, start_pos)
    {
        let mode = match handle {
            crate::shape_geometry::ShapeHandle::Resize(m) => m,
            crate::shape_geometry::ShapeHandle::Rotate => 10,
            crate::shape_geometry::ShapeHandle::Adjust(0) => 11,
            crate::shape_geometry::ShapeHandle::Adjust(_) => 12,
            crate::shape_geometry::ShapeHandle::LineHead => 13,
            crate::shape_geometry::ShapeHandle::LineTail => 14,
        };
        return Some(TextboxDragHit::Handle {
            idx: sel_i,
            rect: *r,
            mode,
        });
    }
    tb_rects.iter().rev().find_map(|&(i, r)| {
        textboxes
            .get(i)
            .is_some_and(|tb| crate::shape_geometry::hit_test_shape_body(r, tb, start_pos))
            .then_some(TextboxDragHit::Body { idx: i, rect: r })
    })
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct PictureDragHit {
    idx: usize,
    mode: u8,
    rect: Rect,
    focus_body: bool,
}

fn picture_cull_rect(rect: Rect, rot_deg: f32) -> Rect {
    if rot_deg.abs() <= 0.01 {
        return rect;
    }
    let (sin_a, cos_a) = rot_deg.to_radians().sin_cos();
    let abs_cos = cos_a.abs();
    let abs_sin = sin_a.abs();
    let w = rect.width();
    let h = rect.height();
    Rect::from_center_size(
        rect.center(),
        Vec2::new(w * abs_cos + h * abs_sin, w * abs_sin + h * abs_cos),
    )
}

#[inline]
fn picture_uv_bounds(crop: [f32; 4]) -> (f32, f32, f32, f32) {
    let u0 = crop[0].clamp(0.0, 0.9);
    let v0 = crop[1].clamp(0.0, 0.9);
    let u1 = (1.0 - crop[2]).clamp(u0 + 0.02, 1.0);
    let v1 = (1.0 - crop[3]).clamp(v0 + 0.02, 1.0);
    (u0, v0, u1, v1)
}

pub(crate) fn build_picture_mesh(
    tex_id: egui::TextureId,
    rect: Rect,
    crop: [f32; 4],
    rot_deg: f32,
    flip_h: bool,
    flip_v: bool,
) -> egui::Mesh {
    let (u0, v0, u1, v1) = picture_uv_bounds(crop);
    let (ua, ub) = if flip_h { (u1, u0) } else { (u0, u1) };
    let (va, vb) = if flip_v { (v1, v0) } else { (v0, v1) };
    let (sin_a, cos_a) = if rot_deg.abs() > 0.01 {
        rot_deg.to_radians().sin_cos()
    } else {
        (0.0, 1.0)
    };
    let c = rect.center();
    let rot = |pt: egui::Pos2| -> egui::Pos2 {
        if rot_deg.abs() <= 0.01 {
            return pt;
        }
        let dx = pt.x - c.x;
        let dy = pt.y - c.y;
        egui::pos2(c.x + dx * cos_a - dy * sin_a, c.y + dx * sin_a + dy * cos_a)
    };
    let mut mesh = egui::Mesh::with_texture(tex_id);
    mesh.vertices.push(egui::epaint::Vertex {
        pos: rot(rect.left_top()),
        uv: egui::pos2(ua, va),
        color: Color32::WHITE,
    });
    mesh.vertices.push(egui::epaint::Vertex {
        pos: rot(rect.right_top()),
        uv: egui::pos2(ub, va),
        color: Color32::WHITE,
    });
    mesh.vertices.push(egui::epaint::Vertex {
        pos: rot(rect.right_bottom()),
        uv: egui::pos2(ub, vb),
        color: Color32::WHITE,
    });
    mesh.vertices.push(egui::epaint::Vertex {
        pos: rot(rect.left_bottom()),
        uv: egui::pos2(ua, vb),
        color: Color32::WHITE,
    });
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(0, 2, 3);
    mesh
}

fn hit_test_picture_drag(
    pictures: &[sheetcore::pic::Picture],
    selected_picture: Option<usize>,
    view: &GridViewport,
    pos: egui::Pos2,
) -> Option<PictureDragHit> {
    if let Some(i) = selected_picture
        && let Some(pic) = pictures.get(i)
    {
        let r = view.picture_box(pic);
        if let Some(mode) = chart_handle_at(r, pos) {
            return Some(PictureDragHit {
                idx: i,
                mode,
                rect: r,
                focus_body: false,
            });
        }
    }
    for (i, pic) in pictures.iter().enumerate().rev() {
        let r = view.picture_box(pic);
        if view.picture_contains(pic, pos) {
            return Some(PictureDragHit {
                idx: i,
                mode: 0,
                rect: r,
                focus_body: true,
            });
        }
    }
    None
}

fn paint_arrow_head(pt: &egui::Painter, tip: egui::Pos2, from: egui::Pos2, color: Color32, width: f32) {
    crate::shape_geometry::paint_arrow_end(
        pt,
        tip,
        from,
        sheetcore::textbox::ShapeArrowEnd::Triangle,
        color,
        width,
    );
}

impl SheetApp {
    pub(super) fn draw_grid_textboxes(&mut self, surface: &GridSurface, dumping: bool, dump: &mut Vec<String>) -> Vec<(usize, Rect)> {
        let view = surface.view;
        let resp = surface.response;
        let painter = surface.painter;
        let grid_pal = self.effective_grid_palette();
        let canvas_pal = grid_pal.canvas_ui_palette();
        let dark_canvas = grid_pal.is_dark_canvas();
        // 文本框/矢量形状：画在格子与表格框之上、图表之下（严格裁剪到网格正文区，滚动时绝不溢出列标/行号）
        let grid_body_clip = Rect::from_min_max(
            egui::pos2(view.rect.min.x + view.header.x, view.rect.min.y + view.header.y),
            resp.rect.max,
        )
        .intersect(painter.clip_rect());
        let pt_body = painter.with_clip_rect(grid_body_clip);

        // 连接线（cxnSp）与组合子形状（grpSp）只读渲染（绝不加入 tb_rects，避免误选/拆平写回）
        for (i, ds) in self.wb.sheet(self.sheet_idx).display_shapes.iter().enumerate() {
            let r = view.display_shape_rect(ds);
            if ds.is_connector {
                if !r.expand(ds.line_width_px + 12.0).intersects(grid_body_clip) {
                    continue;
                }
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
                    .unwrap_or(canvas_pal.info_fg);
                let st = Stroke::new(ds.line_width_px * view.object_zoom(), lc);
                pt_body.line_segment([p0, p1], st);
                if ds.head_arrow {
                    paint_arrow_head(&pt_body, p0, p1, lc, st.width);
                }
                if ds.tail_arrow {
                    paint_arrow_head(&pt_body, p1, p0, lc, st.width);
                }
            } else {
                if !r.expand(8.0).intersects(grid_body_clip) {
                    continue;
                }
                let fill_c = ds.fill.map(|f| Color32::from_rgb(f[0], f[1], f[2]));
                let line_s = ds
                    .line
                    .map(|l| Stroke::new(ds.line_width_px * view.object_zoom(), Color32::from_rgb(l[0], l[1], l[2])));
                crate::shape_geometry::paint_display_shape_geometry(
                    &pt_body,
                    r,
                    ds.kind,
                    ds.flip_h,
                    ds.flip_v,
                    fill_c,
                    line_s,
                    canvas_pal.info_fg,
                );
                if !ds.text.is_empty() {
                    let text_clip = r.intersect(grid_body_clip);
                    let tpt = painter.with_clip_rect(text_clip);
                    let fs = (ds.size * 4.0 / 3.0 * view.object_zoom()).max(6.0);
                    let (fam, fsz, _) = if ds.bold {
                        bold_font("", fs)
                    } else {
                        (cell_family(""), fs, false)
                    };
                    let font = FontId::new(fsz, fam);
                    let raw_col = Color32::from_rgb(ds.color[0], ds.color[1], ds.color[2]);
                    let col = if ds.fill.is_none()
                        && dark_canvas
                        && theme::contrast_ratio(raw_col, grid_pal.grid_bg) < 3.0
                    {
                        grid_pal.default_cell_text
                    } else {
                        raw_col
                    };
                    let max_w = (r.width() - 8.0).max(8.0);
                    let galley = cached_canvas_galley(
                        &tpt,
                        &ds.text,
                        font,
                        col,
                        ds.bold,
                        false,
                        false,
                        0,
                        true,
                        max_w,
                        true,
                    );
                    let gx0 = match ds.align {
                        1 => r.center().x - galley.size().x / 2.0,
                        2 => r.right() - 4.0 - galley.size().x,
                        _ => r.left() + 4.0,
                    };
                    tpt.galley(egui::pos2(gx0, r.top() + 3.0), galley, col);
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

        let drag_preview_id = egui::Id::new(("tb_drag_preview", self.doc_uid, self.sheet_idx));
        let active_drag_start = self
            .interaction
            .tb_drag
            .as_ref()
            .filter(|d| d.screen_space)
            .map(|d| (d.start.x.to_bits(), d.start.y.to_bits()));
        let active_preview: Option<TbDragPreview> = if let Some(start_bits) = active_drag_start {
            resp.ctx
                .data(|d| d.get_temp::<TbDragPreview>(drag_preview_id))
                .filter(|p| p.start_bits == start_bits)
        } else {
            if !surface.readonly {
                resp.ctx.data_mut(|d| d.remove_temp::<TbDragPreview>(drag_preview_id));
            }
            None
        };

        let editing_tb_idx = self.interaction.tb_inline_edit.as_ref().map(|(idx, _, _)| *idx);
        let sheet_tbs = &self.wb.sheet(self.sheet_idx).textboxes;
        let extra_drawn = active_preview
            .as_ref()
            .and_then(|p| p.appended.as_ref())
            .filter(|(idx, _)| *idx >= sheet_tbs.len());
        let mut tb_rects: Vec<(usize, Rect)> =
            Vec::with_capacity(sheet_tbs.len() + usize::from(extra_drawn.is_some()));
        for i in 0..(sheet_tbs.len() + usize::from(extra_drawn.is_some())) {
            let tb = if i < sheet_tbs.len() {
                active_preview
                    .as_ref()
                    .and_then(|p| p.overrides.get(&i))
                    .unwrap_or(&sheet_tbs[i])
            } else {
                &extra_drawn.unwrap().1
            };
            let r = view.textbox_rect(tb);
            tb_rects.push((i, r));
            // 外接扩展区裁剪：容许旋转、阴影、外探标注尖端与线条箭头完整显示而不被轴对齐框截断
            let expand_pad = (r.width().hypot(r.height()) * 0.5 + 48.0).max(48.0);
            if !r
                .expand(expand_pad)
                .union(crate::shape_geometry::shape_hit_aabb(r, tb))
                .intersects(grid_body_clip)
            {
                continue;
            }
            crate::shape_geometry::paint_textbox_shape(&pt_body, r, tb, view.object_zoom(), canvas_pal.info_fg);

            let text = tb.shown_text(&self.wb, self.sheet_idx);
            if !text.is_empty() && !tb.kind.is_line_like() && editing_tb_idx != Some(i) {
                let angle = tb.rot_deg.to_radians();
                let rot = egui::emath::Rot2::from_angle(angle);
                let rotate = |p: egui::Pos2| r.center() + rot * (p - r.center());
                let text_clip = Rect::from_points(
                    &[r.left_top(), r.left_bottom(), r.right_top(), r.right_bottom()].map(rotate),
                )
                .intersect(grid_body_clip);
                let tpt = painter.with_clip_rect(text_clip);
                let fs = (tb.size * 4.0 / 3.0 * view.object_zoom()).max(6.0);
                let (fam, fsz, _) = if tb.bold { bold_font("", fs) } else { (cell_family(""), fs, false) };
                let font = FontId::new(fsz, fam);
                let raw_col = Color32::from_rgb(tb.color[0], tb.color[1], tb.color[2]);
                let col = if tb.fill.is_none()
                    && dark_canvas
                    && theme::contrast_ratio(raw_col, grid_pal.grid_bg) < 3.0
                {
                    grid_pal.default_cell_text
                } else {
                    raw_col
                };
                let pad_x = (5.0 * view.object_zoom()).max(3.0);
                let pad_y = (3.0 * view.object_zoom()).max(2.0);
                let max_w = if tb.wrap {
                    (r.width() - pad_x * 2.0).max(8.0)
                } else {
                    f32::INFINITY
                };
                let galley = cached_canvas_galley(
                    &tpt,
                    &text,
                    font,
                    col,
                    tb.bold,
                    tb.italic,
                    tb.underline,
                    tb.align,
                    tb.wrap,
                    max_w,
                    false,
                );
                let gx0 = match tb.align {
                    1 => r.center().x,
                    2 => r.right() - pad_x,
                    _ => r.left() + pad_x,
                };
                let gy0 = match tb.v_align {
                    1 => (r.center().y - galley.size().y * 0.5).max(r.top() + pad_y),
                    2 => (r.bottom() - pad_y - galley.size().y).max(r.top() + pad_y),
                    _ => r.top() + pad_y,
                };
                tpt.add(
                    egui::epaint::TextShape::new(rotate(egui::pos2(gx0, gy0)), galley, col).with_angle(angle),
                );
            }
            if dumping {
                dump.push(format!(
                    "textbox ({i}) rect=({:.0},{:.0},{:.0},{:.0}) 文字={:?} 字号={:.1} 填充={:?} 边框={:?}",
                    r.left(),
                    r.top(),
                    r.width(),
                    r.height(),
                    text,
                    tb.size,
                    tb.fill,
                    tb.line
                ));
            }
        }

        // 智能对齐参考线（拖拽移动期间实时提示与其他形状的左/中/右/顶/中/底对齐）
        if !self.interaction.tb_align_guides.is_empty() {
            let guide_col = if canvas_pal.theme == theme::AppTheme::HighContrast {
                canvas_pal.accent
            } else if dark_canvas {
                Color32::from_rgb(0xF4, 0x72, 0xB6)
            } else {
                Color32::from_rgb(0xE9, 0x1E, 0x63)
            };
            for &(is_vert, coord) in &self.interaction.tb_align_guides {
                let seg = if is_vert {
                    [
                        egui::pos2(coord, grid_body_clip.top()),
                        egui::pos2(coord, grid_body_clip.bottom()),
                    ]
                } else {
                    [
                        egui::pos2(grid_body_clip.left(), coord),
                        egui::pos2(grid_body_clip.right(), coord),
                    ]
                };
                pt_body.add(egui::Shape::dashed_line(&seg, Stroke::new(1.0_f32, guide_col), 4.0, 3.0));
            }
        }

        // 选中的形状：旋转虚线框 + 8 向圆形缩放手柄 + 顶部旋转柄 + 黄色菱形变形柄（或线条双端点柄）
        let selected = self.tb_selected_indices();
        if !selected.is_empty() {
            let tbs = &self.wb.sheet(self.sheet_idx).textboxes;
            for idx in selected {
                let tb_opt = active_preview
                    .as_ref()
                    .and_then(|p| {
                        p.overrides
                            .get(&idx)
                            .or_else(|| p.appended.as_ref().filter(|(k, _)| *k == idx).map(|(_, t)| t))
                    })
                    .or_else(|| tbs.get(idx));
                let rect_opt = tb_rects
                    .get(idx)
                    .filter(|(k, _)| *k == idx)
                    .or_else(|| tb_rects.iter().find(|(k, _)| *k == idx));
                if let (Some((_, r)), Some(tb)) = (rect_opt, tb_opt) {
                    let primary = self.interaction.selected_shape() == Some(idx);
                    let r = *r;
                    let pad = (r.width().hypot(r.height()) * 0.5 + 36.0).max(36.0);
                    if r.expand(pad).intersects(grid_body_clip) {
                        crate::shape_geometry::paint_selection_chrome(
                            &pt_body,
                            r,
                            tb,
                            canvas_pal.accent,
                            canvas_pal.card_bg,
                            primary,
                        );
                    }
                }
            }
        }

        // 拖拽/缩放/旋转/变形期间的实时 HUD 气泡提示（复用表头缩放 HUD 等宽数字胶囊）
        if let Some(d) = &self.interaction.tb_drag
            && !d.hud_text.is_empty()
            && let Some(p) = resp.interact_pointer_pos()
        {
            super::headers::paint_resize_hud_capsule(&resp.ctx, "shape_drag_hud_tooltip", p, &d.hud_text);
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
        let grid_pal = self.effective_grid_palette();
        let (base_x, base_y) = (view.x.body(0), view.y.body(0));
        let VisibleCells {body_rows, body_cols, frozen_rows, frozen_cols} = visible;
        // 图片（在单元格之上、图表之下；后台异步读 ZIP + 解码 + 64 张有界 LRU 纹理缓存）
        self.caches.img_cache.poll(ctx);
        self.caches.image_links.poll();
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
                        let Some(spec) = sheetcore::cell_images::resolve(&self.wb, self.sheet_idx, r, c, source) else { continue };
                        let (r1, c1, r2, c2) = sh.merge_at(r, c).unwrap_or((r, c, r, c));
                        if (r1, c1) != (r, c) { continue; }
                        let cell = Rect::from_min_max(
                            egui::pos2(view.x.position(c1), view.y.position(r1)), egui::pos2(view.x.end_position(c2), view.y.end_position(r2)),
                        );
                        let bg = self.wb.styles.get(sh.style_of(r, c)).fill
                            .map(|rgb| super::retained::theme_cell_fill(rgb, grid_pal).0).unwrap_or(grid_pal.grid_bg);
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
                    let mut images = sheetcore::cell_images::ImageResolver::new(&self.wb);
                    for &(r, c) in &candidates {
                        let Some(source) = sh.formula_of(r, c) else { continue };
                        let Some(spec) = images.resolve(self.sheet_idx, r, c, source) else { continue };
                        let (r1, c1, r2, c2) = sh.merge_at(r, c).unwrap_or((r, c, r, c));
                        if (r1, c1) != (r, c) { continue; }
                        let cell = Rect::from_min_max(
                            egui::pos2(view.x.position(c1), view.y.position(r1)), egui::pos2(view.x.end_position(c2), view.y.end_position(r2)),
                        );
                        let bg_rgb = self.wb.styles.get(sh.style_of(r, c)).fill;
                        found.push((spec, cell, bg_rgb));
                    }
                    drop(images);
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
                        .map(|rgb| super::retained::theme_cell_fill(rgb, grid_pal).0)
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
            if let Some((di, (pr, poff, pplace))) = pic_preview
                && di == pic_idx
            {
                let mut tmp = pic.clone();
                tmp.rect = pr;
                tmp.off = poff;
                tmp.placement = pplace;
                Some(view.picture_rect(&tmp))
            } else {
                Some(view.picture_rect(pic))
            }
        };
        let pic_box_for = |sh: &sheetcore::Sheet, pic_idx: usize| -> Option<Rect> {
            Some(super::geometry::turned_box(sh.pictures.get(pic_idx)?, pic_rect_for(sh, pic_idx)?))
        };
        let paint_picture_idx = |app: &mut Self, pic_idx: usize, dump: &mut Vec<String>| {
            let clip = egui::Rect::from_min_max(
                egui::pos2(origin.x + head_w, origin.y + hh),
                egui::pos2(origin.x + avail.x, origin.y + avail.y),
            );
            let (rect, part, data, crop, rot_deg, flip_h, flip_v, pic_rect_coords) = {
                let sh = app.wb.sheet(app.sheet_idx);
                let Some(pic) = sh.pictures.get(pic_idx) else {
                    return;
                };
                let Some(effective_rect) = pic_rect_for(sh, pic_idx) else {
                    return;
                };
                if !picture_cull_rect(effective_rect, pic.rot_deg).intersects(clip) {
                    return;
                }
                (
                    effective_rect,
                    pic.part.clone(),
                    pic.data.clone(),
                    pic.crop,
                    pic.rot_deg,
                    pic.flip_h,
                    pic.flip_v,
                    pic.rect,
                )
            };
            let max_dim = ImgCache::bucket_dim(
                rect.width().max(rect.height()) * ctx.pixels_per_point(),
            );
            let p2 = painter.with_clip_rect(clip);
            if data.is_none() {
                match app.doc.collab.media.part_state(&part) {
                    crate::collab_media::RemotePartState::Loading(sha) => {
                        app.doc.collab.media.mark_viewport_digest(sha);
                        app.pump_guest_media_scheduler(Some(ctx));
                        let cpal = grid_pal.canvas_ui_palette();
                        p2.rect_filled(rect, 2.0, cpal.surface_subtle());
                        p2.rect_stroke(
                            rect,
                            2.0,
                            Stroke::new(1.0_f32, cpal.card_border),
                            egui::StrokeKind::Inside,
                        );
                        if rect.width() >= 60.0 && rect.height() >= 22.0 {
                            p2.text(
                                rect.center(),
                                Align2::CENTER_CENTER,
                                "图片加载中…",
                                FontId::proportional(11.0),
                                cpal.text_weak,
                            );
                        }
                        return;
                    }
                    crate::collab_media::RemotePartState::Failed(_) => {
                        p2.rect_stroke(
                            rect,
                            0.0,
                            Stroke::new(1.0_f32, grid_pal.canvas_ui_palette().err_fg),
                            egui::StrokeKind::Inside,
                        );
                        if dumping {
                            dump.push(format!(
                                "pic-broken {} at=({},{},{},{})",
                                part,
                                pic_rect_coords.0,
                                pic_rect_coords.1,
                                pic_rect_coords.2,
                                pic_rect_coords.3
                            ));
                        }
                        return;
                    }
                    crate::collab_media::RemotePartState::NotTracked => {}
                }
            }
            let wb_tag = app
                .wb
                .path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            let key = match data.as_ref() {
                Some(d) => match app.doc.collab.media.digest_for_part(&part) {
                    Some(sha) => format!("media#{}@{max_dim}", crate::collab_media::digest_hex(&sha)),
                    None => format!("mem#{}#{}@{max_dim}", part, d.len()),
                },
                None => format!("{wb_tag}#{}@{max_dim}", part),
            };
            let tex = match data.as_ref() {
                Some(d) => app.mem_texture_state(&key, d, max_dim, dumping, ctx),
                None => app.img_texture_state(&key, &part, max_dim, dumping, ctx),
            };
            match tex {
                ImgTexState::Ready(t) => {
                    if flip_h || flip_v || rot_deg.abs() > 0.01 {
                        p2.add(egui::Shape::mesh(build_picture_mesh(
                            t.id(),
                            rect,
                            crop,
                            rot_deg,
                            flip_h,
                            flip_v,
                        )));
                    } else {
                        let (u0, v0, u1, v1) = picture_uv_bounds(crop);
                        let uv = egui::Rect::from_min_max(egui::pos2(u0, v0), egui::pos2(u1, v1));
                        p2.image(t.id(), rect, uv, egui::Color32::WHITE);
                    }
                    if dumping {
                        dump.push(format!("pic {} at=({},{},{},{})", part, pic_rect_coords.0, pic_rect_coords.1, pic_rect_coords.2, pic_rect_coords.3));
                    }
                }
                ImgTexState::Loading => {
                    p2.rect_filled(rect, 2.0, grid_pal.canvas_ui_palette().surface_subtle());
                    p2.rect_stroke(
                        rect,
                        2.0,
                        Stroke::new(1.0_f32, grid_pal.canvas_ui_palette().card_border),
                        egui::StrokeKind::Inside,
                    );
                }
                ImgTexState::Failed => {
                    let placeholder = if data.is_none() && part.is_empty() {
                        pic_box_for(app.wb.sheet(app.sheet_idx), pic_idx).unwrap_or(rect)
                    } else {
                        rect
                    };
                    p2.rect_stroke(
                        placeholder,
                        0.0,
                        Stroke::new(1.0_f32, grid_pal.canvas_ui_palette().err_fg),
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
        if !dumping {
            self.chart_studio.last_ui_pass = ctx.cumulative_pass_nr();
            self.chart_studio.last_selected_chart_rect = None;
            self.chart_studio.last_side_bar_rect = None;
        }
        if self.wb.sheet(self.sheet_idx).charts.is_empty() {
            if self.caches.cf_inputs.has_charts_cache() {
                self.caches.cf_inputs.clear_charts_cache();
            }
        } else {
            let clip = egui::Rect::from_min_max(
                egui::pos2(origin.x + head_w, origin.y + hh),
                egui::pos2(origin.x + avail.x, origin.y + avail.y),
            );
            if !dumping && self.interaction.selected_chart().is_some() {
                let hl_clip = clip.intersect(painter.clip_rect());
                self.paint_selected_chart_source_highlight(&painter, &|rect| {
                    super::selection_quads(&view, hl_clip, rect)
                });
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
                let (anchor, placement) = self
                    .interaction
                    .chart_drag
                    .as_ref()
                    .filter(|d| d.uid == chart.uid.raw())
                    .and_then(|d| d.preview)
                    .unwrap_or((chart.anchor, chart.placement));
                let (r1, c1, r2, c2) = anchor;
                let rect = view.chart_rect_for(anchor, placement);
                if rect.intersects(clip) {
                    let p2 = painter.with_clip_rect(clip);
                    let dark_canvas = grid_pal.is_dark_canvas();
                    if dumping {
                        let ch = &self.wb.sheet(self.sheet_idx).charts[ci];
                        chart_view::paint_chart_for_surface(&p2, rect, ch, dark_canvas);
                        dump.push(format!(
                            "chart {:?} 标题={:?} 系列={} 锚点=({},{},{},{})",
                            ch.kind, ch.title, ch.series.len(), r1, c1, r2, c2
                        ));
                    } else {
                        let sh = &self.wb.sheets[self.sheet_idx];
                        let ch = &sh.charts[ci];
                        let shapes = self.caches.cf_inputs.chart_screen_shapes_for_surface(
                            &p2,
                            sh,
                            self.doc_gen,
                            self.workspace.wb_epoch,
                            fonts_gen,
                            ci,
                            rect,
                            ch,
                            date_sys,
                            dark_canvas,
                        );
                        if !shapes.is_empty() {
                            p2.extend(shapes.iter().cloned());
                        }
                    }
                    if self.interaction.selected_chart() == Some(ci) {
                        let canvas_pal = grid_pal.canvas_ui_palette();
                        p2.rect_stroke(
                            rect,
                            6.0,
                            Stroke::new(1.5_f32, canvas_pal.accent),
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
                            let hr = Rect::from_center_size(p, Vec2::splat(7.0));
                            p2.rect_filled(hr, 1.0, canvas_pal.card_bg);
                            p2.rect_stroke(
                                hr,
                                1.0,
                                Stroke::new(1.2_f32, canvas_pal.accent),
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
                        let psrc = self.wb.sheets[self.sheet_idx].charts[ci].pivot_source.as_str();
                        if !psrc.is_empty()
                            && let Some(pidx) = self.find_pivot_for_chart_source(psrc)
                        {
                            let model = &self.wb.pivots[pidx];
                            let pid = model.id;
                            let pal = grid_pal.canvas_ui_palette();
                            let src_names = self
                                .wb
                                .sheets
                                .iter()
                                .find(|s| {
                                    model.source_sheet_id.is_some_and(|id| id == s.identity)
                                        || s.name.eq_ignore_ascii_case(&model.source_sheet)
                                })
                                .map(|s| cached_pivot_source_field_names(s, model.spec.source));
                            let fname_of = |col: u32| -> String {
                                col.checked_sub(model.spec.source.1)
                                    .and_then(|k| src_names.as_deref().and_then(|v| v.get(k as usize)))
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
                                let hovered = hovered_object == Some((true, ci))
                                    && ptr_pos.is_some_and(|p| pr.contains(p));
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
                                if !readonly
                                    && click_pos.is_some_and(|p| {
                                        pr.contains(p)
                                            && view.top_object(self.wb.sheet(self.sheet_idx), p)
                                                == Some((true, ci))
                                    })
                                {
                                    chart_ui_consumed = true;
                                    pending_pivot_chart_filter = Some((pid, target, egui::pos2(pr.left(), pr.bottom() + 2.0)));
                                }
                            }
                        }
                    }
                    if !dumping && self.interaction.selected_chart() == Some(ci) {
                        self.chart_studio.last_selected_chart_rect = Some(rect);
                    }
                    if !dumping && self.interaction.chart_drag.is_none() && (hovered_object == Some((true,ci)) || self.interaction.selected_chart() == Some(ci)) {
                        let sh = &self.wb.sheets[self.sheet_idx];
                        let ch = &sh.charts[ci];
                        let is_selected = self.interaction.selected_chart() == Some(ci);
                        let overlay_cache_key = if self.chart_studio.pending_undo.is_some() {
                            None
                        } else {
                            Some((
                                self.doc_gen,
                                self.workspace.wb_epoch,
                                sh.identity,
                                sh.cell_revision(),
                            ))
                        };
                        let active_popover_kind = self
                            .chart_studio
                            .active_popover
                            .as_ref()
                            .filter(|p| p.chart_idx == ci && p.chart_uid == ch.uid.raw())
                            .map(|p| p.kind());
                        let other_modal_open =
                            self.chrome.dialog_modal && self.chart_studio.active_popover.is_none();
                        let side_controls = chart_view::ChartSideControlsState {
                            active_popover: active_popover_kind,
                            studio_open: self.is_non_ai_sidebar_open(
                                crate::app_state::RightSidebarSlot::ChartStudio,
                            ),
                            hide_floating_bars: readonly
                                || other_modal_open
                                || self.interaction.chart_ctx_menu.is_some(),
                        };
                        let out = chart_view::paint_chart_interactive_overlay_for_surface_with_controls(
                            &p2,
                            rect,
                            ch,
                            ptr_pos.filter(|_| hovered_object == Some((true,ci))),
                            click_pos.filter(|_| hovered_object == Some((true,ci))),
                            dbl_pos.filter(|_| hovered_object == Some((true,ci))),
                            is_selected,
                            date_sys,
                            dark_canvas,
                            overlay_cache_key,
                            side_controls,
                        );
                        if is_selected {
                            self.chart_studio.last_side_bar_rect = out.side_bar_rect;
                        }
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
        // 「定位 → 对象」混选：每个对象一圈强调色外框 + 四角小方块（只表示选中，不提供缩放）
        if !dumping
            && let Some((charts, pictures, shapes)) = self.interaction.canvas_focus().objects()
        {
            let body_clip = Rect::from_min_max(
                egui::pos2(origin.x + head_w, origin.y + hh),
                resp.rect.max,
            )
            .intersect(painter.clip_rect());
            let sel_p = painter.with_clip_rect(body_clip);
            let canvas_pal = grid_pal.canvas_ui_palette();
            let sh = self.wb.sheet(self.sheet_idx);
            let rects = charts
                .iter()
                .filter_map(|&ci| sh.charts.get(ci).map(|ch| view.chart_rect(ch)))
                .chain(pictures.iter().filter_map(|&pi| pic_box_for(sh, pi)))
                // `shapes` 有序去重：遍历一次已绘制形状并二分命中，形状很多时仍是 O(m log n)。
                .chain(
                    tb_rects
                        .iter()
                        .filter(|(k, _)| shapes.binary_search(k).is_ok())
                        .map(|(_, r)| *r),
                );
            for rect in rects {
                if !rect.expand(4.0).intersects(body_clip) {
                    continue;
                }
                sel_p.rect_stroke(rect, 0.0, Stroke::new(1.5_f32, canvas_pal.accent), egui::StrokeKind::Inside);
                for pt in [rect.left_top(), rect.right_top(), rect.left_bottom(), rect.right_bottom()] {
                    let hr = Rect::from_center_size(pt, Vec2::splat(6.0));
                    sel_p.rect_filled(hr, 1.0, canvas_pal.card_bg);
                    sel_p.rect_stroke(hr, 1.0, Stroke::new(1.2_f32, canvas_pal.accent), egui::StrokeKind::Inside);
                }
            }
        }
        // 选中的图片：8 向缩放手柄（严格裁剪在网格正文区）+ 悬浮快捷工具条（旋转/裁剪/置顶/置底/复制/删除）
        let mut pic_bar_act: Option<(usize, u8)> = None;
        if let Some(i) = self.interaction.selected_picture() {
            if let Some(rect) = pic_box_for(self.wb.sheet(self.sheet_idx), i) {
                let pic_clip = Rect::from_min_max(
                    egui::pos2(origin.x + head_w, origin.y + hh),
                    resp.rect.max,
                )
                .intersect(painter.clip_rect());
                if rect.expand(4.0).intersects(pic_clip) {
                    let pic_sel_p = painter.with_clip_rect(pic_clip);
                    let canvas_pal = grid_pal.canvas_ui_palette();
                    let accent = canvas_pal.accent;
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
                        pic_sel_p.rect_filled(hr, 1.0, canvas_pal.card_bg);
                        pic_sel_p.rect_stroke(hr, 1.0, Stroke::new(1.2_f32, accent), egui::StrokeKind::Inside);
                    }
                }
                if !readonly
                    && !dumping
                    && !self.chrome.dialog_modal
                    && self.interaction.pic_drag.is_none()
                    && self.interaction.pic_ctx_menu.is_none()
                {
                    let bar_y = if rect.top() - 30.0 >= origin.y + hh + 2.0 {
                        rect.top() - 30.0
                    } else {
                        (rect.bottom() + 4.0)
                            .min((resp.rect.bottom() - 28.0).max(origin.y + hh + 2.0))
                    };
                    let bar_x = rect.left().clamp(
                        origin.x + head_w + 2.0,
                        (resp.rect.right() - 480.0).max(origin.x + head_w + 2.0),
                    );
                    let bar_area = egui::Area::new(egui::Id::new("pic_float_toolbar"))
                        .fixed_pos(egui::pos2(bar_x, bar_y))
                        .order(egui::Order::Foreground)
                        .show(ctx, |ui| {
                            let pal = crate::theme::palette();
                            egui::Frame::NONE
                                .fill(pal.card_bg)
                                .stroke(Stroke::new(
                                    if pal.theme == theme::AppTheme::HighContrast { 1.5_f32 } else { 1.0_f32 },
                                    pal.card_border,
                                ))
                                .corner_radius(crate::tokens::surface::PILL_R)
                                .shadow(ui_kit::card_shadow(pal, 8, 2))
                                .inner_margin(egui::Margin::symmetric(6, 3))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 4.0;
                                        if crate::ui_kit::small_action(ui, "查看大图").on_hover_text("全屏查看大图（也可双击图片）").clicked() { pic_bar_act = Some((i, 9)); }
                                        if crate::ui_kit::small_action(ui, "嵌入单元格").on_hover_text("转为单元格内嵌图片（随行排序筛选）").clicked() { pic_bar_act = Some((i, 7)); }
                                        if crate::ui_kit::small_action(ui, "贴合单元格").on_hover_text("保持比例居中贴合当前单元格").clicked() { pic_bar_act = Some((i, 8)); }
                                        if crate::ui_kit::small_action(ui, "旋转90°").clicked() { pic_bar_act = Some((i, 1)); }
                                        if crate::ui_kit::small_action(ui, "裁剪").clicked() { pic_bar_act = Some((i, 2)); }
                                        if crate::ui_kit::small_action(ui, "置顶").clicked() { pic_bar_act = Some((i, 3)); }
                                        if crate::ui_kit::small_action(ui, "置底").clicked() { pic_bar_act = Some((i, 4)); }
                                        if crate::ui_kit::small_action(ui, "复制").clicked() { pic_bar_act = Some((i, 5)); }
                                        if crate::ui_kit::small_action(ui, "删除").clicked() { pic_bar_act = Some((i, 6)); }
                                    });
                                });
                        });
                    self.interaction.ctx_rects.push(bar_area.response.rect);
                }
            }
        }
        if let Some((pi, act)) = pic_bar_act {
            match act {
                1 => self.pic_rotate_90(pi),
                2 => {
                    if self.object_edit_allowed("裁剪图片") {
                        self.dialogs.collab_chart_app.pic_crop_dlg = Some(pi);
                    }
                }
                3 => self.pic_zorder(pi, true),
                4 => self.pic_zorder(pi, false),
                5 => self.pic_duplicate(pi),
                6 => self.pic_delete(pi),
                7 => self.request_pic_embed(pi),
                8 => self.pic_fit_to_cell(pi),
                9 => self.open_image_viewer_for_floating(self.sheet_idx, pi, ctx.cumulative_pass_nr()),
                _ => {}
            }
        }

        if let Some((pid, target, pos)) = pending_pivot_chart_filter {
            self.open_pivot_grid_filter(pid, target, pos);
        } else if let Some((ci, out)) = pending_chart_interaction {
            self.apply_chart_interaction(ci, out);
        }

        // 矢量形状/文本框：悬浮快捷条、原地文字编辑、右键菜单、换形状弹窗、精准屏幕坐标拖拽/缩放/旋转/变形/绘制
        let grid_body_bounds = Rect::from_min_max(
            egui::pos2(origin.x + head_w, origin.y + hh),
            resp.rect.max,
        );
        if !readonly && !dumping {
            // A) 选中形状上方悬浮快捷工具条
            if let Some(sel_i) = self.interaction.selected_shape()
                && !self.chrome.dialog_modal
                && self.interaction.tb_drag.is_none()
                && self.interaction.tb_inline_edit.is_none()
                && self.interaction.tb_ctx_menu.is_none()
                && self.interaction.tb_change_picker.is_none()
                && !self.interaction.tb_insert
                && let Some((_, anchor_r)) = tb_rects.iter().find(|(k, _)| *k == sel_i)
                && let Some(tb_snap) = self.wb.sheet(self.sheet_idx).textboxes.get(sel_i).cloned()
            {
                let multi_cnt = self.tb_selected_indices().len();
                if let Some(act) = crate::shape_ui::draw_shape_float_toolbar(
                    ctx,
                    *anchor_r,
                    grid_body_bounds,
                    &tb_snap,
                    multi_cnt,
                    self.is_non_ai_sidebar_open(crate::app_state::RightSidebarSlot::ShapeStudio),
                ) {
                    chart_ui_consumed = true;
                    self.tb_apply_quick_action(act);
                }
            }

            // B) 原地文字编辑器（双击形状或 F2/Enter 直接在形状内输入文字，零模态弹窗）
            if let Some((edit_idx, mut draft_text, before_snap)) = self.interaction.tb_inline_edit.take() {
                if let Some((_, er)) = tb_rects.iter().find(|(k, _)| *k == edit_idx)
                    && let Some(tb_snap) = self.wb.sheet(self.sheet_idx).textboxes.get(edit_idx).cloned()
                {
                    let edit_rect = Rect::from_min_size(
                        er.min + Vec2::new(3.0, 3.0),
                        Vec2::new((er.width() - 6.0).max(96.0), (er.height() - 6.0).max(28.0)),
                    );
                    let mut commit_now = false;
                    let mut cancel_now = false;
                    let te_id = egui::Id::new(("shape_inline_te", edit_idx));
                    let menu_was_open = crate::ui_kit::text_edit_context_menu_open(ctx, te_id);
                    let area = egui::Area::new(egui::Id::new("shape_inline_text_editor"))
                        .fixed_pos(edit_rect.min)
                        .order(egui::Order::Foreground)
                        .show(ctx, |ui| {
                            let canvas_pal = grid_pal.canvas_ui_palette();
                            let eff_bg = tb_snap
                                .fill
                                .map(|f| Color32::from_rgb(f[0], f[1], f[2]))
                                .unwrap_or(grid_pal.grid_bg);
                            let raw_fg = Color32::from_rgb(
                                tb_snap.color[0],
                                tb_snap.color[1],
                                tb_snap.color[2],
                            );
                            let eff_fg = if theme::contrast_ratio(raw_fg, eff_bg) < 3.0 {
                                theme::best_contrast_ink(
                                    eff_bg,
                                    Color32::from_rgb(20, 24, 31),
                                    Color32::WHITE,
                                )
                            } else {
                                raw_fg
                            };
                            egui::Frame::NONE
                                .fill(eff_bg)
                                .stroke(Stroke::new(1.5_f32, canvas_pal.accent))
                                .corner_radius(3.0)
                                .inner_margin(egui::Margin::symmetric(4, 2))
                                .show(ui, |ui| {
                                    let te = crate::ui_kit::EditField::new(te_id)
                                        .multiline(true)
                                        .sized(edit_rect.size())
                                        .show(ui, &mut draft_text, |edit| {
                                            edit.frame(false)
                                                .font(FontId::proportional(
                                                    (tb_snap.size * 4.0 / 3.0 * view.object_zoom()).clamp(9.0, 48.0),
                                                ))
                                                .text_color(eff_fg)
                                        });
                                    if menu_was_open || crate::ui_kit::text_edit_context_menu_open(ctx, te_id)
                                        || crate::ui_kit::text_edit_ime_busy(ctx, te_id)
                                    {
                                        return;
                                    }
                                    if !te.has_focus() && !ctx.memory(|m| m.has_focus(te_id)) {
                                        te.request_focus();
                                    }
                                    if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
                                        cancel_now = true;
                                    } else if ctx.input(|i| {
                                        (i.modifiers.ctrl || i.modifiers.command)
                                            && i.key_pressed(egui::Key::Enter)
                                    }) {
                                        commit_now = true;
                                    }
                                });
                        });
                    let clicked_outside = !menu_was_open && ctx.input(|i| {
                        i.pointer.primary_pressed()
                            && i.pointer
                                .interact_pos()
                                .is_some_and(|p| !area.response.rect.contains(p))
                    });
                    if cancel_now {
                        self.interaction.tb_inline_edit = Some((edit_idx, draft_text, before_snap));
                        self.tb_cancel_inline_edit();
                        chart_ui_consumed = true;
                    } else if commit_now || clicked_outside {
                        self.interaction.tb_inline_edit = Some((edit_idx, draft_text, before_snap));
                        self.tb_commit_inline_edit();
                        if !clicked_outside {
                            chart_ui_consumed = true;
                        }
                    } else {
                        self.interaction.tb_inline_edit = Some((edit_idx, draft_text, before_snap));
                    }
                }
            }

            // C0) 图表专属右键菜单 + 顶部悬浮迷你工具条
            if let Some(mut cm_state) = self.interaction.chart_ctx_menu.take() {
                let valid = self
                    .wb
                    .sheet(self.sheet_idx)
                    .charts
                    .get(cm_state.chart_idx)
                    .is_some_and(|ch| ch.uid.raw() == cm_state.chart_uid);
                if valid {
                    let ci = cm_state.chart_idx;
                    let ch_snap = self.wb.sheet(self.sheet_idx).charts[ci].clone();
                    let size_emu = ch_snap.size_emu_on_sheet(self.wb.sheet(self.sheet_idx));
                    let can_edit_objects = self
                        .wb
                        .sheet(self.sheet_idx)
                        .protection
                        .as_ref()
                        .is_none_or(|p| p.can(sheetcore::protection::ProtOp::EditObjects));
                    let content_readonly_reason = self.chart_content_readonly_reason(ci);
                    let has_chart_clipboard = self.clipboard.chart_clip_obj.is_some();
                    let in_collab_room = self.net.is_some() && !self.doc.collab.room_lost;
                    let size_unit = self.chart_studio.size_unit;
                    let active_sheet_idx = self.sheet_idx;
                    let templates = self.chart_templates().to_vec();
                    let sheet_names: Vec<_> = self.wb.sheets.iter().enumerate()
                        .filter(|(_, s)| !s.is_hidden())
                        .map(|(idx, s)| (idx, s.name.as_str())).collect();
                    let view_data = crate::chart_ctx_menu::ChartCtxMenuView {
                        chart: &ch_snap,
                        size_emu,
                        size_unit,
                        can_edit_objects,
                        content_readonly_reason,
                        has_chart_clipboard,
                        in_collab_room,
                        active_sheet_idx,
                        sheet_names: &sheet_names,
                        templates: &templates,
                    };
                    let out = crate::chart_ctx_menu::draw_chart_context_menu(
                        ctx,
                        &mut cm_state,
                        &view_data,
                    );
                    self.interaction.ctx_rects.extend(out.occupied_rects);
                    if !out.close {
                        self.interaction.chart_ctx_menu = Some(cm_state);
                    }
                    if let Some(act) = out.action {
                        chart_ui_consumed = true;
                        self.apply_chart_ctx_action(ci, act);
                    }
                }
            }

            // C1) 浮动图片专属右键菜单
            if let Some((pi, ctx_pos)) = self.interaction.pic_ctx_menu {
                if let Some(pic_snap) = self.wb.sheet(self.sheet_idx).pictures.get(pi).cloned() {
                    let can_edit_objects = !self.is_edit_blocked()
                        && self.prot_can(sheetcore::protection::ProtOp::EditObjects);
                    let anchor = self.merge_anchor_at(pic_snap.rect.0, pic_snap.rect.1);
                    let (act, close, menu_rect) = crate::cell_images::viewer::draw_picture_context_menu(
                        ctx,
                        ctx_pos,
                        can_edit_objects,
                        anchor,
                    );
                    self.interaction.ctx_rects.push(menu_rect);
                    if close {
                        self.interaction.pic_ctx_menu = None;
                    }
                    if let Some(a) = act {
                        chart_ui_consumed = true;
                        use crate::cell_images::viewer::PicCtxAction;
                        match a {
                            PicCtxAction::PreviewLarge => self.open_image_viewer_for_floating(
                                self.sheet_idx,
                                pi,
                                ctx.cumulative_pass_nr(),
                            ),
                            PicCtxAction::EmbedInCell => self.request_pic_embed(pi),
                            PicCtxAction::FitToCell => self.pic_fit_to_cell(pi),
                            PicCtxAction::Rotate90 => self.pic_rotate_90(pi),
                            PicCtxAction::OpenCropDialog => {
                                if self.object_edit_allowed("裁剪图片") {
                                    self.dialogs.collab_chart_app.pic_crop_dlg = Some(pi);
                                }
                            }
                            PicCtxAction::BringToFront => self.pic_zorder(pi, true),
                            PicCtxAction::SendToBack => self.pic_zorder(pi, false),
                            PicCtxAction::Copy => {
                                let _ = self.copy_picture_at(pi);
                            }
                            PicCtxAction::Duplicate => self.pic_duplicate(pi),
                            PicCtxAction::SaveAs => self.save_floating_picture_at(pi),
                            PicCtxAction::Delete => self.pic_delete(pi),
                        }
                    }
                } else {
                    self.interaction.pic_ctx_menu = None;
                }
            }

            // C) 形状右键菜单
            if let Some((ctx_idx, ctx_pos)) = self.interaction.tb_ctx_menu {
                if let Some(tb_snap) = self.wb.sheet(self.sheet_idx).textboxes.get(ctx_idx).cloned() {
                    let (act, close) = crate::shape_ui::draw_shape_context_menu(ctx, ctx_pos, &tb_snap);
                    if close {
                        self.interaction.tb_ctx_menu = None;
                    }
                    if let Some(a) = act {
                        chart_ui_consumed = true;
                        self.tb_apply_quick_action(a);
                    }
                } else {
                    self.interaction.tb_ctx_menu = None;
                }
            }

            // D) 浮动「更改形状」可视化形状库弹窗
            if let Some((chg_idx, chg_pos)) = self.interaction.tb_change_picker {
                if let Some(tb_snap) = self.wb.sheet(self.sheet_idx).textboxes.get(chg_idx).cloned() {
                    let screen = ctx.screen_rect().shrink(6.0);
                    let mut picked: Option<sheetcore::textbox::ShapeKind> = None;
                    let area = egui::Area::new(egui::Id::new("shape_change_picker_popup"))
                        .fixed_pos(chg_pos)
                        .constrain_to(screen)
                        .order(egui::Order::Foreground)
                        .show(ctx, |ui| {
                            ui_kit::popup_frame(ui.style()).show(ui, |ui| {
                                ui.set_width(344.0);
                                egui::ScrollArea::vertical()
                                    .id_salt("shape_change_gallery_scroll")
                                    .max_height(360.0)
                                    .auto_shrink([false, false])
                                    .show(ui, |ui| {
                                        if let Some(crate::shape_ui::ShapeGalleryOutcome::PickShape(k)) =
                                            crate::shape_ui::draw_shapes_gallery(
                                                ui,
                                                &self.interaction.tb_recent_shapes,
                                                Some(tb_snap.kind),
                                                true,
                                                false,
                                            )
                                        {
                                            picked = Some(k);
                                        }
                                    });
                            });
                        });
                    if let Some(k) = picked {
                        chart_ui_consumed = true;
                        self.interaction.tb_change_picker = None;
                        self.tb_apply_quick_action(crate::shape_ui::ShapeQuickAction::ChangeKind(k));
                    } else {
                        let outside = ctx.input(|i| {
                            (i.pointer.primary_pressed() || i.pointer.secondary_pressed())
                                && i.pointer
                                    .interact_pos()
                                    .is_some_and(|p| !area.response.rect.contains(p))
                        });
                        if outside || ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
                            self.interaction.tb_change_picker = None;
                        }
                    }
                } else {
                    self.interaction.tb_change_picker = None;
                }
            }
        }

        // 形状/文本框：画布屏幕坐标拖拽/8向旋转缩放/顶柄旋转/黄点变形/线条双端点/十字绘制/双击原地编辑/右键菜单
        if !readonly {
            if self.interaction.tb_insert {
                ctx.set_cursor_icon(egui::CursorIcon::Crosshair);
            }
            let can_begin = !self.interaction.drag_cancelled_until_release && resp.drag_started();
            let released = ctx.input(primary_release);
            let drag_pos = released.map(|(p, _)| p).or_else(|| resp.interact_pointer_pos());
            let modifiers = released.map(|(_, mods)| mods).unwrap_or_else(|| ctx.input(|i| i.modifiers));
            let (shift_down, alt_down, ctrl_down) = (
                modifiers.shift, modifiers.alt, modifiers.ctrl || modifiers.command,
            );

            // 0) 右键命中图表或浮动图片（按 z-order 优先于形状与单元格）→ 打开专属右键菜单
            if resp.secondary_clicked() && !chart_ui_consumed {
                if let Some(pos) = resp.interact_pointer_pos() {
                    let sh = self.wb.sheet(self.sheet_idx);
                    match view.top_object(sh, pos) {
                        Some((true, ci)) => {
                            let uid = sh.charts[ci].uid.raw();
                            if self.interaction.selected_chart() != Some(ci) {
                                self.set_canvas_focus(crate::app_state::CanvasFocus::Chart(ci));
                            }
                            self.interaction.ctx_menu = None;
                            self.interaction.tb_ctx_menu = None;
                            self.interaction.pic_ctx_menu = None;
                            self.chart_studio.active_popover = None;
                            self.interaction.chart_ctx_menu = Some(Box::new(
                                crate::chart_ctx_menu::ChartCtxMenuState::open(
                                    ci,
                                    uid,
                                    pos,
                                    ctx.cumulative_pass_nr(),
                                ),
                            ));
                            chart_ui_consumed = true;
                            ctx.request_repaint();
                        }
                        Some((false, pi)) => {
                            if self.interaction.selected_picture() != Some(pi) {
                                self.set_canvas_focus(crate::app_state::CanvasFocus::Picture(pi));
                            }
                            self.interaction.ctx_menu = None;
                            self.interaction.tb_ctx_menu = None;
                            self.interaction.chart_ctx_menu = None;
                            self.interaction.pic_ctx_menu = Some((pi, pos));
                            chart_ui_consumed = true;
                            ctx.request_repaint();
                        }
                        None => {}
                    }
                }
            }

            // 1) 右键命中形状 → 打开形状专属右键菜单
            if resp.secondary_clicked() && !chart_ui_consumed {
                if let Some(pos) = resp.interact_pointer_pos() {
                    let tbs = &self.wb.sheet(self.sheet_idx).textboxes;
                    let hit = tb_rects.iter().rev().find_map(|&(i, r)| {
                        tbs.get(i)
                            .is_some_and(|tb| crate::shape_geometry::hit_test_shape_body(r, tb, pos))
                            .then_some(i)
                    });
                    if let Some(i) = hit {
                        if !self.tb_selected_indices().contains(&i) {
                            self.tb_select_single(Some(i));
                        }
                        self.interaction.tb_ctx_menu = Some((i, pos));
                        self.interaction.ctx_menu = None;
                        chart_ui_consumed = true;
                    }
                }
            }

            // 2) 开始拖拽（使用 press_origin 确保小手柄永不因拖拽阈值漏抓；
            //    先只读命中测试再克隆 textboxes，常规单元格框选零拷贝！）
            if can_begin && !chart_ui_consumed && self.interaction.tb_inline_edit.is_none() {
                if let Some(start_pos) =
                    ctx.input(|i| i.pointer.press_origin()).or(resp.interact_pointer_pos())
                {
                    let mut started: Option<TbDrag> = None;

                    // 2a) 绘制模式：按住拖出新形状
                    if self.interaction.tb_insert {
                        if self.object_edit_allowed("绘制形状") {
                            let tbs = self.wb.sheet(self.sheet_idx).textboxes.clone();
                            let kind = self
                                .interaction
                                .tb_insert_kind
                                .unwrap_or(sheetcore::textbox::ShapeKind::TextBox);
                            let p0 = if alt_down {
                                view.snap_screen_pos_to_grid(start_pos)
                            } else {
                                start_pos
                            };
                            started = Some(TbDrag {
                                idx: usize::MAX,
                                mode: 20,
                                start: p0,
                                rect: (p0.x, p0.y, p0.x, p0.y),
                                before: tbs,
                                multi_rects: Vec::new(),
                                orig_rot_deg: 0.0,
                                orig_flip_h: false,
                                orig_flip_v: false,
                                ctrl_copy_idx: None,
                                draw_kind: Some(kind),
                                hud_text: String::new(),
                                screen_space: true,
                            });
                        } else {
                            self.tb_cancel_draw_mode();
                        }
                    } else if let Some(hit) = hit_test_textbox_drag(
                        &self.wb.sheet(self.sheet_idx).textboxes,
                        &tb_rects,
                        self.interaction.selected_shape(),
                        start_pos,
                    )
                    .filter(|hit| {
                        matches!(hit, TextboxDragHit::Handle { .. })
                            || view
                                .top_object(self.wb.sheet(self.sheet_idx), start_pos)
                                .is_none()
                    }) {
                        match hit {
                            // 2b) 优先命中主选中形状的交互手柄（黄色变形点 / 线条端点 / 旋转柄 / 8 向旋转缩放柄）
                            TextboxDragHit::Handle {
                                idx: sel_i,
                                rect: r,
                                mode,
                            } => {
                                if self.object_edit_allowed("调整形状") {
                                    let tbs = self.wb.sheet(self.sheet_idx).textboxes.clone();
                                    if let Some(tb) = tbs.get(sel_i) {
                                        let (orig_rot_deg, orig_flip_h, orig_flip_v) =
                                            (tb.rot_deg, tb.flip_h, tb.flip_v);
                                        started = Some(TbDrag {
                                            idx: sel_i,
                                            mode,
                                            start: start_pos,
                                            rect: (r.left(), r.top(), r.right(), r.bottom()),
                                            before: tbs,
                                            multi_rects: Vec::new(),
                                            orig_rot_deg,
                                            orig_flip_h,
                                            orig_flip_v,
                                            ctrl_copy_idx: None,
                                            draw_kind: None,
                                            hud_text: String::new(),
                                            screen_space: true,
                                        });
                                    }
                                }
                            }
                            // 2c) 其次命中任意形状本体：整体移动（支持多选同移 & Ctrl+拖拽复制！）
                            TextboxDragHit::Body {
                                idx: hit_i,
                                rect: hit_r,
                            } => {
                                if self.object_edit_allowed("移动形状") {
                                    if !self.tb_selected_indices().contains(&hit_i) {
                                        self.tb_select_single(Some(hit_i));
                                    }
                                    let tbs = self.wb.sheet(self.sheet_idx).textboxes.clone();
                                    if let Some(hit_tb) = tbs.get(hit_i) {
                                        let (orig_rot_deg, orig_flip_h, orig_flip_v) =
                                            (hit_tb.rot_deg, hit_tb.flip_h, hit_tb.flip_v);
                                        let mut drag_idx = hit_i;
                                        let mut ctrl_copy_idx = None;
                                        let mut multi_rects: Vec<(usize, (f32, f32, f32, f32))> =
                                            Vec::new();
                                        if ctrl_down {
                                            // Ctrl+拖动：复制一份在手下移动，原形状纹丝不动
                                            let mut next = tbs.clone();
                                            let next_id =
                                                sheetcore::canvas_sync::next_stable_textbox_id(
                                                    &next,
                                                );
                                            let mut dup = tbs[hit_i].clone();
                                            dup.id = next_id;
                                            dup.name = format!(
                                                "{} {}",
                                                dup.kind.label(),
                                                next.len() + 1
                                            );
                                            next.push(dup);
                                            let new_i = next.len() - 1;
                                            self.wb.preview_sheet_textboxes_transient(
                                                self.sheet_idx,
                                                next,
                                            );
                                            drag_idx = new_i;
                                            ctrl_copy_idx = Some(new_i);
                                            multi_rects.push((
                                                new_i,
                                                (
                                                    hit_r.left(),
                                                    hit_r.top(),
                                                    hit_r.right(),
                                                    hit_r.bottom(),
                                                ),
                                            ));
                                        } else {
                                            for si in self.tb_selected_indices() {
                                                if let Some((_, sr)) =
                                                    tb_rects.iter().find(|(k, _)| *k == si)
                                                {
                                                    multi_rects.push((
                                                        si,
                                                        (
                                                            sr.left(),
                                                            sr.top(),
                                                            sr.right(),
                                                            sr.bottom(),
                                                        ),
                                                    ));
                                                }
                                            }
                                        }
                                        started = Some(TbDrag {
                                            idx: drag_idx,
                                            mode: 0,
                                            start: start_pos,
                                            rect: (
                                                hit_r.left(),
                                                hit_r.top(),
                                                hit_r.right(),
                                                hit_r.bottom(),
                                            ),
                                            before: tbs,
                                            multi_rects,
                                            orig_rot_deg,
                                            orig_flip_h,
                                            orig_flip_v,
                                            ctrl_copy_idx,
                                            draw_kind: None,
                                            hud_text: String::new(),
                                            screen_space: true,
                                        });
                                    }
                                }
                            }
                        }
                    }

                    self.interaction.tb_drag = started;
                    if self.interaction.tb_drag.is_some() {
                        self.bind_layout_drag();
                        self.interaction.tb_ctx_menu = None;
                        self.interaction.tb_change_picker = None;
                    }
                }
            }

            // 3) 拖拽进行中（仅维护被拖动形状的轻量覆盖表，避免每帧整表 Vec<TextBox> 深拷贝；
            //    且智能对齐仅扫描视口内可见形状）
            let drag_preview_id = egui::Id::new(("tb_drag_preview", self.doc_uid, self.sheet_idx));
            if resp.dragged() || resp.drag_stopped() {
                if let Some(pos) = drag_pos && let Some(mut d) = self.interaction.tb_drag.take() {
                    if !d.screen_space {
                        let sp = egui::pos2(pos.x - base_x, pos.y - base_y);
                        self.tb_drag_update(&mut d, sp);
                    } else {
                        let start_bits = (d.start.x.to_bits(), d.start.y.to_bits());
                        let input_sig = (pos.x.to_bits(), pos.y.to_bits(), shift_down, alt_down, ctrl_down);
                        let existing_preview = resp
                            .ctx
                            .data(|data| data.get_temp::<TbDragPreview>(drag_preview_id))
                            .filter(|p| p.start_bits == start_bits);
                        let stationary = existing_preview
                            .as_ref()
                            .is_some_and(|p| p.last_input == input_sig);
                        if !stationary {
                            self.interaction.tb_align_guides.clear();
                            let base_tbs = &self.wb.sheet(self.sheet_idx).textboxes;
                            let orig_r = Rect::from_min_max(
                                egui::pos2(d.rect.0, d.rect.1),
                                egui::pos2(d.rect.2, d.rect.3),
                            );
                            let mut preview = existing_preview.unwrap_or(TbDragPreview {
                                start_bits,
                                last_input: input_sig,
                                overrides: std::collections::HashMap::new(),
                                appended: None,
                            });
                            preview.last_input = input_sig;
                            match d.mode {
                                0 => {
                                    // 移动（支持 Shift 水平/垂直锁定、Alt 单元格网格吸附、智能对齐参考线）
                                    let mut dx = pos.x - d.start.x;
                                    let mut dy = pos.y - d.start.y;
                                    if shift_down {
                                        if dx.abs() >= dy.abs() {
                                            dy = 0.0;
                                        } else {
                                            dx = 0.0;
                                        }
                                    }
                                    let moved_primary = orig_r.translate(Vec2::new(dx, dy));
                                    if alt_down {
                                        let snapped = view.snap_screen_pos_to_grid(moved_primary.min);
                                        dx += snapped.x - moved_primary.min.x;
                                        dy += snapped.y - moved_primary.min.y;
                                    } else {
                                        let snap_vis = view.rect.expand(64.0);
                                        let moving_ids: Vec<usize> =
                                            d.multi_rects.iter().map(|(i, _)| *i).collect();
                                        let others: Vec<Rect> = tb_rects
                                            .iter()
                                            .filter(|(i, r)| {
                                                r.intersects(snap_vis) && !moving_ids.contains(i)
                                            })
                                            .map(|(_, r)| *r)
                                            .collect();
                                        let (snap_d, guides) =
                                            crate::shape_geometry::compute_smart_snap_move(
                                                moved_primary,
                                                &others,
                                                5.5,
                                            );
                                        dx += snap_d.x;
                                        dy += snap_d.y;
                                        self.interaction.tb_align_guides = guides;
                                    }
                                    for &(si, (x0, y0, x1, y1)) in &d.multi_rects {
                                        if let Some(base_tb) = base_tbs.get(si) {
                                            let mut tb = base_tb.clone();
                                            let nr = Rect::from_min_max(
                                                egui::pos2(x0 + dx, y0 + dy),
                                                egui::pos2(x1 + dx, y1 + dy),
                                            );
                                            view.set_textbox_screen_rect(&mut tb, nr);
                                            preview.overrides.insert(si, tb);
                                        }
                                    }
                                    let prefix = if d.ctrl_copy_idx.is_some() { "+ 复制 · " } else { "" };
                                    d.hud_text = format!(
                                        "{prefix}Δ({:+.0}, {:+.0})",
                                        dx / view.object_zoom(),
                                        dy / view.object_zoom()
                                    );
                                }
                                1..=8 => {
                                    // 旋转坐标系 8 向缩放（Shift 锁纵横比 / Ctrl 中心对称 / Alt 吸附网格 / 越界平滑翻转）
                                    let target_pos = if alt_down {
                                        view.snap_screen_pos_to_grid(pos)
                                    } else {
                                        pos
                                    };
                                    if let Some(base_tb) = base_tbs.get(d.idx) {
                                        let mut tb = base_tb.clone();
                                        let lock_aspect = shift_down || tb.lock_aspect;
                                        let (new_r, fh, fv) =
                                            crate::shape_geometry::compute_rotated_resize(
                                                orig_r,
                                                d.orig_rot_deg,
                                                d.mode,
                                                target_pos,
                                                lock_aspect,
                                                ctrl_down,
                                            );
                                        tb.flip_h = d.orig_flip_h ^ fh;
                                        tb.flip_v = d.orig_flip_v ^ fv;
                                        view.set_textbox_screen_rect(&mut tb, new_r);
                                        d.hud_text = format!(
                                            "{:.0} × {:.0} px",
                                            new_r.width() / view.object_zoom(),
                                            new_r.height() / view.object_zoom()
                                        );
                                        preview.overrides.insert(d.idx, tb);
                                    }
                                }
                                10 => {
                                    // 顶部旋转手柄（Shift 15° 步进吸附）
                                    if let Some(base_tb) = base_tbs.get(d.idx) {
                                        let mut tb = base_tb.clone();
                                        let c = orig_r.center();
                                        let mut deg = ((pos.y - c.y).atan2(pos.x - c.x).to_degrees()
                                            + 90.0)
                                            .rem_euclid(360.0);
                                        if shift_down {
                                            deg = ((deg / 15.0).round() * 15.0).rem_euclid(360.0);
                                        }
                                        tb.rot_deg = deg;
                                        d.hud_text = format!("旋转 {:.0}°", deg);
                                        preview.overrides.insert(d.idx, tb);
                                    }
                                }
                                11 | 12 => {
                                    // 黄色菱形变形控制点实时变形
                                    if let Some(base_tb) = base_tbs.get(d.idx) {
                                        let mut tb = base_tb.clone();
                                        let slot = d.mode - 11;
                                        crate::shape_geometry::apply_adj_drag(orig_r, &mut tb, slot, pos);
                                        d.hud_text = "变形调整".into();
                                        preview.overrides.insert(d.idx, tb);
                                    }
                                }
                                13 | 14 => {
                                    // 线条/连接符双端点自由 360° 拖拽（Shift 15° 吸附，Alt 吸附单元格网格交点）
                                    if let Some(base_tb) = base_tbs.get(d.idx) {
                                        let mut tb = base_tb.clone();
                                        let orig_tb = d.before.get(d.idx).unwrap_or(&tb);
                                        let (orig_p0, orig_p1) =
                                            crate::shape_geometry::line_endpoints(orig_r, orig_tb);
                                        let (anchor, mut moved) = if d.mode == 13 {
                                            (orig_p1, pos)
                                        } else {
                                            (orig_p0, pos)
                                        };
                                        if alt_down {
                                            moved = view.snap_screen_pos_to_grid(moved);
                                        }
                                        if shift_down {
                                            moved = crate::shape_geometry::snap_line_endpoint_15deg(
                                                anchor, moved,
                                            );
                                        }
                                        let (p0, p1) = if d.mode == 13 {
                                            (moved, anchor)
                                        } else {
                                            (anchor, moved)
                                        };
                                        let new_r = Rect::from_two_pos(p0, p1);
                                        tb.rot_deg = 0.0;
                                        tb.flip_h = p0.x > p1.x;
                                        tb.flip_v = p0.y > p1.y;
                                        view.set_textbox_screen_rect(&mut tb, new_r);
                                        let delta = p1 - p0;
                                        let deg = delta.y.atan2(delta.x).to_degrees().rem_euclid(360.0);
                                        d.hud_text = format!(
                                            "{:.0} px · {:.0}°",
                                            delta.length() / view.object_zoom(),
                                            deg
                                        );
                                        preview.overrides.insert(d.idx, tb);
                                    }
                                }
                                20 => {
                                    // WPS 十字拖拽绘制新形状（实时预览真实矢量形状，支持 Shift 等比/15°、Alt 吸附网格）
                                    let kind = d
                                        .draw_kind
                                        .unwrap_or(sheetcore::textbox::ShapeKind::TextBox);
                                    let mut p1 = if alt_down {
                                        view.snap_screen_pos_to_grid(pos)
                                    } else {
                                        pos
                                    };
                                    let p0 = d.start;
                                    if kind.is_line_like() {
                                        if shift_down {
                                            p1 = crate::shape_geometry::snap_line_endpoint_15deg(p0, p1);
                                        }
                                        if p0.distance(p1) >= 4.0 {
                                            let new_r = Rect::from_two_pos(p0, p1);
                                            if d.idx == usize::MAX {
                                                let next_id =
                                                    sheetcore::canvas_sync::next_stable_textbox_id(base_tbs);
                                                let mut tb = Self::tb_build_default_shape(
                                                    kind,
                                                    next_id,
                                                    base_tbs.len() + 1,
                                                );
                                                tb.flip_h = p0.x > p1.x;
                                                tb.flip_v = p0.y > p1.y;
                                                view.set_textbox_screen_rect(&mut tb, new_r);
                                                let new_idx = base_tbs.len();
                                                preview.appended = Some((new_idx, tb));
                                                d.idx = new_idx;
                                                self.tb_select_single(Some(d.idx));
                                            } else if let Some((_, tb)) = &mut preview.appended {
                                                tb.flip_h = p0.x > p1.x;
                                                tb.flip_v = p0.y > p1.y;
                                                view.set_textbox_screen_rect(tb, new_r);
                                            }
                                            let delta = p1 - p0;
                                            let deg =
                                                delta.y.atan2(delta.x).to_degrees().rem_euclid(360.0);
                                            d.hud_text = format!(
                                                "{:.0} px · {:.0}°",
                                                delta.length() / view.object_zoom(),
                                                deg
                                            );
                                        }
                                    } else {
                                        let mut dx = p1.x - p0.x;
                                        let mut dy = p1.y - p0.y;
                                        if shift_down {
                                            let side = dx.abs().max(dy.abs());
                                            dx = side * if dx < 0.0 { -1.0 } else { 1.0 };
                                            dy = side * if dy < 0.0 { -1.0 } else { 1.0 };
                                        }
                                        let new_r = Rect::from_two_pos(p0, egui::pos2(p0.x + dx, p0.y + dy));
                                        if new_r.width() >= 10.0 && new_r.height() >= 10.0 {
                                            if d.idx == usize::MAX {
                                                let next_id =
                                                    sheetcore::canvas_sync::next_stable_textbox_id(base_tbs);
                                                let mut tb = Self::tb_build_default_shape(
                                                    kind,
                                                    next_id,
                                                    base_tbs.len() + 1,
                                                );
                                                view.set_textbox_screen_rect(&mut tb, new_r);
                                                let new_idx = base_tbs.len();
                                                preview.appended = Some((new_idx, tb));
                                                d.idx = new_idx;
                                                self.tb_select_single(Some(d.idx));
                                            } else if let Some((_, tb)) = &mut preview.appended {
                                                view.set_textbox_screen_rect(tb, new_r);
                                            }
                                            d.hud_text = format!(
                                                "{:.0} × {:.0} px",
                                                new_r.width() / view.object_zoom(),
                                                new_r.height() / view.object_zoom()
                                            );
                                        }
                                    }
                                }
                                _ => {}
                            }
                            resp.ctx
                                .data_mut(|data| data.insert_temp(drag_preview_id, preview));
                            // Preview was updated after painting earlier in this frame; trigger one
                            // immediate repaint so shapes never lag 1 frame behind when the cursor stops.
                            resp.ctx.request_repaint();
                        }
                    }
                    self.interaction.tb_drag = Some(d);
                }
            }

            // 4) 松手提交撤销栈（仅在松手时一次性合并轻量预览覆盖并落盘，消除拖拽期每帧克隆）
            if resp.drag_stopped() {
                if let Some(mut d) = self.interaction.tb_drag.take() {
                    let preview_done = resp
                        .ctx
                        .data_mut(|data| data.get_temp::<TbDragPreview>(drag_preview_id));
                    resp.ctx
                        .data_mut(|data| data.remove_temp::<TbDragPreview>(drag_preview_id));
                    if let Some(pv) = preview_done
                        && (!pv.overrides.is_empty() || pv.appended.is_some())
                    {
                        let mut next = self.wb.sheet(self.sheet_idx).textboxes.clone();
                        for (idx, tb) in pv.overrides {
                            if idx < next.len() {
                                next[idx] = tb;
                            }
                        }
                        if let Some((idx, tb)) = pv.appended {
                            if idx == next.len() {
                                next.push(tb);
                            } else if idx < next.len() {
                                next[idx] = tb;
                            }
                        }
                        self.wb.preview_sheet_textboxes_transient(self.sheet_idx, next);
                    }
                    if d.mode == 20 && d.idx == usize::MAX {
                        let kind = d
                            .draw_kind
                            .unwrap_or(sheetcore::textbox::ShapeKind::TextBox);
                        let (dw, dh) = kind.default_size_px();
                        let new_r = Rect::from_min_size(
                            d.start,
                            Vec2::new(dw * view.object_zoom(), dh * view.object_zoom()),
                        );
                        let mut next = d.before.clone();
                        let next_id = sheetcore::canvas_sync::next_stable_textbox_id(&next);
                        let mut tb = Self::tb_build_default_shape(kind, next_id, next.len() + 1);
                        view.set_textbox_screen_rect(&mut tb, new_r);
                        next.push(tb);
                        d.idx = next.len() - 1;
                        self.wb.preview_sheet_textboxes_transient(self.sheet_idx, next);
                        if self.net.is_none() {
                            self.tb_select_single(Some(d.idx));
                        }
                        chart_ui_consumed = true;
                    }
                    let was_textbox_draw = d.mode == 20
                        && d.draw_kind == Some(sheetcore::textbox::ShapeKind::TextBox)
                        && !self.interaction.tb_lock_draw_mode;
                    let created_idx = d.idx;
                    self.tb_drag_end(d);
                    if self.net.is_none()
                        && was_textbox_draw
                        && created_idx < self.wb.sheet(self.sheet_idx).textboxes.len()
                    {
                        self.tb_begin_inline_edit(created_idx);
                    }
                }
            }

            // 5) 绘制模式下单击画布：按 WPS 默认舒适尺寸落地一个形状
            if self.interaction.tb_insert && resp.clicked() && !chart_ui_consumed {
                if let Some(pos) = resp.interact_pointer_pos() {
                    let kind = self
                        .interaction
                        .tb_insert_kind
                        .unwrap_or(sheetcore::textbox::ShapeKind::TextBox);
                    if self.object_edit_allowed("插入形状") {
                        let p0 = if alt_down {
                            view.snap_screen_pos_to_grid(pos)
                        } else {
                            pos
                        };
                        let (dw, dh) = kind.default_size_px();
                        let new_r = Rect::from_min_size(p0, Vec2::new(dw * view.object_zoom(), dh * view.object_zoom()));
                        let before = self.wb.sheet(self.sheet_idx).textboxes.clone();
                        let next_id = sheetcore::canvas_sync::next_stable_textbox_id(&before);
                        let mut tb = Self::tb_build_default_shape(kind, next_id, before.len() + 1);
                        view.set_textbox_screen_rect(&mut tb, new_r);
                        let mut after = before.clone();
                        after.push(tb);
                        let idx = after.len() - 1;
                        self.tb_commit_shapes_vec(
                            &format!("插入{}", kind.label()),
                            before,
                            after,
                            Some(format!("已插入{}", kind.label())),
                        );
                        if self.net.is_none() {
                            self.tb_select_single(Some(idx));
                        }
                        if !self.interaction.tb_lock_draw_mode {
                            self.interaction.tb_insert = false;
                            self.interaction.tb_insert_kind = None;
                            if self.net.is_none() && kind == sheetcore::textbox::ShapeKind::TextBox {
                                self.tb_begin_inline_edit(idx);
                            }
                        }
                    } else {
                        self.tb_cancel_draw_mode();
                    }
                    chart_ui_consumed = true;
                }
            }

            // 6) 双击形状 → 直接在画布原地编辑文字
            if resp.double_clicked() && !chart_ui_consumed && !self.interaction.tb_insert {
                if let Some(pos) = resp.interact_pointer_pos() {
                    let tbs = &self.wb.sheet(self.sheet_idx).textboxes;
                    let hit = tb_rects.iter().rev().find_map(|&(i, r)| {
                        tbs.get(i)
                            .is_some_and(|tb| crate::shape_geometry::hit_test_shape_body(r, tb, pos))
                            .then_some(i)
                    });
                    if let Some(i) = hit {
                        self.tb_begin_inline_edit(i);
                        chart_ui_consumed = true;
                    }
                }
            }

            // 图表拖动 / 缩放（手柄优先，其次拖图表本体；松手写入可撤销历史）
            if can_begin && !chart_ui_consumed && self.interaction.tb_drag.is_none() {
                if let Some(pos) = ctx.input(|i| i.pointer.press_origin()).or(resp.interact_pointer_pos())
                    && !matches!(view.top_object(self.wb.sheet(self.sheet_idx),pos), Some((false,_))) {
                    let sh = self.wb.sheet(self.sheet_idx);
                    let mut started: Option<ChartDrag> = None;
                    if let Some(i) = self.interaction.selected_chart() {
                        if let Some(ch) = sh.charts.get(i) {
                            let r = view.chart_rect(ch);
                            if let Some(mode) = chart_handle_at(r, pos) {
                                started = Some(ChartDrag {
                                    idx: i,
                                    mode,
                                    start: pos,
                                    rect: (r.left(), r.top(), r.right(), r.bottom()),
                                    anchor: ch.anchor,
                                    placement: ch.placement,
                                    lock_aspect: ch.lock_aspect,
                                    uid: ch.uid.raw(),
                                    preview: None,
                                    hud_text: String::new(),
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
                                            placement: ch.placement,
                                            lock_aspect: ch.lock_aspect,
                                            uid: ch.uid.raw(),
                                            preview: None,
                                            hud_text: String::new(),
                                        },
                                    )
                                })
                            });
                        if let Some((i, drag)) = hit {
                            self.set_canvas_focus(crate::app_state::CanvasFocus::Chart(i));
                            started = Some(drag);
                        }
                    }
                    self.interaction.chart_drag = started.filter(|d| self.chart_edit_allowed(d.idx, "调整图表"));
                    if self.interaction.chart_drag.is_some() {
                        self.interaction.chart_ctx_menu = None;
                        self.bind_layout_drag();
                    }
                }
            }
            if resp.dragged() || resp.drag_stopped() {
                if let (Some(d), Some(pos)) = (self.interaction.chart_drag.clone(), drag_pos) {
                    let z = view.object_zoom();
                    let min_w = (sheetcore::charts::MIN_CHART_W_EMU as f32
                        / sheetcore::charts::EMU_PER_PX as f32)
                        * z;
                    let min_h = (sheetcore::charts::MIN_CHART_H_EMU as f32
                        / sheetcore::charts::EMU_PER_PX as f32)
                        * z;
                    let min_x = view.x.position(0);
                    let min_y = view.y.position(0);
                    let (ox0, oy0, ox1, oy1) = d.rect;
                    let orig_w = (ox1 - ox0).max(1.0);
                    let orig_h = (oy1 - oy0).max(1.0);
                    let orig_ratio = (orig_w / orig_h).max(0.05);
                    let dx = pos.x - d.start.x;
                    let dy = pos.y - d.start.y;
                    let (mut x0, mut y0, mut x1, mut y1) = d.rect;
                    match d.mode {
                        0 => {
                            x0 += dx;
                            x1 += dx;
                            y0 += dy;
                            y1 += dy;
                            if x0 < min_x {
                                let shift_x = min_x - x0;
                                x0 += shift_x;
                                x1 += shift_x;
                            }
                            if y0 < min_y {
                                let shift_y = min_y - y0;
                                y0 += shift_y;
                                y1 += shift_y;
                            }
                            if d.placement.is_free() && alt_down {
                                let snapped = view.snap_screen_pos_to_grid(egui::pos2(x0, y0));
                                x0 = snapped.x.max(min_x);
                                y0 = snapped.y.max(min_y);
                                x1 = x0 + orig_w;
                                y1 = y0 + orig_h;
                            }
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
                    if d.mode != 0 {
                        if d.placement.is_free() && alt_down {
                            if matches!(d.mode, 1 | 7 | 8) {
                                x0 = view.snap_screen_pos_to_grid(egui::pos2(x0, y0)).x;
                            }
                            if matches!(d.mode, 3 | 4 | 5) {
                                x1 = view.snap_screen_pos_to_grid(egui::pos2(x1, y1)).x;
                            }
                            if matches!(d.mode, 1 | 2 | 3) {
                                y0 = view.snap_screen_pos_to_grid(egui::pos2(x0, y0)).y;
                            }
                            if matches!(d.mode, 5 | 6 | 7) {
                                y1 = view.snap_screen_pos_to_grid(egui::pos2(x1, y1)).y;
                            }
                        }
                        if matches!(d.mode, 1 | 7 | 8) {
                            x0 = x0.min(x1 - min_w).max(min_x);
                        }
                        if matches!(d.mode, 3 | 4 | 5) {
                            x1 = x1.max(x0 + min_w);
                        }
                        if matches!(d.mode, 1 | 2 | 3) {
                            y0 = y0.min(y1 - min_h).max(min_y);
                        }
                        if matches!(d.mode, 5 | 6 | 7) {
                            y1 = y1.max(y0 + min_h);
                        }
                        let is_corner = matches!(d.mode, 1 | 3 | 5 | 7);
                        if d.placement.is_free() && (d.lock_aspect || (shift_down && is_corner)) {
                            if is_corner {
                                let w = (x1 - x0).max(min_w);
                                let h = (y1 - y0).max(min_h);
                                let (mut nw, mut nh) = if (w / orig_ratio) >= h {
                                    (w, w / orig_ratio)
                                } else {
                                    (h * orig_ratio, h)
                                };
                                if nw < min_w {
                                    nw = min_w;
                                    nh = nw / orig_ratio;
                                }
                                if nh < min_h {
                                    nh = min_h;
                                    nw = nh * orig_ratio;
                                }
                                match d.mode {
                                    1 => {
                                        let max_w = (ox1 - min_x).max(min_w);
                                        let max_h = (oy1 - min_y).max(min_h);
                                        if nw > max_w {
                                            nw = max_w;
                                            nh = (nw / orig_ratio).max(min_h);
                                        }
                                        if nh > max_h {
                                            nh = max_h;
                                            nw = (nh * orig_ratio).max(min_w);
                                        }
                                        x0 = ox1 - nw;
                                        x1 = ox1;
                                        y0 = oy1 - nh;
                                        y1 = oy1;
                                    }
                                    3 => {
                                        let max_h = (oy1 - min_y).max(min_h);
                                        if nh > max_h {
                                            nh = max_h;
                                            nw = (nh * orig_ratio).max(min_w);
                                        }
                                        x0 = ox0;
                                        x1 = ox0 + nw;
                                        y0 = oy1 - nh;
                                        y1 = oy1;
                                    }
                                    5 => {
                                        x0 = ox0;
                                        x1 = ox0 + nw;
                                        y0 = oy0;
                                        y1 = oy0 + nh;
                                    }
                                    _ => {
                                        let max_w = (ox1 - min_x).max(min_w);
                                        if nw > max_w {
                                            nw = max_w;
                                            nh = (nw / orig_ratio).max(min_h);
                                        }
                                        x0 = ox1 - nw;
                                        x1 = ox1;
                                        y0 = oy0;
                                        y1 = oy0 + nh;
                                    }
                                }
                            } else if matches!(d.mode, 4 | 8) {
                                let nw = (x1 - x0).max(min_w);
                                let nh = (nw / orig_ratio).max(min_h);
                                y0 = oy0;
                                y1 = oy0 + nh;
                            } else {
                                let nh = (y1 - y0).max(min_h);
                                let nw = (nh * orig_ratio).max(min_w);
                                x0 = ox0;
                                x1 = ox0 + nw;
                            }
                        }
                    }
                    if x1 - x0 >= min_w - 0.5 && y1 - y0 >= min_h - 0.5 {
                        if let sheetcore::charts::ChartPlacement::FreeSize {
                            width_emu: orig_w_emu,
                            height_emu: orig_h_emu,
                            ..
                        } = d.placement
                        {
                            let (c1, mut col_off, r1, mut row_off) =
                                view.anchor_of_screen_pos(egui::pos2(x0, y0));
                            if alt_down {
                                if col_off.abs() <= sheetcore::charts::EMU_PER_PX / 2 {
                                    col_off = 0;
                                }
                                if row_off.abs() <= sheetcore::charts::EMU_PER_PX / 2 {
                                    row_off = 0;
                                }
                            }
                            let (width_emu, height_emu) = if d.mode == 0 {
                                (orig_w_emu, orig_h_emu)
                            } else {
                                (
                                    (((x1 - x0) / z) as f64
                                        * sheetcore::charts::EMU_PER_PX as f64)
                                        .round() as i64,
                                    (((y1 - y0) / z) as f64
                                        * sheetcore::charts::EMU_PER_PX as f64)
                                        .round() as i64,
                                )
                            };
                            let next_placement = sheetcore::charts::ChartPlacement::FreeSize {
                                col_off,
                                row_off,
                                width_emu,
                                height_emu,
                            }
                            .normalized();
                            let c2 = view.x.index_at(x1).max(c1.saturating_add(1)).min(16_383);
                            let r2 = view.y.index_at(y1).max(r1.saturating_add(1)).min(1_048_575);
                            let next_anchor = (r1, c1, r2, c2);
                            let (w_emu, h_emu) = match next_placement {
                                sheetcore::charts::ChartPlacement::FreeSize {
                                    width_emu,
                                    height_emu,
                                    ..
                                } => (width_emu, height_emu),
                                sheetcore::charts::ChartPlacement::CellFit => {
                                    (orig_w_emu, orig_h_emu)
                                }
                            };
                            let dim_hud = crate::chart_ui::format_chart_size_hud(
                                w_emu,
                                h_emu,
                                self.chart_studio.size_unit,
                            );
                            let hud = if d.mode == 0 {
                                format!("{} · {dim_hud}", cell_name(r1, c1))
                            } else {
                                dim_hud
                            };
                            if let Some(cur) = self.interaction.chart_drag.as_mut() {
                                cur.preview = Some((next_anchor, next_placement));
                                cur.hud_text = hud.clone();
                            }
                            self.status = format!(
                                "图表{} {hud}",
                                if d.mode == 0 { "移动" } else { "调整大小" }
                            );
                            resp.ctx.request_repaint();
                        } else {
                            let nearest_col = |x: f32| {
                                let col = view.x.index_at(x);
                                if col < 16_383
                                    && x - view.x.position(col) > view.x.end_position(col) - x
                                {
                                    col + 1
                                } else {
                                    col
                                }
                            };
                            let nearest_row = |y: f32| {
                                let row = view.y.index_at(y);
                                if row < 1_048_575
                                    && y - view.y.position(row) > view.y.end_position(row) - y
                                {
                                    row + 1
                                } else {
                                    row
                                }
                            };
                            let c1 = nearest_col(x0);
                            let r1 = nearest_row(y0);
                            let c2 = nearest_col(x1).max(c1 + 1);
                            let r2 = nearest_row(y1).max(r1 + 1);
                            let hud = format!("{}:{}", cell_name(r1, c1), cell_name(r2, c2));
                            if let Some(cur) = self.interaction.chart_drag.as_mut() {
                                cur.preview = Some((
                                    (r1, c1, r2, c2),
                                    sheetcore::charts::ChartPlacement::CellFit,
                                ));
                                cur.hud_text = hud.clone();
                            }
                            self.status = format!(
                                "图表{} {hud}",
                                if d.mode == 0 { "移动" } else { "调整大小" }
                            );
                            resp.ctx.request_repaint();
                        }
                    }
                }
            }
            if let Some(d) = &self.interaction.chart_drag
                && !d.hud_text.is_empty()
                && let Some(p) = resp.interact_pointer_pos()
            {
                super::headers::paint_resize_hud_capsule(
                    &resp.ctx,
                    "chart_drag_hud_tooltip",
                    p,
                    &d.hud_text,
                );
            }
            if resp.drag_stopped() {
                if let Some(d) = self.interaction.chart_drag.take() {
                    self.finish_chart_drag(d);
                }
            }

            // 图片拖动 / 缩放（先只读命中测试再按需仅克隆命中的单张图片；常规单元格框选零拷贝！）
            if can_begin && !chart_ui_consumed && self.interaction.chart_drag.is_none() && self.interaction.tb_drag.is_none() {
                if let Some(pos) = ctx.input(|i| i.pointer.press_origin()).or(resp.interact_pointer_pos()) {
                    let hit = hit_test_picture_drag(
                        &self.wb.sheet(self.sheet_idx).pictures,
                        self.interaction.selected_picture(),
                        view,
                        pos,
                    );
                    if let Some(hit) = hit {
                        if hit.focus_body {
                            self.set_canvas_focus(crate::app_state::CanvasFocus::Picture(hit.idx));
                        }
                        if self.object_edit_allowed("调整图片")
                            && let Some(pic) = self.wb.sheet(self.sheet_idx).pictures.get(hit.idx)
                        {
                            self.interaction.pic_drag = Some(PicDrag {
                                idx: hit.idx,
                                mode: hit.mode,
                                start: pos,
                                rect: (
                                    hit.rect.left(),
                                    hit.rect.top(),
                                    hit.rect.right(),
                                    hit.rect.bottom(),
                                ),
                                before: pic.clone(),
                                preview: None,
                            });
                            self.bind_layout_drag();
                        } else {
                            self.interaction.pic_drag = None;
                        }
                    } else {
                        self.interaction.pic_drag = None;
                    }
                }
            }
            if resp.dragged() || resp.drag_stopped() {
                if let (Some(d), Some(pos)) = (self.interaction.pic_drag.as_ref(), drag_pos) {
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
                    if d.mode == 0 || (x1 - x0 >= 24.0 && y1 - y0 >= 16.0) {
                        let screen_rect = Rect::from_min_max(egui::pos2(x0, y0), egui::pos2(x1, y1));
                        let (next_rect, offs, next_placement) =
                            view.picture_drag_result(&d.before, screen_rect, d.mode == 0);
                        let (r1, c1, _, _) = next_rect;
                        let mode = d.mode;
                        self.interaction.pic_drag.as_mut().unwrap().preview =
                            Some((next_rect, offs, next_placement));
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
            } else if let Some(d) = &self.interaction.tb_drag {
                let icon = match d.mode {
                    0 => egui::CursorIcon::Grabbing,
                    1..=8 => crate::shape_geometry::cursor_for_handle(
                        crate::shape_geometry::ShapeHandle::Resize(d.mode),
                        d.orig_rot_deg,
                    ),
                    10 => egui::CursorIcon::Grabbing,
                    11 | 12 => egui::CursorIcon::PointingHand,
                    13 | 14 | 20 => egui::CursorIcon::Crosshair,
                    _ => egui::CursorIcon::Grabbing,
                };
                ctx.set_cursor_icon(icon);
            } else if resp.hovered() && !self.chrome.dialog_modal && !self.interaction.tb_insert {
                if let Some(pos) = resp.hover_pos() {
                    let sh = self.wb.sheet(self.sheet_idx);
                    let mut shape_cursor_set = false;
                    if let Some(ti) = self.interaction.selected_shape()
                        && let Some((_, tr)) = tb_rects
                            .get(ti)
                            .filter(|(k, _)| *k == ti)
                            .or_else(|| tb_rects.iter().find(|(k, _)| *k == ti))
                        && let Some(tb) = sh.textboxes.get(ti)
                        && let Some(h) = crate::shape_geometry::hit_test_handles(*tr, tb, pos)
                    {
                        ctx.set_cursor_icon(crate::shape_geometry::cursor_for_handle(h, tb.rot_deg));
                        shape_cursor_set = true;
                    }
                    if !shape_cursor_set {
                        let over_shape = tb_rects.iter().rev().any(|&(i, r)| {
                            sh.textboxes.get(i).is_some_and(|tb| {
                                crate::shape_geometry::shape_hit_aabb(r, tb).contains(pos)
                                    && crate::shape_geometry::hit_test_shape_body(r, tb, pos)
                            })
                        });
                        if over_shape {
                            ctx.set_cursor_icon(egui::CursorIcon::Grab);
                            shape_cursor_set = true;
                        }
                    }
                    if !shape_cursor_set {
                        if let Some(ci) = self.interaction.selected_chart()
                            && let Some(ch) = sh.charts.get(ci)
                            && let Some(m) = chart_handle_at(view.chart_rect(ch), pos)
                        {
                            ctx.set_cursor_icon(handle_cursor(m));
                        } else if let Some(pi) = self.interaction.selected_picture()
                            && let Some(pic) = sh.pictures.get(pi)
                            && let Some(m) = chart_handle_at(view.picture_box(pic), pos)
                        {
                            ctx.set_cursor_icon(handle_cursor(m));
                        }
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
        use sheetcore::cell_images::calls_image_function;
        assert!(calls_image_function("=IMAGE(\"https://example.com/a.png\")"));
        assert!(calls_image_function("=_xlfn.DISPIMG(\"ID_123\",1)"));
        assert!(calls_image_function("=@_xlfn._xlws.image(B1)"));
        assert!(calls_image_function("=dispimg(\"id_1\", 1)"));
        assert!(calls_image_function("=IF(A1>0, image(B1), \"\")"));
        assert!(!calls_image_function("=SUM(A1:A1000)"));
        assert!(!calls_image_function("=VLOOKUP(A1,Sheet2!A:D,3,FALSE)"));
        assert!(!calls_image_function("=A1+B1"));
        assert!(!calls_image_function(""));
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

    #[test]
    fn deferred_textbox_and_picture_drag_hit_tests_skip_empty_cells_and_match_handles_and_bodies() {
        let mut tb = sheetcore::textbox::TextBox::default();
        tb.id = 1;
        tb.kind = sheetcore::textbox::ShapeKind::Rect;
        tb.fill = Some([240, 245, 255]);
        let tbs = vec![tb];
        let tb_rect = Rect::from_min_size(egui::pos2(120.0, 100.0), egui::vec2(160.0, 80.0));
        let tb_rects = vec![(0usize, tb_rect)];

        // Empty cell drag-start misses completely (triggers zero cloning in drag_started).
        assert_eq!(
            hit_test_textbox_drag(&tbs, &tb_rects, Some(0), egui::pos2(20.0, 20.0)),
            None
        );
        // Selected shape resize handle takes precedence over body.
        let handle_hit = hit_test_textbox_drag(&tbs, &tb_rects, Some(0), tb_rect.left_top());
        assert!(
            matches!(handle_hit, Some(TextboxDragHit::Handle { idx: 0, .. })),
            "expected handle hit at top-left corner, got {handle_hit:?}"
        );
        // Shape body hit works even when unselected.
        assert_eq!(
            hit_test_textbox_drag(&tbs, &tb_rects, None, tb_rect.center()),
            Some(TextboxDragHit::Body {
                idx: 0,
                rect: tb_rect,
            })
        );

        // Pictures: empty cell misses, body hits with focus_body=true, selected handle hits with focus_body=false.
        let sh = sheetcore::Sheet::new("PicSheet");
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 700.0));
        let header = egui::vec2(48.0, 24.0);
        let body = rect.min + header;
        let view = super::GridViewport::new(
            rect,
            header,
            body,
            (&sh.cols, &sh.rows),
            (0, 0),
            egui::Vec2::ZERO,
            egui::Vec2::ZERO,
            false,
            None,
            1.0,
        );
        let pic = sheetcore::pic::Picture {
            rect: (2, 2, 6, 5),
            off: [0; 4],
            part: "xl/media/image1.png".into(),
            data: None,
            ext: "png".into(),
            name: "Picture 1".into(),
            rot_deg: 0.0,
            crop: [0.0; 4],
            ..Default::default()
        };
        let pic_rect = view.picture_rect(&pic);
        let pics = vec![pic];

        assert_eq!(
            hit_test_picture_drag(&pics, Some(0), &view, egui::pos2(55.0, 30.0)),
            None,
            "dragging an empty cell outside picture must return None"
        );
        let pic_body = hit_test_picture_drag(&pics, None, &view, pic_rect.center());
        assert_eq!(
            pic_body,
            Some(PictureDragHit {
                idx: 0,
                mode: 0,
                rect: pic_rect,
                focus_body: true,
            })
        );
        let pic_handle = hit_test_picture_drag(&pics, Some(0), &view, pic_rect.left_top());
        assert_eq!(
            pic_handle,
            Some(PictureDragHit {
                idx: 0,
                mode: 1,
                rect: pic_rect,
                focus_body: false,
            })
        );
    }

    #[test]
    fn canvas_galley_and_pivot_field_caches_hit_and_invalidate_on_edits() {
        let _env = crate::test_env::TestEnv::new("canvas_galley_and_pivot_cache");
        let ctx = egui::Context::default();

        // 1) Galley cache hits on repeated frames and invalidates on text or width change.
        let _ = ctx.run(Default::default(), |ctx| {
            let painter = ctx.layer_painter(egui::LayerId::background());
            let font = FontId::proportional(13.0);
            let col = Color32::BLACK;
            let c0 = read_canvas_counters();
            let g1 = cached_canvas_galley(
                &painter,
                "Budget Note",
                font.clone(),
                col,
                false,
                false,
                false,
                0,
                true,
                180.0,
                false,
            );
            let g2 = cached_canvas_galley(
                &painter,
                "Budget Note",
                font.clone(),
                col,
                false,
                false,
                false,
                0,
                true,
                180.0,
                false,
            );
            let c1 = read_canvas_counters();
            assert!(std::sync::Arc::ptr_eq(&g1, &g2));
            assert_eq!(c1.galley_builds, c0.galley_builds + 1);

            // Text edit invalidates galley cache.
            let g3 = cached_canvas_galley(
                &painter,
                "Budget Note (Final)",
                font,
                col,
                false,
                false,
                false,
                0,
                true,
                180.0,
                false,
            );
            let c2 = read_canvas_counters();
            assert!(!std::sync::Arc::ptr_eq(&g1, &g3));
            assert_eq!(c2.galley_builds, c1.galley_builds + 1);
        });

        // 2) Pivot field names cache hits while sheet unchanged and invalidates on header edit.
        let mut sh = sheetcore::Sheet::new("Sales");
        let text_cell = |s: &str| sheetcore::Cell {
            value: sheetcore::Value::text(s),
            formula: None,
        };
        sh.set(0, 0, text_cell("Region"));
        sh.set(0, 1, text_cell("Amount"));
        sh.set(1, 0, text_cell("North"));
        sh.set(
            1,
            1,
            sheetcore::Cell {
                value: sheetcore::Value::parse_input("100"),
                formula: None,
            },
        );
        let src = (0, 0, 1, 1);

        let c0 = read_canvas_counters();
        let n1 = cached_pivot_source_field_names(&sh, src);
        let n2 = cached_pivot_source_field_names(&sh, src);
        let c1 = read_canvas_counters();
        assert!(std::sync::Arc::ptr_eq(&n1, &n2));
        assert_eq!(*n1, vec!["Region".to_string(), "Amount".to_string()]);
        assert_eq!(c1.pivot_field_builds, c0.pivot_field_builds + 1);

        // Editing header cell bumps cell_revision and invalidates cache.
        sh.set(0, 0, text_cell("Area"));
        let n3 = cached_pivot_source_field_names(&sh, src);
        let c2 = read_canvas_counters();
        assert!(!std::sync::Arc::ptr_eq(&n1, &n3));
        assert_eq!(*n3, vec!["Area".to_string(), "Amount".to_string()]);
        assert_eq!(c2.pivot_field_builds, c1.pivot_field_builds + 1);
    }

    fn chart_source_color_variants(base: Color32) -> [Color32; 2] {
        let dark = if base == crate::chart_ui::CHART_SOURCE_VAL_COLOR {
            Color32::from_rgb(96, 165, 250)
        } else if base == crate::chart_ui::CHART_SOURCE_CAT_COLOR {
            Color32::from_rgb(167, 139, 250)
        } else if base == crate::chart_ui::CHART_SOURCE_NAME_COLOR {
            Color32::from_rgb(52, 211, 153)
        } else {
            Color32::from_rgb(251, 191, 36)
        };
        [base, dark]
    }

    fn collect_colored_rect_shapes(
        shapes: &[egui::epaint::ClippedShape],
        target_rgb: Color32,
    ) -> Vec<(Rect, Rect, bool)> {
        let variants = chart_source_color_variants(target_rgb);
        let matches_rgb = |c: Color32| {
            c.a() > 0 && variants.iter().any(|t| c.r() == t.r() && c.g() == t.g() && c.b() == t.b())
        };
        fn visit(
            clip: Rect,
            shape: &egui::Shape,
            matches_rgb: &dyn Fn(Color32) -> bool,
            out: &mut Vec<(Rect, Rect, bool)>,
        ) {
            match shape {
                egui::Shape::Rect(rs) => {
                    let fill_match = matches_rgb(rs.fill);
                    let stroke_match = rs.stroke.width > 0.0 && matches_rgb(rs.stroke.color);
                    if fill_match || stroke_match {
                        let is_border = stroke_match || rs.fill.a() == 255;
                        out.push((clip, rs.rect, is_border));
                    }
                }
                egui::Shape::Vec(list) => {
                    for s in list {
                        visit(clip, s, matches_rgb, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        for cs in shapes {
            visit(cs.clip_rect, &cs.shape, &matches_rgb, &mut out);
        }
        out
    }

    #[test]
    fn chart_source_highlight_clips_below_frozen_rows_and_keeps_last_frozen_header_visible() {
        let _env = crate::test_env::TestEnv::new("chart_src_hl_frozen_rows");
        let ctx = egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.app.prefs.theme = crate::theme::AppTheme::Light as u8;
        {
            let sh = app.wb.sheet_mut(0);
            sh.freeze = Some((5, 0));
            sh.set(4, 6, sheetcore::Cell { value: sheetcore::Value::text("备注"), formula: None });
            for r in 5..=15u32 {
                sh.set(
                    r,
                    0,
                    sheetcore::Cell {
                        value: sheetcore::Value::text(format!("D{:03}", r - 4)),
                        formula: None,
                    },
                );
                sh.set(
                    r,
                    6,
                    sheetcore::Cell {
                        value: sheetcore::Value::Number((r - 4) as f64 * 10.0),
                        formula: None,
                    },
                );
            }
            let mut ch = sheetcore::charts::Chart::default();
            ch.kind = sheetcore::charts::ChartKind::Column;
            ch.anchor = (1, 9, 15, 15);
            ch.series.push(sheetcore::charts::Series {
                name: "备注".into(),
                name_ref: "Sheet1!$G$5".into(),
                cat_ref: "Sheet1!$A$6:$A$16".into(),
                val_ref: "Sheet1!$G$6:$G$16".into(),
                ..Default::default()
            });
            sh.charts.push(ch);
        }
        app.set_canvas_focus(crate::app_state::CanvasFocus::Chart(0));

        let (cols, rows) = {
            let sh = app.wb.sheet(0);
            (sh.cols.clone(), sh.rows.clone())
        };
        let row_h = rows.size(0);
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1200.0, 720.0));
        let header = egui::vec2(48.0, 24.0);
        let body_y = rect.top() + header.y + rows.pos(5);
        let row5_top = rect.top() + header.y + rows.pos(4);

        // 1) 正文向上滚动 4 行（第 6-9 行滚到冻结行 1-5 后方）：
        //    G6:G16 / A6:A16 高亮必须严格裁在 body_y 以下，绝不浮于冻结区；
        //    位于冻结末行第 5 行的系列名 G5 高亮必须完整可见，不得因 position(5) 反转消失。
        let scroll_4 = egui::vec2(0.0, 4.0 * row_h);
        let raw = egui::RawInput {
            screen_rect: Some(rect),
            ..Default::default()
        };
        let out = ctx.run(raw.clone(), |ctx| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ctx, |ui| {
                    let (_, painter) = ui.allocate_painter(rect.size(), egui::Sense::hover());
                    let view = super::GridViewport::new(
                        rect,
                        header,
                        egui::pos2(rect.left() + header.x, body_y),
                        (&cols, &rows),
                        (5, 0),
                        scroll_4,
                        egui::Vec2::ZERO,
                        false,
                        None,
                        1.0,
                    );
                    let clip = Rect::from_min_max(
                        egui::pos2(rect.left() + header.x, rect.top() + header.y),
                        rect.max,
                    )
                    .intersect(painter.clip_rect());
                    app.paint_selected_chart_source_highlight(&painter, &|r| {
                        super::selection_quads(&view, clip, r)
                    });
                });
        });

        let val_shapes = collect_colored_rect_shapes(&out.shapes, crate::chart_ui::CHART_SOURCE_VAL_COLOR);
        assert!(!val_shapes.is_empty(), "visible tail of G6:G16 must render below freeze line");
        for &(c, r, is_border) in &val_shapes {
            assert!(
                c.top() >= body_y - 0.5 && r.top() >= body_y - 0.5,
                "body val_ref highlight must never float above freeze line body_y={body_y}: clip={c:?} rect={r:?}"
            );
            if is_border && r.width() > 10.0 {
                // Only the bottom edge (row 16) should be a wide horizontal border; scrolled-out top edge must not draw at body_y.
                assert!(
                    r.top() > body_y + row_h,
                    "scrolled-out top border must not appear on freeze line: {r:?}"
                );
            }
        }

        let cat_shapes = collect_colored_rect_shapes(&out.shapes, crate::chart_ui::CHART_SOURCE_CAT_COLOR);
        assert!(!cat_shapes.is_empty(), "visible tail of A6:A16 must render below freeze line");
        for &(c, r, _) in &cat_shapes {
            assert!(
                c.top() >= body_y - 0.5 && r.top() >= body_y - 0.5,
                "body cat_ref highlight must never float above freeze line body_y={body_y}: clip={c:?} rect={r:?}"
            );
        }

        let name_shapes = collect_colored_rect_shapes(&out.shapes, crate::chart_ui::CHART_SOURCE_NAME_COLOR);
        assert!(
            !name_shapes.is_empty(),
            "last frozen row series name_ref (G5) must stay visible when body is scrolled"
        );
        for &(c, r, _) in &name_shapes {
            assert!(
                c.bottom() <= body_y + 0.5 && r.top() >= row5_top - 0.5 && r.bottom() <= body_y + 0.5,
                "frozen name_ref (G5) must stay inside frozen row 5 [{row5_top}..{body_y}]: clip={c:?} rect={r:?}"
            );
            assert!(
                (r.height() - row_h).abs() <= 1.0,
                "G5 highlight should span full row 5 height {row_h}, got {r:?}"
            );
        }

        // 2) 正文继续向下滚动，使 G6:G16 / A6:A16 全部滚出冻结线后方：正文高亮必须完全消失，G5 仍在冻结区显示。
        let scroll_past = egui::vec2(0.0, 12.0 * row_h);
        let out_past = ctx.run(raw.clone(), |ctx| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ctx, |ui| {
                    let (_, painter) = ui.allocate_painter(rect.size(), egui::Sense::hover());
                    let view = super::GridViewport::new(
                        rect,
                        header,
                        egui::pos2(rect.left() + header.x, body_y),
                        (&cols, &rows),
                        (5, 0),
                        scroll_past,
                        egui::Vec2::ZERO,
                        false,
                        None,
                        1.0,
                    );
                    let clip = Rect::from_min_max(
                        egui::pos2(rect.left() + header.x, rect.top() + header.y),
                        rect.max,
                    )
                    .intersect(painter.clip_rect());
                    app.paint_selected_chart_source_highlight(&painter, &|r| {
                        super::selection_quads(&view, clip, r)
                    });
                });
        });
        assert!(
            collect_colored_rect_shapes(&out_past.shapes, crate::chart_ui::CHART_SOURCE_VAL_COLOR).is_empty(),
            "fully scrolled-out G6:G16 must emit zero shapes above freeze line"
        );
        assert!(
            collect_colored_rect_shapes(&out_past.shapes, crate::chart_ui::CHART_SOURCE_CAT_COLOR).is_empty(),
            "fully scrolled-out A6:A16 must emit zero shapes above freeze line"
        );
        assert!(
            !collect_colored_rect_shapes(&out_past.shapes, crate::chart_ui::CHART_SOURCE_NAME_COLOR).is_empty(),
            "frozen G5 name_ref must remain visible even when body data scrolled away"
        );

        // 3) 端到端通过完整 draw_grid_pane 验证：正文高亮绝不穿透冻结线，冻结行系列名照常绘制。
        //    按 G 列横向区间过滤，排除图表卡片自身（位于 J..P 列）和 A1 选区边框的同色绘制元素。
        app.doc.view.scroll = scroll_4;
        let out_e2e = ctx.run(raw, |ctx| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ctx, |ui| {
                    app.draw_grid_pane(ui, ctx, false);
                });
        });
        let snap = app.interaction.last_grid_hit.as_ref().expect("grid hit snapshot");
        let e2e_body_y = snap.body.y;
        let col_g_x0 = snap.rect.left() + snap.header.x + cols.pos(6);
        let col_g_x1 = col_g_x0 + cols.size(6);
        let in_col_g = |r: Rect| r.right() > col_g_x0 + 0.5 && r.left() < col_g_x1 - 0.5;
        let e2e_vals: Vec<_> = collect_colored_rect_shapes(
            &out_e2e.shapes,
            crate::chart_ui::CHART_SOURCE_VAL_COLOR,
        )
        .into_iter()
        .filter(|&(_, r, _)| in_col_g(r))
        .collect();
        assert!(!e2e_vals.is_empty(), "end-to-end draw_grid_pane must paint chart source val highlight in col G");
        for &(c, r, _) in &e2e_vals {
            assert!(
                c.top() >= e2e_body_y - 0.5 && r.top() >= e2e_body_y - 0.5,
                "end-to-end body chart highlight leaked above freeze line {e2e_body_y}: clip={c:?} rect={r:?}"
            );
        }
        let e2e_names: Vec<_> = collect_colored_rect_shapes(
            &out_e2e.shapes,
            crate::chart_ui::CHART_SOURCE_NAME_COLOR,
        )
        .into_iter()
        .filter(|&(_, r, _)| in_col_g(r))
        .collect();
        assert!(!e2e_names.is_empty(), "end-to-end draw_grid_pane must paint frozen G5 name highlight");
        assert!(
            e2e_names.iter().all(|&(c, r, _)| c.bottom() <= e2e_body_y + 0.5 && r.bottom() <= e2e_body_y + 0.5),
            "end-to-end frozen G5 name highlight must stay inside frozen pane: {e2e_names:?}"
        );
    }

    #[test]
    fn chart_source_highlight_clips_frozen_cols_cross_freeze_ranges_and_split_panes() {
        let _env = crate::test_env::TestEnv::new("chart_src_hl_frozen_cols_and_split");
        let ctx = egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.app.prefs.theme = crate::theme::AppTheme::Light as u8;
        {
            let sh = app.wb.sheet_mut(0);
            sh.freeze = Some((5, 2));
            let mut ch = sheetcore::charts::Chart::default();
            ch.kind = sheetcore::charts::ChartKind::Column;
            ch.anchor = (1, 10, 12, 15);
            ch.series.push(sheetcore::charts::Series {
                name: "S1".into(),
                // 跨行列冻结线：B4:D16（行 3..=15 跨 fy=5，列 1..=3 跨 fx=2）
                cat_ref: "Sheet1!$B$4:$D$16".into(),
                // 纯正文区：D6:G16，滚动后部分被左侧冻结列与上方冻结行遮挡
                val_ref: "Sheet1!$D$6:$G$16".into(),
                ..Default::default()
            });
            sh.charts.push(ch);
        }
        app.set_canvas_focus(crate::app_state::CanvasFocus::Chart(0));

        let (cols, rows) = {
            let sh = app.wb.sheet(0);
            (sh.cols.clone(), sh.rows.clone())
        };
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1200.0, 720.0));
        let header = egui::vec2(48.0, 24.0);
        let body_x = rect.left() + header.x + cols.pos(2);
        let body_y = rect.top() + header.y + rows.pos(5);
        let raw = egui::RawInput {
            screen_rect: Some(rect),
            ..Default::default()
        };

        // 1) 行列双向冻结 + 双向滚动：
        //    - 纯正文区 D6:G16 不得穿透左侧冻结列 body_x 或上方冻结行 body_y；
        //    - 跨冻结线 B4:D16 拆成独立象限且不得在冻结接缝 body_x / body_y 上绘制内边框。
        let scroll_xy = egui::vec2(cols.size(2) * 1.5, rows.size(0) * 4.0);
        let out_freeze = ctx.run(raw.clone(), |ctx| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ctx, |ui| {
                    let (_, painter) = ui.allocate_painter(rect.size(), egui::Sense::hover());
                    let view = super::GridViewport::new(
                        rect,
                        header,
                        egui::pos2(body_x, body_y),
                        (&cols, &rows),
                        (5, 2),
                        scroll_xy,
                        egui::Vec2::ZERO,
                        false,
                        None,
                        1.0,
                    );
                    let clip = Rect::from_min_max(
                        egui::pos2(rect.left() + header.x, rect.top() + header.y),
                        rect.max,
                    )
                    .intersect(painter.clip_rect());
                    app.paint_selected_chart_source_highlight(&painter, &|r| {
                        super::selection_quads(&view, clip, r)
                    });
                });
        });

        let val_shapes = collect_colored_rect_shapes(&out_freeze.shapes, crate::chart_ui::CHART_SOURCE_VAL_COLOR);
        assert!(!val_shapes.is_empty(), "partially scrolled body val_ref must remain visible");
        for &(c, r, _) in &val_shapes {
            assert!(
                c.left() >= body_x - 0.5 && r.left() >= body_x - 0.5,
                "body val_ref leaked into frozen cols left of body_x={body_x}: clip={c:?} rect={r:?}"
            );
            assert!(
                c.top() >= body_y - 0.5 && r.top() >= body_y - 0.5,
                "body val_ref leaked into frozen rows above body_y={body_y}: clip={c:?} rect={r:?}"
            );
        }

        let cat_shapes = collect_colored_rect_shapes(&out_freeze.shapes, crate::chart_ui::CHART_SOURCE_CAT_COLOR);
        let has_top_left = cat_shapes.iter().any(|&(c, _, _)| c.right() <= body_x + 0.5 && c.bottom() <= body_y + 0.5);
        let has_top_right = cat_shapes.iter().any(|&(c, _, _)| c.left() >= body_x - 0.5 && c.bottom() <= body_y + 0.5);
        let has_bot_left = cat_shapes.iter().any(|&(c, _, _)| c.right() <= body_x + 0.5 && c.top() >= body_y - 0.5);
        let has_bot_right = cat_shapes.iter().any(|&(c, _, _)| c.left() >= body_x - 0.5 && c.top() >= body_y - 0.5);
        assert!(
            has_top_left && has_top_right && has_bot_left && has_bot_right,
            "cross-freeze B4:D16 must split across all 4 quadrants: {cat_shapes:?}"
        );
        for &(c, r, is_border) in &cat_shapes {
            let crosses_x = c.left() < body_x - 0.5 && c.right() > body_x + 0.5;
            let crosses_y = c.top() < body_y - 0.5 && c.bottom() > body_y + 0.5;
            assert!(!crosses_x && !crosses_y, "quad clip must never span across freeze seam: {c:?}");
            if is_border && r.width() > 10.0 && r.height() <= 3.0 {
                assert!(
                    (r.top() - body_y).abs() > 2.5 && (r.bottom() - body_y).abs() > 2.5,
                    "cross-freeze range must not draw interior horizontal seam border at body_y={body_y}: {r:?}"
                );
            }
            if is_border && r.height() > 10.0 && r.width() <= 3.0 {
                assert!(
                    (r.left() - body_x).abs() > 2.5 && (r.right() - body_x).abs() > 2.5,
                    "cross-freeze range must not draw interior vertical seam border at body_x={body_x}: {r:?}"
                );
            }
        }

        // 2) 独立滚动拆分窗格（split_panes）：各象限裁剪必须避开 5px 拆分条，滚动主窗格不得穿透到左上拆分窗格。
        let split_left = (body_x - 2.5).round();
        let split_right = split_left + 5.0;
        let split_top = (body_y - 2.5).round();
        let split_bot = split_top + 5.0;
        let out_split = ctx.run(raw, |ctx| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ctx, |ui| {
                    let (_, painter) = ui.allocate_painter(rect.size(), egui::Sense::hover());
                    let view = super::GridViewport::new(
                        rect,
                        header,
                        egui::pos2(body_x, body_y),
                        (&cols, &rows),
                        (5, 2),
                        scroll_xy,
                        egui::Vec2::ZERO,
                        true,
                        None,
                        1.0,
                    );
                    let clip = Rect::from_min_max(
                        egui::pos2(rect.left() + header.x, rect.top() + header.y),
                        rect.max,
                    )
                    .intersect(painter.clip_rect());
                    app.paint_selected_chart_source_highlight(&painter, &|r| {
                        super::selection_quads(&view, clip, r)
                    });
                });
        });

        let split_vals = collect_colored_rect_shapes(&out_split.shapes, crate::chart_ui::CHART_SOURCE_VAL_COLOR);
        assert!(!split_vals.is_empty(), "split-pane chart val_ref must render in visible bottom-right pane");
        for &(c, r, _) in &split_vals {
            assert!(
                r.right() <= split_left + 0.5 || r.left() >= split_right - 0.5,
                "split-pane highlight must not paint over vertical split bar [{split_left}..{split_right}]: {r:?}"
            );
            assert!(
                r.bottom() <= split_top + 0.5 || r.top() >= split_bot - 0.5,
                "split-pane highlight must not paint over horizontal split bar [{split_top}..{split_bot}]: {r:?}"
            );
            // In top/left split panes (split_scroll == 0), rows 0..4 and cols 0..1 are shown,
            // so D6:G16 (row>=5, col>=3) must stay strictly inside the bottom-right pane.
            assert!(
                c.left() >= split_right - 0.5 && c.top() >= split_bot - 0.5,
                "D6:G16 must stay in bottom-right split pane when top/left split panes show A1:B5: clip={c:?} rect={r:?}"
            );
        }
    }

    #[test]
    fn rotated_picture_cull_rect_covers_corners_protruding_into_viewport() {
        // Tall 20x100 picture sitting just outside the right edge of clip=[0..100, 0..200].
        // Unrotated left=110 does NOT intersect clip, but rotated 90 deg CW around center (120, 100)
        // it spans x=[70..170], protruding 30px into the viewport!
        let clip = Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(100.0, 200.0));
        let rect = Rect::from_min_size(egui::pos2(110.0, 50.0), egui::vec2(20.0, 100.0));
        assert!(!picture_cull_rect(rect, 0.0).intersects(clip));
        let rot90 = picture_cull_rect(rect, 90.0);
        assert!(rot90.intersects(clip), "90 deg rotated picture must not be culled: {rot90:?}");
        assert!((rot90.left() - 70.0).abs() < 0.05 && (rot90.right() - 170.0).abs() < 0.05);
        assert!((rot90.top() - 90.0).abs() < 0.05 && (rot90.bottom() - 110.0).abs() < 0.05);

        // 45 deg rotation expands both axes to (w + h) * sqrt(2) / 2.
        let rot45 = picture_cull_rect(rect, 45.0);
        let expected_span = (20.0 + 100.0) * std::f32::consts::FRAC_1_SQRT_2;
        assert!((rot45.width() - expected_span).abs() < 0.1);
        assert!((rot45.height() - expected_span).abs() < 0.1);
        assert!(rot45.intersects(clip));
    }

    #[test]
    fn build_picture_mesh_flips_uvs_and_rotates_vertices_consistently() {
        let rect = Rect::from_min_size(egui::pos2(100.0, 200.0), egui::vec2(80.0, 40.0));
        let crop = [0.1, 0.2, 0.15, 0.05]; // u=[0.1..0.85], v=[0.2..0.95]
        let tid = egui::TextureId::default();

        // flip_h swaps u0 <-> u1, keeps v0/v1 and vertex positions intact.
        let mh = build_picture_mesh(tid, rect, crop, 0.0, true, false);
        assert_eq!(mh.vertices.len(), 4);
        assert_eq!(mh.indices, vec![0, 1, 2, 0, 2, 3]);
        assert!((mh.vertices[0].uv.x - 0.85).abs() < 1e-5 && (mh.vertices[0].uv.y - 0.2).abs() < 1e-5);
        assert!((mh.vertices[1].uv.x - 0.10).abs() < 1e-5 && (mh.vertices[1].uv.y - 0.2).abs() < 1e-5);
        assert!((mh.vertices[2].uv.x - 0.10).abs() < 1e-5 && (mh.vertices[2].uv.y - 0.95).abs() < 1e-5);
        assert!((mh.vertices[3].uv.x - 0.85).abs() < 1e-5 && (mh.vertices[3].uv.y - 0.95).abs() < 1e-5);

        // flip_v swaps v0 <-> v1, keeps u0/u1 intact.
        let mv = build_picture_mesh(tid, rect, crop, 0.0, false, true);
        assert!((mv.vertices[0].uv.x - 0.10).abs() < 1e-5 && (mv.vertices[0].uv.y - 0.95).abs() < 1e-5);
        assert!((mv.vertices[2].uv.x - 0.85).abs() < 1e-5 && (mv.vertices[2].uv.y - 0.20).abs() < 1e-5);

        // Combined flip_h + flip_v + 90 deg CW rotation: local left_top (100,200) rotates around
        // center (140,220) by 90 deg CW -> (140 - (-20), 220 + (-40)) = (160, 180) with uv=(0.85, 0.95).
        let mhv = build_picture_mesh(tid, rect, crop, 90.0, true, true);
        assert!((mhv.vertices[0].pos.x - 160.0).abs() < 0.05 && (mhv.vertices[0].pos.y - 180.0).abs() < 0.05);
        assert!((mhv.vertices[0].uv.x - 0.85).abs() < 1e-5 && (mhv.vertices[0].uv.y - 0.95).abs() < 1e-5);
    }
}

#[cfg(test)]
mod m5p2c_q;
