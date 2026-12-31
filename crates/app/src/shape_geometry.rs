//! 矢量形状几何渲染、命中测试、旋转缩放、黄色变形控制点与智能吸附引擎（对标 WPS 绘图引擎）。
//!
//! 本模块为纯几何/渲染层（零 `SheetApp` 反向依赖），统一服务于：
//! - 画布上全部 52 种 WPS 矢量形状的渲染（支持凹多边形耳切三角化、圆环带状填充、旋转、翻转、虚线、始末端箭头、透明填充、阴影）；
//! - 形状库与功能区微缩矢量图标绘制；
//! - 旋转坐标系下的 8 向缩放手柄（含 Shift 锁纵横比、Ctrl 中心缩放、越界自动翻转）、顶部旋转手柄、线条双端点手柄、黄色菱形变形手柄；
//! - 智能对齐参考线（Magnetic Snap Guides）。

use eframe::egui::{self, Color32, Pos2, Rect, Stroke, Vec2};
use sheetcore::textbox::{ShapeArrowEnd, ShapeKind, ShapeLineDash, TextBox};
use std::f32::consts::{FRAC_PI_2, PI};
pub(crate) use sheetcore::shape_path::ShapeFrame;
use sheetcore::shape_path::{build_primitives, ShapePrimitive, arc_points, triangulate_simple_polygon};
#[cfg(test)]
use sheetcore::shape_path::star_local;

/// 形状交互手柄命中结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ShapeHandle {
    /// 8 向边框缩放手柄：1=NW, 2=N, 3=NE, 4=E, 5=SE, 6=S, 7=SW, 8=W
    Resize(u8),
    /// 顶部旋转手柄
    Rotate,
    /// 黄色变形控制点（0 = adj1 / 标注双轴，1 = adj2）
    Adjust(u8),
    /// 线条/连接符起点手柄
    LineHead,
    /// 线条/连接符终点手柄
    LineTail,
}

/// 单个黄色变形控制点的屏幕位置与槽位索引。
#[derive(Clone, Copy, Debug)]
pub(crate) struct AdjHandlePoint {
    pub slot: u8,
    pub pos: Pos2,
}


fn paint_filled_polygon(painter: &egui::Painter, pts: &[Pos2], color: Color32) {
    if pts.len() < 3 || color.a() == 0 {
        return;
    }
    let tris = triangulate_simple_polygon(pts);
    if tris.is_empty() {
        return;
    }
    let mut mesh = egui::Mesh::default();
    mesh.vertices.reserve(pts.len());
    for &pos in pts {
        mesh.vertices.push(egui::epaint::Vertex {
            pos,
            uv: egui::epaint::WHITE_UV,
            color,
        });
    }
    mesh.indices.reserve(tris.len() * 3);
    for [a, b, c] in tris {
        mesh.indices.push(a);
        mesh.indices.push(b);
        mesh.indices.push(c);
    }
    painter.add(egui::Shape::mesh(mesh));
}

fn paint_filled_ring(painter: &egui::Painter, outer: &[Pos2], inner: &[Pos2], color: Color32) {
    let n = outer.len().min(inner.len());
    if n < 3 || color.a() == 0 {
        return;
    }
    let mut mesh = egui::Mesh::default();
    mesh.vertices.reserve(n * 2);
    for i in 0..n {
        mesh.vertices.push(egui::epaint::Vertex {
            pos: outer[i],
            uv: egui::epaint::WHITE_UV,
            color,
        });
        mesh.vertices.push(egui::epaint::Vertex {
            pos: inner[i],
            uv: egui::epaint::WHITE_UV,
            color,
        });
    }
    mesh.indices.reserve(n * 6);
    for i in 0..n {
        let j = (i + 1) % n;
        let o0 = (i * 2) as u32;
        let i0 = o0 + 1;
        let o1 = (j * 2) as u32;
        let i1 = o1 + 1;
        mesh.indices.extend_from_slice(&[o0, o1, i1, o0, i1, i0]);
    }
    painter.add(egui::Shape::mesh(mesh));
}

fn dash_pattern(dash: ShapeLineDash, width: f32) -> &'static [f32] {
    let _ = width;
    match dash {
        ShapeLineDash::Solid => &[],
        ShapeLineDash::Dash => &[5.0, 3.0],
        ShapeLineDash::Dot => &[1.5, 2.5],
        ShapeLineDash::DashDot => &[6.0, 2.5, 1.5, 2.5],
        ShapeLineDash::LongDash => &[10.0, 3.5],
    }
}

fn paint_stroked_path(
    painter: &egui::Painter,
    pts: &[Pos2],
    closed: bool,
    stroke: Stroke,
    dash: ShapeLineDash,
) {
    if pts.len() < 2 || stroke.width <= 0.0 || stroke.color.a() == 0 {
        return;
    }
    if dash == ShapeLineDash::Solid {
        if closed {
            painter.add(egui::Shape::closed_line(pts.to_vec(), stroke));
        } else {
            painter.add(egui::Shape::line(pts.to_vec(), stroke));
        }
        return;
    }
    let scale = stroke.width.clamp(1.0, 4.0);
    let pat = dash_pattern(dash, stroke.width);
    if pat.is_empty() {
        return;
    }
    let seg_count = if closed { pts.len() } else { pts.len() - 1 };
    let width = |i: usize| f64::from(pat[i] * scale);
    let period: f64 = (0..pat.len()).map(width).sum();
    let clip = painter.clip_rect().expand(stroke.width);
    let mut phase = 0.0;
    for s in 0..seg_count {
        let a = pts[s];
        let b = pts[(s + 1) % pts.len()];
        let (dx, dy) = (f64::from(b.x) - f64::from(a.x), f64::from(b.y) - f64::from(a.y));
        let length = dx.hypot(dy);
        if !length.is_finite() || length <= 1e-3 {
            continue;
        }
        let (ux, uy) = (dx / length, dy / length);
        let (mut lo, mut hi) = (0.0_f64, length);
        for (position, dir, min, max) in [
            (a.x, ux, clip.left(), clip.right()),
            (a.y, uy, clip.top(), clip.bottom()),
        ] {
            if dir == 0.0 {
                if position < min || position > max {
                    hi = 0.;
                }
                continue;
            }
            let m = (f64::from(min) - f64::from(position)) / dir;
            let n = (f64::from(max) - f64::from(position)) / dir;
            lo = lo.max(m.min(n));
            hi = hi.min(m.max(n));
        }
        // Skip entire pattern cycles outside the viewport, carrying the full
        // path length (including invisible segments) across every corner.
        let mut offset = (phase + lo).rem_euclid(period);
        phase = (phase + length).rem_euclid(period);
        if hi <= lo {
            continue;
        }
        let mut i = 0;
        while i + 1 < pat.len() && offset >= width(i) {
            offset -= width(i);
            i += 1;
        }
        let point = |t: f64| Pos2::new(
            ux.mul_add(t, f64::from(a.x)) as f32,
            uy.mul_add(t, f64::from(a.y)) as f32,
        );
        let mut t = lo;
        while t < hi {
            let end = (t + (width(i) - offset)).min(hi);
            if end <= t {
                break;
            }
            if i % 2 == 0 && end - t > 0.1 {
                painter.line_segment([point(t), point(end)], stroke);
            }
            t = end;
            offset = 0.0;
            i = (i + 1) % pat.len();
        }
    }
}

pub(crate) fn paint_arrow_end(
    painter: &egui::Painter,
    tip: Pos2,
    from: Pos2,
    kind: ShapeArrowEnd,
    color: Color32,
    width: f32,
) {
    if kind == ShapeArrowEnd::None || color.a() == 0 {
        return;
    }
    let dir = tip - from;
    let len = dir.length();
    if len <= 1.5 {
        return;
    }
    let u = dir / len;
    let perp = Vec2::new(-u.y, u.x);
    let sz = (6.5 + width * 2.1).min(len * 0.48).max(4.5);
    let half_w = sz * 0.52;
    match kind {
        ShapeArrowEnd::None => {}
        ShapeArrowEnd::Triangle => {
            let base = tip - u * sz;
            let tri = [tip, base + perp * half_w, base - perp * half_w];
            paint_filled_polygon(painter, &tri, color);
        }
        ShapeArrowEnd::Stealth => {
            let base = tip - u * (sz * 1.15);
            let notch = tip - u * (sz * 0.72);
            let poly = [tip, base + perp * half_w, notch, base - perp * half_w];
            paint_filled_polygon(painter, &poly, color);
        }
        ShapeArrowEnd::Open => {
            let base = tip - u * sz;
            let st = Stroke::new(width.max(1.5), color);
            painter.line_segment([base + perp * half_w, tip], st);
            painter.line_segment([base - perp * half_w, tip], st);
        }
        ShapeArrowEnd::Oval => {
            let r = (2.6 + width * 0.9).min(len * 0.25);
            painter.circle_filled(tip - u * (r * 0.5), r, color);
        }
        ShapeArrowEnd::Diamond => {
            let half = sz * 0.55;
            let mid = tip - u * half;
            let d = [
                tip,
                mid + perp * (half * 0.72),
                tip - u * (half * 2.0),
                mid - perp * (half * 0.72),
            ];
            paint_filled_polygon(painter, &d, color);
        }
    }
}


const SHAPE_GEOM_CACHE_MAX: usize = 384;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct ShapeGeomCacheKey {
    kind: ShapeKind,
    w_half_px: i32,
    h_half_px: i32,
    rot_centideg: i32,
    flip_h: bool,
    flip_v: bool,
    adj1_bits: Option<u32>,
    adj2_bits: Option<u32>,
}

enum CachedLocalPrim {
    Polygon { pts: Vec<Pos2>, indices: Vec<u32> },
    Ring { outer: Vec<Pos2>, inner: Vec<Pos2> },
    Polyline { pts: Vec<Pos2>, arrows: bool },
}

struct CachedLocalShape {
    prims: Vec<CachedLocalPrim>,
    local_bounds: Rect,
}

#[derive(Default)]
struct ShapeGeomLru {
    clock: u64,
    map: std::collections::HashMap<ShapeGeomCacheKey, (u64, std::sync::Arc<CachedLocalShape>)>,
    hits: u64,
    misses: u64,
}

thread_local! {
    static SHAPE_GEOM_CACHE: std::cell::RefCell<ShapeGeomLru> =
        std::cell::RefCell::new(ShapeGeomLru::default());
}

#[cfg(test)]
pub(crate) fn shape_geom_cache_stats_for_test() -> (u64, u64, usize) {
    SHAPE_GEOM_CACHE.with(|c| {
        let g = c.borrow();
        (g.hits, g.misses, g.map.len())
    })
}

#[cfg(test)]
pub(crate) fn clear_shape_geom_cache_for_test() {
    SHAPE_GEOM_CACHE.with(|c| {
        let mut g = c.borrow_mut();
        g.map.clear();
        g.clock = 0;
        g.hits = 0;
        g.misses = 0;
    });
}

#[inline]
fn quantize_adj_opt(v: Option<f32>) -> Option<u32> {
    v.map(|x| {
        let q = (x * 1000.0).round() / 1000.0;
        if q == 0.0 { 0.0f32.to_bits() } else { q.to_bits() }
    })
}

fn cached_local_shape(
    kind: ShapeKind,
    rect: Rect,
    rot_deg: f32,
    flip_h: bool,
    flip_v: bool,
    adj1: Option<f32>,
    adj2: Option<f32>,
) -> std::sync::Arc<CachedLocalShape> {
    let w_half_px = (rect.width().max(0.0) * 2.0).round() as i32;
    let h_half_px = (rect.height().max(0.0) * 2.0).round() as i32;
    let norm_rot = rot_deg.rem_euclid(360.0);
    let rot_centideg = ((norm_rot * 100.0).round() as i32).rem_euclid(36_000);
    let key = ShapeGeomCacheKey {
        kind,
        w_half_px,
        h_half_px,
        rot_centideg,
        flip_h,
        flip_v,
        adj1_bits: quantize_adj_opt(adj1),
        adj2_bits: quantize_adj_opt(adj2),
    };
    let hit = SHAPE_GEOM_CACHE.with(|c| {
        let mut g = c.borrow_mut();
        g.clock = g.clock.wrapping_add(1);
        let tick = g.clock;
        if let Some((last_used, arc)) = g.map.get_mut(&key) {
            *last_used = tick;
            let out = std::sync::Arc::clone(arc);
            g.hits += 1;
            Some(out)
        } else {
            None
        }
    });
    if let Some(arc) = hit {
        return arc;
    }

    let local_rect = Rect::from_center_size(
        Pos2::ZERO,
        Vec2::new(w_half_px as f32 * 0.5, h_half_px as f32 * 0.5),
    );
    let raw_prims = build_primitives(
        kind,
        local_rect,
        rot_centideg as f32 * 0.01,
        flip_h,
        flip_v,
        adj1,
        adj2,
    );
    let mut bounds = Rect::NOTHING;
    let mut prims = Vec::with_capacity(raw_prims.len());
    for prim in raw_prims {
        match prim {
            ShapePrimitive::Polygon(pts) => {
                for &p in &pts {
                    bounds.extend_with(p);
                }
                let tris = if pts.len() >= 3 && !kind.is_open_stroke() {
                    let raw_tris = triangulate_simple_polygon(&pts);
                    let mut idx = Vec::with_capacity(raw_tris.len() * 3);
                    for [a, b, c] in raw_tris {
                        idx.push(a);
                        idx.push(b);
                        idx.push(c);
                    }
                    idx
                } else {
                    Vec::new()
                };
                prims.push(CachedLocalPrim::Polygon { pts, indices: tris });
            }
            ShapePrimitive::Ring { outer, inner } => {
                for &p in outer.iter().chain(inner.iter()) {
                    bounds.extend_with(p);
                }
                prims.push(CachedLocalPrim::Ring { outer, inner });
            }
            ShapePrimitive::Polyline { pts, arrows } => {
                for &p in &pts {
                    bounds.extend_with(p);
                }
                prims.push(CachedLocalPrim::Polyline { pts, arrows });
            }
        }
    }
    if !bounds.is_finite() {
        bounds = local_rect;
    }
    let built = std::sync::Arc::new(CachedLocalShape {
        prims,
        local_bounds: bounds,
    });
    SHAPE_GEOM_CACHE.with(|c| {
        let mut g = c.borrow_mut();
        g.misses += 1;
        if g.map.len() >= SHAPE_GEOM_CACHE_MAX {
            let mut entries: Vec<(ShapeGeomCacheKey, u64)> =
                g.map.iter().map(|(&k, &(t, _))| (k, t)).collect();
            entries.sort_unstable_by_key(|&(_, t)| t);
            let evict_n = entries.len() / 2;
            for (k, _) in entries.into_iter().take(evict_n) {
                g.map.remove(&k);
            }
        }
        g.clock = g.clock.wrapping_add(1);
        let tick = g.clock;
        g.map.insert(key, (tick, std::sync::Arc::clone(&built)));
    });
    built
}

fn paint_cached_polygon_mesh(
    painter: &egui::Painter,
    local_pts: &[Pos2],
    indices: &[u32],
    offset: Vec2,
    color: Color32,
) {
    if local_pts.len() < 3 || indices.is_empty() || color.a() == 0 {
        return;
    }
    let mut mesh = egui::Mesh::default();
    mesh.vertices.reserve(local_pts.len());
    for &p in local_pts {
        mesh.vertices.push(egui::epaint::Vertex {
            pos: p + offset,
            uv: egui::epaint::WHITE_UV,
            color,
        });
    }
    mesh.indices.extend_from_slice(indices);
    painter.add(egui::Shape::mesh(mesh));
}

fn paint_cached_ring_mesh(
    painter: &egui::Painter,
    outer: &[Pos2],
    inner: &[Pos2],
    offset: Vec2,
    color: Color32,
) {
    let n = outer.len().min(inner.len());
    if n < 3 || color.a() == 0 {
        return;
    }
    let mut mesh = egui::Mesh::default();
    mesh.vertices.reserve(n * 2);
    for i in 0..n {
        mesh.vertices.push(egui::epaint::Vertex {
            pos: outer[i] + offset,
            uv: egui::epaint::WHITE_UV,
            color,
        });
        mesh.vertices.push(egui::epaint::Vertex {
            pos: inner[i] + offset,
            uv: egui::epaint::WHITE_UV,
            color,
        });
    }
    mesh.indices.reserve(n * 6);
    for i in 0..n {
        let j = (i + 1) % n;
        let o0 = (i * 2) as u32;
        let i0 = o0 + 1;
        let o1 = (j * 2) as u32;
        let i1 = o1 + 1;
        mesh.indices.extend_from_slice(&[o0, o1, i1, o0, i1, i0]);
    }
    painter.add(egui::Shape::mesh(mesh));
}

fn paint_cached_stroked_path(
    painter: &egui::Painter,
    local_pts: &[Pos2],
    offset: Vec2,
    closed: bool,
    stroke: Stroke,
    dash: ShapeLineDash,
) {
    if local_pts.len() < 2 || stroke.width <= 0.0 || stroke.color.a() == 0 {
        return;
    }
    let shifted: Vec<Pos2> = local_pts.iter().map(|&p| p + offset).collect();
    paint_stroked_path(painter, &shifted, closed, stroke, dash);
}

/// 渲染一个完整的 `TextBox` 矢量形状主体（含阴影、透明度、线宽、虚线、箭头、旋转、翻转与变形参数）。
/// 局部坐标系几何与耳切分三角网格按 `(kind, size, rot, flip, adj)` 缓存在有界 LRU 中，
/// 滚动/悬停/同尺寸重绘直接平移提交，带阴影也不再重复跑 `O(V^2)` 三角化。
pub(crate) fn paint_textbox_shape(
    painter: &egui::Painter,
    rect: Rect,
    tb: &TextBox,
    zoom: f32,
    fallback_line: Color32,
) {
    let fill_color = if tb.kind.is_open_stroke() {
        None
    } else {
        tb.fill.map(|f| Color32::from_rgba_unmultiplied(f[0], f[1], f[2], tb.fill_alpha))
    };
    let stroke_w = (tb.line_width_pt * (4.0 / 3.0) * zoom).clamp(0.75, 24.0);
    let line_stroke = tb
        .line
        .map(|l| Stroke::new(stroke_w, Color32::from_rgb(l[0], l[1], l[2])))
        .or_else(|| {
            tb.kind
                .is_open_stroke()
                .then(|| Stroke::new(stroke_w.max(1.5), fallback_line))
        });

    let cached = cached_local_shape(
        tb.kind,
        rect,
        tb.rot_deg,
        tb.flip_h,
        tb.flip_v,
        tb.adj1,
        tb.adj2,
    );
    let center_off = rect.center().to_vec2();

    // 1) 外阴影（直接复用已三角化的局部网格并叠加阴影偏移）
    if tb.shadow {
        let shadow_off = center_off + Vec2::new(3.5 * zoom, 4.5 * zoom);
        let shadow_col = Color32::from_black_alpha(58);
        for prim in &cached.prims {
            match prim {
                CachedLocalPrim::Polygon { pts, indices } => {
                    if fill_color.is_some() {
                        paint_cached_polygon_mesh(painter, pts, indices, shadow_off, shadow_col);
                    } else {
                        paint_cached_stroked_path(
                            painter,
                            pts,
                            shadow_off,
                            true,
                            Stroke::new(stroke_w + 1.0, shadow_col),
                            tb.line_dash,
                        );
                    }
                }
                CachedLocalPrim::Ring { outer, inner } => {
                    paint_cached_ring_mesh(painter, outer, inner, shadow_off, shadow_col);
                }
                CachedLocalPrim::Polyline { pts, .. } => {
                    paint_cached_stroked_path(
                        painter,
                        pts,
                        shadow_off,
                        false,
                        Stroke::new(stroke_w + 1.0, shadow_col),
                        tb.line_dash,
                    );
                }
            }
        }
    }

    // 2) 主体填充与描边
    for prim in &cached.prims {
        match prim {
            CachedLocalPrim::Polygon { pts, indices } => {
                if let Some(fc) = fill_color {
                    paint_cached_polygon_mesh(painter, pts, indices, center_off, fc);
                }
                if let Some(st) = line_stroke {
                    paint_cached_stroked_path(painter, pts, center_off, true, st, tb.line_dash);
                }
            }
            CachedLocalPrim::Ring { outer, inner } => {
                if let Some(fc) = fill_color {
                    paint_cached_ring_mesh(painter, outer, inner, center_off, fc);
                }
                if let Some(st) = line_stroke {
                    paint_cached_stroked_path(painter, outer, center_off, true, st, tb.line_dash);
                    paint_cached_stroked_path(painter, inner, center_off, true, st, tb.line_dash);
                }
            }
            CachedLocalPrim::Polyline { pts, arrows } => {
                if let Some(st) = line_stroke {
                    paint_cached_stroked_path(painter, pts, center_off, false, st, tb.line_dash);
                    if *arrows && pts.len() >= 2 {
                        paint_arrow_end(
                            painter,
                            pts[0] + center_off,
                            pts[1] + center_off,
                            tb.head_arrow,
                            st.color,
                            st.width,
                        );
                        let n = pts.len();
                        paint_arrow_end(
                            painter,
                            pts[n - 1] + center_off,
                            pts[n - 2] + center_off,
                            tb.tail_arrow,
                            st.color,
                            st.width,
                        );
                    }
                }
            }
        }
    }
}

/// 为只读 `DisplayShape` 渲染通用几何（保持全 52 种形状一致渲染，共享局部三角网格缓存）。
pub(crate) fn paint_display_shape_geometry(
    painter: &egui::Painter,
    rect: Rect,
    kind: ShapeKind,
    flip_h: bool,
    flip_v: bool,
    fill: Option<Color32>,
    line: Option<Stroke>,
    fallback_line: Color32,
) {
    let (head_arrow, tail_arrow) = kind.default_arrows();
    let cached = cached_local_shape(kind, rect, 0.0, flip_h, flip_v, None, None);
    let center_off = rect.center().to_vec2();
    let eff_line = line.or_else(|| {
        kind.is_open_stroke()
            .then(|| Stroke::new(1.5_f32, fallback_line))
    });
    for prim in &cached.prims {
        match prim {
            CachedLocalPrim::Polygon { pts, indices } => {
                if !kind.is_open_stroke()
                    && let Some(fc) = fill
                {
                    paint_cached_polygon_mesh(painter, pts, indices, center_off, fc);
                }
                if let Some(st) = eff_line {
                    paint_cached_stroked_path(
                        painter,
                        pts,
                        center_off,
                        true,
                        st,
                        ShapeLineDash::Solid,
                    );
                }
            }
            CachedLocalPrim::Ring { outer, inner } => {
                if let Some(fc) = fill {
                    paint_cached_ring_mesh(painter, outer, inner, center_off, fc);
                }
                if let Some(st) = eff_line {
                    paint_cached_stroked_path(
                        painter,
                        outer,
                        center_off,
                        true,
                        st,
                        ShapeLineDash::Solid,
                    );
                    paint_cached_stroked_path(
                        painter,
                        inner,
                        center_off,
                        true,
                        st,
                        ShapeLineDash::Solid,
                    );
                }
            }
            CachedLocalPrim::Polyline { pts, arrows } => {
                if let Some(st) = eff_line {
                    paint_cached_stroked_path(
                        painter,
                        pts,
                        center_off,
                        false,
                        st,
                        ShapeLineDash::Solid,
                    );
                    if *arrows && pts.len() >= 2 {
                        paint_arrow_end(
                            painter,
                            pts[0] + center_off,
                            pts[1] + center_off,
                            head_arrow,
                            st.color,
                            st.width,
                        );
                        let n = pts.len();
                        paint_arrow_end(
                            painter,
                            pts[n - 1] + center_off,
                            pts[n - 2] + center_off,
                            tail_arrow,
                            st.color,
                            st.width,
                        );
                    }
                }
            }
        }
    }
}

/// 在形状库弹窗/工具栏中绘制任意 `ShapeKind` 的清晰微缩矢量图标。
pub(crate) fn paint_shape_icon(
    painter: &egui::Painter,
    icon_rect: Rect,
    kind: ShapeKind,
    stroke_color: Color32,
    fill_color: Color32,
) {
    let r = icon_rect.shrink(3.0);
    if kind == ShapeKind::TextBox {
        painter.rect_filled(r, 1.5, fill_color);
        painter.rect_stroke(r, 1.5, Stroke::new(1.2_f32, stroke_color), egui::StrokeKind::Inside);
        painter.text(
            r.center(),
            egui::Align2::CENTER_CENTER,
            "A",
            egui::FontId::proportional((r.height() * 0.68).clamp(9.0, 14.0)),
            stroke_color,
        );
        return;
    }
    let (head_arrow, tail_arrow) = kind.default_arrows();
    let draw_r = if matches!(kind, ShapeKind::LeftBrace | ShapeKind::RightBrace) {
        Rect::from_center_size(r.center(), Vec2::new(r.width() * 0.55, r.height()))
    } else if matches!(kind, ShapeKind::Callout | ShapeKind::RectCallout | ShapeKind::OvalCallout | ShapeKind::CloudCallout) {
        Rect::from_min_max(r.min, Pos2::new(r.right(), r.bottom() - r.height() * 0.22))
    } else {
        r
    };
    let (a1, a2) = kind.default_adjs();
    let prims = build_primitives(kind, draw_r, 0.0, false, false, a1, a2);
    let st = Stroke::new(1.25_f32, stroke_color);
    for prim in &prims {
        match prim {
            ShapePrimitive::Polygon(pts) => {
                if !kind.is_open_stroke() {
                    paint_filled_polygon(painter, pts, fill_color);
                }
                paint_stroked_path(painter, pts, true, st, ShapeLineDash::Solid);
            }
            ShapePrimitive::Ring { outer, inner } => {
                paint_filled_ring(painter, outer, inner, fill_color);
                paint_stroked_path(painter, outer, true, st, ShapeLineDash::Solid);
                paint_stroked_path(painter, inner, true, st, ShapeLineDash::Solid);
            }
            ShapePrimitive::Polyline { pts, arrows } => {
                paint_stroked_path(painter, pts, false, st, ShapeLineDash::Solid);
                if *arrows && pts.len() >= 2 {
                    paint_arrow_end(painter, pts[0], pts[1], head_arrow, st.color, 1.2);
                    let n = pts.len();
                    paint_arrow_end(painter, pts[n - 1], pts[n - 2], tail_arrow, st.color, 1.2);
                }
            }
        }
    }
}

// ============================================================================
// 3. 手柄位置、命中判定、黄色变形控制点与智能吸附计算
// ============================================================================

/// 8 向缩放手柄位置（随形状旋转）。顺序：1=NW, 2=N, 3=NE, 4=E, 5=SE, 6=S, 7=SW, 8=W。
pub(crate) fn resize_handle_points(rect: Rect, rot_deg: f32) -> [(u8, Pos2); 8] {
    let f = ShapeFrame::new(rect, rot_deg, false, false);
    [
        (1, f.box_uv_to_world(0.0, 0.0)),
        (2, f.box_uv_to_world(0.5, 0.0)),
        (3, f.box_uv_to_world(1.0, 0.0)),
        (4, f.box_uv_to_world(1.0, 0.5)),
        (5, f.box_uv_to_world(1.0, 1.0)),
        (6, f.box_uv_to_world(0.5, 1.0)),
        (7, f.box_uv_to_world(0.0, 1.0)),
        (8, f.box_uv_to_world(0.0, 0.5)),
    ]
}

/// 顶部旋转手柄位置（位于上中点外侧 22px 处，随形状旋转）。
pub(crate) fn rotate_handle_pos(rect: Rect, rot_deg: f32) -> Pos2 {
    let f = ShapeFrame::new(rect, rot_deg, false, false);
    f.local_offset_to_world(0.0, -rect.height() * 0.5 - 22.0)
}

/// 线条/连接符的两个端点世界坐标 `(head, tail)`。
pub(crate) fn line_endpoints(rect: Rect, tb: &TextBox) -> (Pos2, Pos2) {
    let f = ShapeFrame::new(rect, tb.rot_deg, tb.flip_h, tb.flip_v);
    (f.uv_to_world(0.0, 0.0), f.uv_to_world(1.0, 1.0))
}

/// 计算当前形状的黄色菱形变形控制点（0..=2 个，世界坐标）。
pub(crate) fn adj_handle_points(rect: Rect, tb: &TextBox) -> Vec<AdjHandlePoint> {
    let f = ShapeFrame::new(rect, tb.rot_deg, tb.flip_h, tb.flip_v);
    let w = rect.width().max(1.0);
    let h = rect.height().max(1.0);
    let m = w.min(h);
    let Some(a1) = tb.eff_adj1() else {
        return Vec::new();
    };
    let a2 = tb.eff_adj2().unwrap_or(0.35);
    match tb.kind {
        ShapeKind::RoundedRect => {
            let u = ((m * a1.clamp(0.0, 0.5)) / w).clamp(0.0, 0.5);
            vec![AdjHandlePoint {
                slot: 0,
                pos: f.uv_to_world(u, 0.0),
            }]
        }
        ShapeKind::RoundSingleCornerRect | ShapeKind::SnipSingleCornerRect => {
            let u = (1.0 - (m * a1.clamp(0.0, 0.5)) / w).clamp(0.5, 1.0);
            vec![AdjHandlePoint {
                slot: 0,
                pos: f.uv_to_world(u, 0.0),
            }]
        }
        ShapeKind::SnipSameSideRect => {
            let u = ((m * a1.clamp(0.0, 0.5)) / w).clamp(0.0, 0.5);
            vec![AdjHandlePoint {
                slot: 0,
                pos: f.uv_to_world(u, 0.0),
            }]
        }
        ShapeKind::Triangle => vec![AdjHandlePoint {
            slot: 0,
            pos: f.uv_to_world(a1.clamp(0.0, 1.0), 0.0),
        }],
        ShapeKind::Parallelogram => vec![AdjHandlePoint {
            slot: 0,
            pos: f.uv_to_world(a1.clamp(0.0, 0.48), 0.0),
        }],
        ShapeKind::Trapezoid | ShapeKind::Hexagon | ShapeKind::Octagon => vec![AdjHandlePoint {
            slot: 0,
            pos: f.uv_to_world(a1.clamp(0.05, 0.45), 0.0),
        }],
        ShapeKind::Plus => {
            let arm = a1.clamp(0.10, 0.85);
            vec![AdjHandlePoint {
                slot: 0,
                pos: f.uv_to_world(0.5 - arm * 0.5, 0.0),
            }]
        }
        ShapeKind::Donut => {
            let thick = a1.clamp(0.08, 0.46);
            vec![AdjHandlePoint {
                slot: 0,
                pos: f.uv_to_world(thick, 0.5),
            }]
        }
        ShapeKind::Star4 | ShapeKind::Star5 | ShapeKind::Star6 | ShapeKind::Star8 => {
            let n = match tb.kind {
                ShapeKind::Star4 => 4usize,
                ShapeKind::Star5 => 5,
                ShapeKind::Star6 => 6,
                _ => 8,
            };
            let r_in = a1.clamp(0.12, 0.85);
            let angle = -FRAC_PI_2 + PI / n as f32;
            vec![AdjHandlePoint {
                slot: 0,
                pos: f.uv_to_world(0.5 + 0.5 * r_in * angle.cos(), 0.5 + 0.5 * r_in * angle.sin()),
            }]
        }
        ShapeKind::RightArrow => {
            let shaft = a1.clamp(0.15, 0.92);
            let head = a2.clamp(0.10, 0.88);
            vec![
                AdjHandlePoint {
                    slot: 0,
                    pos: f.uv_to_world(0.0, 0.5 - shaft * 0.5),
                },
                AdjHandlePoint {
                    slot: 1,
                    pos: f.uv_to_world(1.0 - head, 0.0),
                },
            ]
        }
        ShapeKind::LeftArrow => {
            let shaft = a1.clamp(0.15, 0.92);
            let head = a2.clamp(0.10, 0.88);
            vec![
                AdjHandlePoint {
                    slot: 0,
                    pos: f.uv_to_world(1.0, 0.5 - shaft * 0.5),
                },
                AdjHandlePoint {
                    slot: 1,
                    pos: f.uv_to_world(head, 0.0),
                },
            ]
        }
        ShapeKind::UpArrow => {
            let shaft = a1.clamp(0.15, 0.92);
            let head = a2.clamp(0.10, 0.88);
            vec![
                AdjHandlePoint {
                    slot: 0,
                    pos: f.uv_to_world(0.5 - shaft * 0.5, 1.0),
                },
                AdjHandlePoint {
                    slot: 1,
                    pos: f.uv_to_world(0.0, head),
                },
            ]
        }
        ShapeKind::DownArrow => {
            let shaft = a1.clamp(0.15, 0.92);
            let head = a2.clamp(0.10, 0.88);
            vec![
                AdjHandlePoint {
                    slot: 0,
                    pos: f.uv_to_world(0.5 - shaft * 0.5, 0.0),
                },
                AdjHandlePoint {
                    slot: 1,
                    pos: f.uv_to_world(0.0, 1.0 - head),
                },
            ]
        }
        ShapeKind::LeftRightArrow => {
            let shaft = a1.clamp(0.15, 0.92);
            let head = a2.clamp(0.10, 0.48);
            vec![
                AdjHandlePoint {
                    slot: 0,
                    pos: f.uv_to_world(0.5, 0.5 - shaft * 0.5),
                },
                AdjHandlePoint {
                    slot: 1,
                    pos: f.uv_to_world(head, 0.0),
                },
            ]
        }
        ShapeKind::UpDownArrow => {
            let shaft = a1.clamp(0.15, 0.92);
            let head = a2.clamp(0.10, 0.48);
            vec![
                AdjHandlePoint {
                    slot: 0,
                    pos: f.uv_to_world(0.5 - shaft * 0.5, 0.5),
                },
                AdjHandlePoint {
                    slot: 1,
                    pos: f.uv_to_world(0.0, head),
                },
            ]
        }
        ShapeKind::Chevron | ShapeKind::PentagonArrow => vec![AdjHandlePoint {
            slot: 0,
            pos: f.uv_to_world(1.0 - a1.clamp(0.06, 0.60), 0.0),
        }],
        ShapeKind::ElbowConnector | ShapeKind::ElbowArrowConnector | ShapeKind::CurvedConnector => {
            vec![AdjHandlePoint {
                slot: 0,
                pos: f.uv_to_world(a1.clamp(0.05, 0.95), 0.5),
            }]
        }
        ShapeKind::Callout
        | ShapeKind::RectCallout
        | ShapeKind::OvalCallout
        | ShapeKind::CloudCallout => vec![AdjHandlePoint {
            slot: 0,
            pos: f.uv_to_world(0.5 + a1, 0.5 + a2),
        }],
        _ => Vec::new(),
    }
}

/// 根据拖动黄色变形控制点后的屏幕坐标，实时反解并更新 `tb.adj1` / `tb.adj2`。
pub(crate) fn apply_adj_drag(rect: Rect, tb: &mut TextBox, slot: u8, world_pos: Pos2) {
    let f = ShapeFrame::new(rect, tb.rot_deg, tb.flip_h, tb.flip_v);
    let uv = f.world_to_uv(world_pos);
    let w = rect.width().max(1.0);
    let h = rect.height().max(1.0);
    let m = w.min(h).max(1.0);
    match tb.kind {
        ShapeKind::RoundedRect | ShapeKind::SnipSameSideRect => {
            tb.adj1 = Some(((uv.x * w) / m).clamp(0.0, 0.5));
        }
        ShapeKind::RoundSingleCornerRect | ShapeKind::SnipSingleCornerRect => {
            tb.adj1 = Some((((1.0 - uv.x) * w) / m).clamp(0.0, 0.5));
        }
        ShapeKind::Triangle => {
            tb.adj1 = Some(uv.x.clamp(0.0, 1.0));
        }
        ShapeKind::Parallelogram => {
            tb.adj1 = Some(uv.x.clamp(0.0, 0.48));
        }
        ShapeKind::Trapezoid | ShapeKind::Hexagon | ShapeKind::Octagon => {
            tb.adj1 = Some(uv.x.clamp(0.05, 0.45));
        }
        ShapeKind::Plus => {
            tb.adj1 = Some(((0.5 - uv.x) * 2.0).clamp(0.10, 0.85));
        }
        ShapeKind::Donut => {
            tb.adj1 = Some(uv.x.clamp(0.08, 0.46));
        }
        ShapeKind::Star4 | ShapeKind::Star5 | ShapeKind::Star6 | ShapeKind::Star8 => {
            let dx = (uv.x - 0.5) * 2.0;
            let dy = (uv.y - 0.5) * 2.0;
            tb.adj1 = Some((dx * dx + dy * dy).sqrt().clamp(0.12, 0.85));
        }
        ShapeKind::RightArrow => {
            if slot == 0 {
                tb.adj1 = Some(((0.5 - uv.y) * 2.0).clamp(0.15, 0.92));
            } else {
                tb.adj2 = Some((1.0 - uv.x).clamp(0.10, 0.88));
            }
        }
        ShapeKind::LeftArrow => {
            if slot == 0 {
                tb.adj1 = Some(((0.5 - uv.y) * 2.0).clamp(0.15, 0.92));
            } else {
                tb.adj2 = Some(uv.x.clamp(0.10, 0.88));
            }
        }
        ShapeKind::UpArrow => {
            if slot == 0 {
                tb.adj1 = Some(((0.5 - uv.x) * 2.0).clamp(0.15, 0.92));
            } else {
                tb.adj2 = Some(uv.y.clamp(0.10, 0.88));
            }
        }
        ShapeKind::DownArrow => {
            if slot == 0 {
                tb.adj1 = Some(((0.5 - uv.x) * 2.0).clamp(0.15, 0.92));
            } else {
                tb.adj2 = Some((1.0 - uv.y).clamp(0.10, 0.88));
            }
        }
        ShapeKind::LeftRightArrow => {
            if slot == 0 {
                tb.adj1 = Some(((0.5 - uv.y) * 2.0).clamp(0.15, 0.92));
            } else {
                tb.adj2 = Some(uv.x.clamp(0.10, 0.48));
            }
        }
        ShapeKind::UpDownArrow => {
            if slot == 0 {
                tb.adj1 = Some(((0.5 - uv.x) * 2.0).clamp(0.15, 0.92));
            } else {
                tb.adj2 = Some(uv.y.clamp(0.10, 0.48));
            }
        }
        ShapeKind::Chevron | ShapeKind::PentagonArrow => {
            tb.adj1 = Some((1.0 - uv.x).clamp(0.06, 0.60));
        }
        ShapeKind::ElbowConnector | ShapeKind::ElbowArrowConnector | ShapeKind::CurvedConnector => {
            tb.adj1 = Some(uv.x.clamp(0.05, 0.95));
        }
        ShapeKind::Callout
        | ShapeKind::RectCallout
        | ShapeKind::OvalCallout
        | ShapeKind::CloudCallout => {
            tb.adj1 = Some((uv.x - 0.5).clamp(-2.5, 2.5));
            tb.adj2 = Some((uv.y - 0.5).clamp(-2.5, 2.5));
        }
        _ => {}
    }
}

/// 命中测试选中形状的全部交互手柄（优先级：黄色变形点 > 线条端点/旋转手柄 > 8 向缩放手柄）。
pub(crate) fn hit_test_handles(rect: Rect, tb: &TextBox, pos: Pos2) -> Option<ShapeHandle> {
    const HANDLE_HIT_R: f32 = 10.5;
    // 1) 黄色菱形变形手柄优先（避免在极端尺寸下被角手柄遮挡）
    for h in adj_handle_points(rect, tb) {
        if pos.distance(h.pos) <= HANDLE_HIT_R {
            return Some(ShapeHandle::Adjust(h.slot));
        }
    }
    // 2) 线条/连接符仅使用起止双端点手柄
    if tb.kind.is_line_like() {
        let (p0, p1) = line_endpoints(rect, tb);
        if pos.distance(p0) <= HANDLE_HIT_R {
            return Some(ShapeHandle::LineHead);
        }
        if pos.distance(p1) <= HANDLE_HIT_R {
            return Some(ShapeHandle::LineTail);
        }
        return None;
    }
    // 3) 顶部旋转手柄
    if pos.distance(rotate_handle_pos(rect, tb.rot_deg)) <= HANDLE_HIT_R + 1.5 {
        return Some(ShapeHandle::Rotate);
    }
    // 4) 8 向缩放手柄
    for (mode, pt) in resize_handle_points(rect, tb.rot_deg) {
        if pos.distance(pt) <= HANDLE_HIT_R {
            return Some(ShapeHandle::Resize(mode));
        }
    }
    None
}

fn dist_to_segment(p: Pos2, a: Pos2, b: Pos2) -> f32 {
    let ab = b - a;
    let len2 = ab.length_sq();
    if len2 <= 1e-6 {
        return p.distance(a);
    }
    let t = ((p - a).dot(ab) / len2).clamp(0.0, 1.0);
    let proj = a + ab * t;
    p.distance(proj)
}

fn point_in_polygon(p: Pos2, pts: &[Pos2]) -> bool {
    let n = pts.len();
    if n < 3 {
        return false;
    }
    let mut inside = false;
    let mut j = n - 1;
    for i in 0..n {
        let a = pts[i];
        let b = pts[j];
        if ((a.y > p.y) != (b.y > p.y))
            && (p.x < (b.x - a.x) * (p.y - a.y) / (b.y - a.y + 1e-9) + a.x)
        {
            inside = !inside;
        }
        j = i;
    }
    inside
}

/// 保守屏幕包围盒（覆盖旋转、线条描边、连接符拐点以及任意外探标注尖端），
/// 供鼠标移动命中阶段 O(1) 剔除屏外或远离指针的形状，避免对数百个屏外连接符/标注构建几何。
#[inline]
pub(crate) fn shape_hit_aabb(rect: Rect, tb: &TextBox) -> Rect {
    let tol = (tb.line_width_pt * 0.75 + 7.0).clamp(7.0, 14.0);
    let w = rect.width().abs();
    let h = rect.height().abs();
    let base_r = w.hypot(h) * 0.5;
    let extra_r = if matches!(
        tb.kind,
        ShapeKind::Callout
            | ShapeKind::RectCallout
            | ShapeKind::OvalCallout
            | ShapeKind::CloudCallout
    ) {
        let a1 = tb.adj1.unwrap_or(-0.25).abs().max(0.5);
        let a2 = tb.adj2.unwrap_or(0.75).abs().max(0.75);
        (a1 * w).hypot(a2 * h).max(base_r) + 24.0
    } else if tb.kind.is_line_like() {
        let elbow_a = tb.adj1.unwrap_or(0.5).abs().max(1.0);
        (base_r * elbow_a.max(1.0)) + 24.0
    } else {
        base_r + 24.0
    };
    let r = extra_r + tol;
    Rect::from_center_size(rect.center(), Vec2::splat(r * 2.0))
}

/// 精确命中测试形状本体（支持旋转形状、凹多边形、线条/连接符宽容 8px 描边命中、透明填充文本框内部命中）。
pub(crate) fn hit_test_shape_body(rect: Rect, tb: &TextBox, pos: Pos2) -> bool {
    // 1. O(1) 保守包围盒剔除（涵盖全部 52 种形状，含连接符与任意外探标注尖端）
    if !shape_hit_aabb(rect, tb).contains(pos) {
        return false;
    }
    let tol = (tb.line_width_pt * 0.75 + 7.0).clamp(7.0, 14.0);
    let local_pos = Pos2::ZERO + (pos - rect.center());
    let cached = cached_local_shape(
        tb.kind,
        rect,
        tb.rot_deg,
        tb.flip_h,
        tb.flip_v,
        tb.adj1,
        tb.adj2,
    );
    if !cached.local_bounds.expand(tol).contains(local_pos) {
        return false;
    }
    for prim in &cached.prims {
        match prim {
            CachedLocalPrim::Polygon { pts, .. } => {
                // 文本框即便无填充也允许点中内部区域拖动/编辑（WPS 体验一致）
                let allow_interior = tb.fill.is_some()
                    || tb.kind == ShapeKind::TextBox
                    || !tb.text.is_empty()
                    || !tb.textlink.is_empty();
                if allow_interior && point_in_polygon(local_pos, pts) {
                    return true;
                }
                for i in 0..pts.len() {
                    if dist_to_segment(local_pos, pts[i], pts[(i + 1) % pts.len()]) <= tol {
                        return true;
                    }
                }
            }
            CachedLocalPrim::Ring { outer, inner } => {
                if tb.fill.is_some()
                    && point_in_polygon(local_pos, outer)
                    && !point_in_polygon(local_pos, inner)
                {
                    return true;
                }
                for ring in [outer, inner] {
                    for i in 0..ring.len() {
                        if dist_to_segment(local_pos, ring[i], ring[(i + 1) % ring.len()]) <= tol {
                            return true;
                        }
                    }
                }
            }
            CachedLocalPrim::Polyline { pts, .. } => {
                for w in pts.windows(2) {
                    if dist_to_segment(local_pos, w[0], w[1]) <= tol {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// 根据手柄类型与形状当前旋转角，返回精确匹配的鼠标指针图标。
pub(crate) fn cursor_for_handle(handle: ShapeHandle, rot_deg: f32) -> egui::CursorIcon {
    match handle {
        ShapeHandle::Rotate => egui::CursorIcon::Grab,
        ShapeHandle::Adjust(_) => egui::CursorIcon::PointingHand,
        ShapeHandle::LineHead | ShapeHandle::LineTail => egui::CursorIcon::Crosshair,
        ShapeHandle::Resize(mode) => {
            let base_deg = match mode {
                1 | 5 => 45.0,   // NW / SE
                2 | 6 => 90.0,   // N / S
                3 | 7 => 135.0,  // NE / SW
                _ => 0.0,        // E / W
            };
            let a = (base_deg + rot_deg).rem_euclid(180.0);
            if a < 22.5 || a >= 157.5 {
                egui::CursorIcon::ResizeHorizontal
            } else if a < 67.5 {
                egui::CursorIcon::ResizeNwSe
            } else if a < 112.5 {
                egui::CursorIcon::ResizeVertical
            } else {
                egui::CursorIcon::ResizeNeSw
            }
        }
    }
}

/// 旋转坐标系下的 8 向缩放求解器：
/// - 钉住对边/对角锚点（`ctrl=true` 时改为以中心对称缩放）；
/// - `lock_aspect=true` 时四角严格保持原宽高比；
/// - 支持越界平滑翻转（返回 `flipped_h` / `flipped_v` 供调用方切换翻转标记）。
pub(crate) fn compute_rotated_resize(
    orig_rect: Rect,
    rot_deg: f32,
    mode: u8,
    pointer: Pos2,
    lock_aspect: bool,
    from_center: bool,
) -> (Rect, bool, bool) {
    let f = ShapeFrame::new(orig_rect, rot_deg, false, false);
    let hw = (orig_rect.width() * 0.5).max(1.0);
    let hh = (orig_rect.height() * 0.5).max(1.0);
    let loc = f.world_to_local_offset(pointer);

    let mut lx0 = -hw;
    let mut lx1 = hw;
    let mut ly0 = -hh;
    let mut ly1 = hh;

    let affects_left = matches!(mode, 1 | 7 | 8);
    let affects_right = matches!(mode, 3 | 4 | 5);
    let affects_top = matches!(mode, 1 | 2 | 3);
    let affects_bottom = matches!(mode, 5 | 6 | 7);

    if affects_left {
        lx0 = loc.x;
        if from_center {
            lx1 = -loc.x;
        }
    }
    if affects_right {
        lx1 = loc.x;
        if from_center {
            lx0 = -loc.x;
        }
    }
    if affects_top {
        ly0 = loc.y;
        if from_center {
            ly1 = -loc.y;
        }
    }
    if affects_bottom {
        ly1 = loc.y;
        if from_center {
            ly0 = -loc.y;
        }
    }

    const MIN_W: f32 = 16.0;
    const MIN_H: f32 = 12.0;

    let is_corner = matches!(mode, 1 | 3 | 5 | 7);
    if lock_aspect && is_corner {
        let ratio = (orig_rect.width() / orig_rect.height().max(1.0)).max(0.05);
        let min_w = MIN_W.max(MIN_H * ratio);
        let min_h = MIN_H.max(MIN_W / ratio);
        let dw = (lx1 - lx0).abs();
        let dh = (ly1 - ly0).abs();
        let (nw, nh) = if dw / ratio >= dh {
            let w = dw.max(min_w);
            (w, (w / ratio).max(MIN_H))
        } else {
            let h = dh.max(min_h);
            ((h * ratio).max(MIN_W), h)
        };
        if from_center {
            let sx = if lx1 >= lx0 { 1.0 } else { -1.0 };
            let sy = if ly1 >= ly0 { 1.0 } else { -1.0 };
            lx0 = -nw * 0.5 * sx;
            lx1 = nw * 0.5 * sx;
            ly0 = -nh * 0.5 * sy;
            ly1 = nh * 0.5 * sy;
        } else {
            if affects_left {
                lx0 = if lx0 <= lx1 { lx1 - nw } else { lx1 + nw };
            } else {
                lx1 = if lx1 >= lx0 { lx0 + nw } else { lx0 - nw };
            }
            if affects_top {
                ly0 = if ly0 <= ly1 { ly1 - nh } else { ly1 + nh };
            } else {
                ly1 = if ly1 >= ly0 { ly0 + nh } else { ly0 - nh };
            }
        }
    }

    let flipped_h = lx1 < lx0;
    let flipped_v = ly1 < ly0;
    let (mut min_x, mut max_x) = if flipped_h { (lx1, lx0) } else { (lx0, lx1) };
    let (mut min_y, mut max_y) = if flipped_v { (ly1, ly0) } else { (ly0, ly1) };

    if max_x - min_x < MIN_W {
        if from_center {
            min_x = -MIN_W * 0.5;
            max_x = MIN_W * 0.5;
        } else if (affects_left && !flipped_h) || (affects_right && flipped_h) {
            min_x = max_x - MIN_W;
        } else {
            max_x = min_x + MIN_W;
        }
    }
    if max_y - min_y < MIN_H {
        if from_center {
            min_y = -MIN_H * 0.5;
            max_y = MIN_H * 0.5;
        } else if (affects_top && !flipped_v) || (affects_bottom && flipped_v) {
            min_y = max_y - MIN_H;
        } else {
            max_y = min_y + MIN_H;
        }
    }

    let new_w = max_x - min_x;
    let new_h = max_y - min_y;
    let local_mid = Vec2::new((min_x + max_x) * 0.5, (min_y + max_y) * 0.5);
    let world_center = f.local_offset_to_world(local_mid.x, local_mid.y);
    let new_rect = Rect::from_center_size(world_center, Vec2::new(new_w, new_h));
    (new_rect, flipped_h, flipped_v)
}

/// 将线条终点按 15° 步进吸附（按住 Shift 绘制或拖动线条端点时）。
pub(crate) fn snap_line_endpoint_15deg(anchor: Pos2, target: Pos2) -> Pos2 {
    let d = target - anchor;
    let len = d.length();
    if len <= 1e-3 {
        return target;
    }
    let angle = d.y.atan2(d.x);
    let step = PI / 12.0; // 15°
    let snapped = (angle / step).round() * step;
    Pos2::new(anchor.x + len * snapped.cos(), anchor.y + len * snapped.sin())
}

/// 计算拖拽移动时的智能吸附位移与参考线（`Vec<(is_vertical, screen_coord)>`）。
pub(crate) fn compute_smart_snap_move(
    moving: Rect,
    others: &[Rect],
    threshold: f32,
) -> (Vec2, Vec<(bool, f32)>) {
    let mut best_dx: Option<(f32, f32)> = None;
    let mut best_dy: Option<(f32, f32)> = None;
    let mx = [moving.left(), moving.center().x, moving.right()];
    let my = [moving.top(), moving.center().y, moving.bottom()];

    for o in others {
        let ox = [o.left(), o.center().x, o.right()];
        let oy = [o.top(), o.center().y, o.bottom()];
        for &a in &mx {
            for &b in &ox {
                let d = b - a;
                if d.abs() <= threshold && best_dx.is_none_or(|(bd, _)| d.abs() < bd.abs()) {
                    best_dx = Some((d, b));
                }
            }
        }
        for &a in &my {
            for &b in &oy {
                let d = b - a;
                if d.abs() <= threshold && best_dy.is_none_or(|(bd, _)| d.abs() < bd.abs()) {
                    best_dy = Some((d, b));
                }
            }
        }
    }

    let mut guides = Vec::new();
    let dx = if let Some((d, line_x)) = best_dx {
        guides.push((true, line_x));
        d
    } else {
        0.0
    };
    let dy = if let Some((d, line_y)) = best_dy {
        guides.push((false, line_y));
        d
    } else {
        0.0
    };
    (Vec2::new(dx, dy), guides)
}

/// 绘制 WPS 风格选中框：旋转虚线外框、8 向圆形缩放手柄、顶部旋转手柄与黄色菱形变形手柄。
pub(crate) fn paint_selection_chrome(
    painter: &egui::Painter,
    rect: Rect,
    tb: &TextBox,
    accent: Color32,
    card_bg: Color32,
    primary: bool,
) {
    let yellow_fill = Color32::from_rgb(0xFF, 0xC0, 0x00);
    let yellow_stroke = Color32::from_rgb(0x7A, 0x56, 0x00);

    if tb.kind.is_line_like() {
        let (p0, p1) = line_endpoints(rect, tb);
        for pt in [p0, p1] {
            painter.circle_filled(pt, 4.5, card_bg);
            painter.circle_stroke(pt, 4.5, Stroke::new(1.5_f32, accent));
        }
    } else {
        let f = ShapeFrame::new(rect, tb.rot_deg, false, false);
        let corners = [
            f.box_uv_to_world(0.0, 0.0),
            f.box_uv_to_world(1.0, 0.0),
            f.box_uv_to_world(1.0, 1.0),
            f.box_uv_to_world(0.0, 1.0),
            f.box_uv_to_world(0.0, 0.0),
        ];
        painter.add(egui::Shape::dashed_line(
            &corners,
            Stroke::new(if primary { 1.25_f32 } else { 1.0_f32 }, accent),
            4.0,
            3.0,
        ));
        if primary {
            // 旋转手柄连线与圆形图标
            let top_mid = f.box_uv_to_world(0.5, 0.0);
            let rot_pt = rotate_handle_pos(rect, tb.rot_deg);
            painter.line_segment([top_mid, rot_pt], Stroke::new(1.1_f32, accent));
            painter.circle_filled(rot_pt, 6.0, card_bg);
            painter.circle_stroke(rot_pt, 6.0, Stroke::new(1.3_f32, accent));
            // 内部微型旋转弧
            let arc = arc_points(rot_pt.x, rot_pt.y, 3.0, 3.0, -PI * 0.8, PI * 0.45, 8);
            painter.add(egui::Shape::line(arc, Stroke::new(1.1_f32, accent)));

            // 8 向缩放手柄（圆润白底蓝边，WPS 风格）
            for (_, pt) in resize_handle_points(rect, tb.rot_deg) {
                painter.circle_filled(pt, 4.0, card_bg);
                painter.circle_stroke(pt, 4.0, Stroke::new(1.4_f32, accent));
            }
        }
    }

    // 黄色菱形变形手柄（仅主选中对象显示）
    if primary {
        for h in adj_handle_points(rect, tb) {
            let r = 4.8;
            let diamond = vec![
                Pos2::new(h.pos.x, h.pos.y - r),
                Pos2::new(h.pos.x + r, h.pos.y),
                Pos2::new(h.pos.x, h.pos.y + r),
                Pos2::new(h.pos.x - r, h.pos.y),
            ];
            paint_filled_polygon(painter, &diamond, yellow_fill);
            painter.add(egui::Shape::closed_line(diamond, Stroke::new(1.1_f32, yellow_stroke)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ear_clipping_triangulates_concave_star_and_arrow_without_panicking() {
        let star = star_local(100.0, 100.0, 5, 0.382);
        let tris = triangulate_simple_polygon(&star);
        assert_eq!(tris.len(), star.len() - 2);

        let rect = Rect::from_min_size(Pos2::new(10.0, 10.0), Vec2::new(140.0, 80.0));
        for &kind in &ShapeKind::ALL {
            let prims = build_primitives(kind, rect, 25.0, false, false, None, None);
            assert!(!prims.is_empty(), "kind={kind:?} must produce geometry");
            for p in prims {
                if let ShapePrimitive::Polygon(pts) = p {
                    let t = triangulate_simple_polygon(&pts);
                    assert!(!t.is_empty(), "kind={kind:?} polygon triangulation empty");
                }
            }
        }
    }

    #[test]
    fn rotated_resize_pins_opposite_corner_and_supports_flip_through() {
        let orig = Rect::from_min_size(Pos2::new(100.0, 100.0), Vec2::new(120.0, 60.0));
        let rot = 30.0;
        let orig_f = ShapeFrame::new(orig, rot, false, false);
        let pinned_nw = orig_f.box_uv_to_world(0.0, 0.0);
        let se = orig_f.box_uv_to_world(1.0, 1.0);
        let moved_se = se + Vec2::new(30.0, 20.0);
        let (resized, fh, fv) = compute_rotated_resize(orig, rot, 5, moved_se, false, false);
        assert!(!fh && !fv);
        let new_f = ShapeFrame::new(resized, rot, false, false);
        let new_nw = new_f.box_uv_to_world(0.0, 0.0);
        assert!(
            new_nw.distance(pinned_nw) < 0.2,
            "opposite corner must stay pinned during rotated resize: {new_nw:?} vs {pinned_nw:?}"
        );

        // Dragging right-middle handle past left edge smoothly flips horizontally
        let (flipped, fh2, fv2) =
            compute_rotated_resize(orig, 0.0, 4, Pos2::new(40.0, 130.0), false, false);
        assert!(fh2 && !fv2);
        assert!((flipped.right() - 100.0).abs() < 0.2);
        assert!((flipped.left() - 40.0).abs() < 0.2);
    }

    #[test]
    fn yellow_diamond_adjustment_roundtrips_for_roundrect_arrow_and_callout() {
        let rect = Rect::from_min_size(Pos2::new(50.0, 50.0), Vec2::new(160.0, 80.0));
        // RoundedRect
        let mut rr = TextBox {
            kind: ShapeKind::RoundedRect,
            ..Default::default()
        };
        apply_adj_drag(rect, &mut rr, 0, Pos2::new(50.0 + 32.0, 50.0));
        assert!((rr.adj1.unwrap() - 0.4).abs() < 0.02);

        // Callout tail pointer can move freely to right-bottom outside box
        let mut callout = TextBox {
            kind: ShapeKind::Callout,
            ..Default::default()
        };
        apply_adj_drag(rect, &mut callout, 0, Pos2::new(250.0, 190.0));
        let pts = adj_handle_points(rect, &callout);
        assert_eq!(pts.len(), 1);
        assert!(pts[0].pos.distance(Pos2::new(250.0, 190.0)) < 0.5);
    }

    #[test]
    fn line_15deg_snap_and_smart_alignment_guides() {
        let p = snap_line_endpoint_15deg(Pos2::ZERO, Pos2::new(100.0, 102.0));
        assert!((p.x - p.y).abs() < 0.5, "should snap to 45 deg: {p:?}");

        let moving = Rect::from_min_size(Pos2::new(103.0, 50.0), Vec2::new(80.0, 40.0));
        let other = Rect::from_min_size(Pos2::new(100.0, 150.0), Vec2::new(80.0, 40.0));
        let (delta, guides) = compute_smart_snap_move(moving, &[other], 6.0);
        assert!((delta.x + 3.0).abs() < 0.01);
        assert!(guides.iter().any(|&(vert, x)| vert && (x - 100.0).abs() < 0.01));
    }

    #[test]
    fn shape_geom_cache_hits_bounds_size_and_culls_far_callout() {
        clear_shape_geom_cache_for_test();
        let star = TextBox {
            kind: ShapeKind::Star5,
            shadow: true,
            fill: Some([80, 140, 220]),
            ..Default::default()
        };
        let ctx = egui::Context::default();
        let r1 = Rect::from_min_size(Pos2::new(10.0, 10.0), Vec2::new(100.0, 100.0));
        let r2 = Rect::from_min_size(Pos2::new(240.0, 180.0), Vec2::new(100.0, 100.0));
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            let p = ctx.layer_painter(egui::LayerId::background());
            paint_textbox_shape(&p, r1, &star, 1.0, Color32::BLACK);
            paint_textbox_shape(&p, r2, &star, 1.0, Color32::BLACK);
        });
        let (hits, misses, _) = shape_geom_cache_stats_for_test();
        assert_eq!(misses, 1, "same-size translated shape + shadow must triangulate once");
        assert!(hits >= 1, "second paint must reuse cached local mesh");

        // Bounded LRU capacity
        for i in 0..500 {
            let r = Rect::from_min_size(Pos2::ZERO, Vec2::new(20.0 + i as f32, 40.0));
            let _ = cached_local_shape(ShapeKind::Star5, r, 0.0, false, false, None, None);
        }
        let (_, _, len) = shape_geom_cache_stats_for_test();
        assert!(len <= SHAPE_GEOM_CACHE_MAX, "cache len={len} exceeded bound");

        // Off-screen callout must be culled before touching geometry cache, while its extended tip still hits!
        clear_shape_geom_cache_for_test();
        let mut callout = TextBox {
            kind: ShapeKind::Callout,
            fill: Some([255, 255, 255]),
            ..Default::default()
        };
        let cr = Rect::from_min_size(Pos2::new(100.0, 100.0), Vec2::new(100.0, 60.0));
        apply_adj_drag(cr, &mut callout, 0, Pos2::new(260.0, 220.0));
        assert!(!hit_test_shape_body(cr, &callout, Pos2::new(5000.0, 5000.0)));
        let (_, misses_after_far, _) = shape_geom_cache_stats_for_test();
        assert_eq!(misses_after_far, 0, "far callout must be AABB-culled without building primitives");
        let tip = adj_handle_points(cr, &callout)[0].pos;
        assert!(hit_test_shape_body(cr, &callout, tip), "callout tip must remain hittable");
    }
}

#[cfg(test)]
mod m5p2b_s_view;
