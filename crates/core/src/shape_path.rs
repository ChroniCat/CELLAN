//! Shared canvas and print shape geometry. Input coordinates increase downwards.
use crate::textbox::ShapeKind;
use emath::{Pos2, Rect, Vec2};
use std::f32::consts::{FRAC_PI_2, PI, TAU};

/// 形状在世界坐标系下的旋转辅助变换。
#[derive(Clone, Copy, Debug)]
pub struct ShapeFrame {
    pub rect: Rect,
    pub center: Pos2,
    pub cos_r: f32,
    pub sin_r: f32,
    pub flip_h: bool,
    pub flip_v: bool,
}

impl ShapeFrame {
    pub fn new(rect: Rect, rot_deg: f32, flip_h: bool, flip_v: bool) -> Self {
        let rot_rad = rot_deg.to_radians();
        let (sin_r, cos_r) = rot_rad.sin_cos();
        Self {
            rect,
            center: rect.center(),
            cos_r,
            sin_r,
            flip_h,
            flip_v,
        }
    }

    /// 局部偏移 `(lx, ly)`（相对中心）→ 屏幕坐标（应用旋转）。
    #[inline]
    pub fn local_offset_to_world(&self, lx: f32, ly: f32) -> Pos2 {
        Pos2::new(
            self.center.x + lx * self.cos_r - ly * self.sin_r,
            self.center.y + lx * self.sin_r + ly * self.cos_r,
        )
    }

    /// 屏幕坐标 → 局部偏移 `(lx, ly)`（相对中心，逆旋转）。
    #[inline]
    pub fn world_to_local_offset(&self, p: Pos2) -> Vec2 {
        let dx = p.x - self.center.x;
        let dy = p.y - self.center.y;
        Vec2::new(
            dx * self.cos_r + dy * self.sin_r,
            -dx * self.sin_r + dy * self.cos_r,
        )
    }

    /// 归一化局部坐标 `(u, v)`（`0..=1` 对应 `[left..right] × [top..bottom]`）→ 屏幕坐标（含翻转与旋转）。
    #[inline]
    pub fn uv_to_world(&self, u: f32, v: f32) -> Pos2 {
        let fu = if self.flip_h { 1.0 - u } else { u };
        let fv = if self.flip_v { 1.0 - v } else { v };
        let lx = (fu - 0.5) * self.rect.width();
        let ly = (fv - 0.5) * self.rect.height();
        self.local_offset_to_world(lx, ly)
    }

    /// 未翻转的归一化局部坐标 `(u, v)`（`0..=1`）→ 屏幕坐标（仅旋转，用于边界框与 8 向手柄）。
    #[inline]
    pub fn box_uv_to_world(&self, u: f32, v: f32) -> Pos2 {
        let lx = (u - 0.5) * self.rect.width();
        let ly = (v - 0.5) * self.rect.height();
        self.local_offset_to_world(lx, ly)
    }

    /// 屏幕坐标 → 归一化局部坐标 `(u, v)`（逆旋转并逆翻转）。
    #[inline]
    pub fn world_to_uv(&self, p: Pos2) -> Vec2 {
        let loc = self.world_to_local_offset(p);
        let w = self.rect.width().max(1.0);
        let h = self.rect.height().max(1.0);
        let mut u = loc.x / w + 0.5;
        let mut v = loc.y / h + 0.5;
        if self.flip_h {
            u = 1.0 - u;
        }
        if self.flip_v {
            v = 1.0 - v;
        }
        Vec2::new(u, v)
    }
}

/// 矢量形状内部绘制原语（全部坐标已变换到屏幕世界坐标）。
pub enum ShapePrimitive {
    /// 任意简单多边形（支持凹多边形耳切填充 + 闭合描边）
    Polygon(Vec<Pos2>),
    /// 环形带状（外环 + 内环，等点数，用于同心圆 Donut）
    Ring { outer: Vec<Pos2>, inner: Vec<Pos2> },
    /// 开放折线（仅描边，如直线/连接符/大括号/圆柱内弧线）
    Polyline { pts: Vec<Pos2>, arrows: bool },
}

fn signed_area(pts: &[Pos2]) -> f32 {
    let n = pts.len();
    if n < 3 {
        return 0.0;
    }
    let mut sum = 0.0f32;
    for i in 0..n {
        let a = pts[i];
        let b = pts[(i + 1) % n];
        sum += a.x * b.y - b.x * a.y;
    }
    sum * 0.5
}

fn cross2(a: Pos2, b: Pos2, c: Pos2) -> f32 {
    (b.x - a.x) * (c.y - a.y) - (b.y - a.y) * (c.x - a.x)
}

fn point_in_tri(p: Pos2, a: Pos2, b: Pos2, c: Pos2) -> bool {
    let d1 = cross2(p, a, b);
    let d2 = cross2(p, b, c);
    let d3 = cross2(p, c, a);
    let has_neg = (d1 < -1e-4) || (d2 < -1e-4) || (d3 < -1e-4);
    let has_pos = (d1 > 1e-4) || (d2 > 1e-4) || (d3 > 1e-4);
    !(has_neg && has_pos)
}

/// 耳切法三角化任意简单多边形（完美支持星形、箭头、十字、心形、云形、标注、闪电等凹多边形）。
pub fn triangulate_simple_polygon(pts: &[Pos2]) -> Vec<[u32; 3]> {
    let n = pts.len();
    if n < 3 {
        return Vec::new();
    }
    // 屏幕坐标 Y 轴向下，正面积表示顺时针（CW）。统一转为正面积方向处理。
    let ccw_sign = if signed_area(pts) >= 0.0 { 1.0f32 } else { -1.0f32 };
    let mut indices: Vec<usize> = (0..n).collect();
    let mut tris = Vec::with_capacity(n.saturating_sub(2));
    let mut guard = n * n + 8;
    while indices.len() > 3 && guard > 0 {
        guard -= 1;
        let m = indices.len();
        let mut clipped = false;
        for i in 0..m {
            let prev = indices[(i + m - 1) % m];
            let curr = indices[i];
            let next = indices[(i + 1) % m];
            let a = pts[prev];
            let b = pts[curr];
            let c = pts[next];
            if cross2(a, b, c) * ccw_sign <= 1e-4 {
                continue;
            }
            let mut has_inside = false;
            for &other in &indices {
                if other == prev || other == curr || other == next {
                    continue;
                }
                if point_in_tri(pts[other], a, b, c) {
                    has_inside = true;
                    break;
                }
            }
            if !has_inside {
                tris.push([prev as u32, curr as u32, next as u32]);
                indices.remove(i);
                clipped = true;
                break;
            }
        }
        if !clipped {
            // 退化/微自交兜底：切掉面积最小的一只角继续收敛
            let prev = indices[0];
            let curr = indices[1];
            let next = indices[2];
            tris.push([prev as u32, curr as u32, next as u32]);
            indices.remove(1);
        }
    }
    if indices.len() == 3 {
        tris.push([indices[0] as u32, indices[1] as u32, indices[2] as u32]);
    }
    tris
}

pub fn arc_points(cx: f32, cy: f32, rx: f32, ry: f32, start: f32, end: f32, steps: usize) -> Vec<Pos2> {
    (0..=steps)
        .map(|i| {
            let t = i as f32 / steps as f32;
            let a = start + (end - start) * t;
            Pos2::new(cx + rx * a.cos(), cy + ry * a.sin())
        })
        .collect()
}

fn rounded_rect_local(w: f32, h: f32, r_tl: f32, r_tr: f32, r_br: f32, r_bl: f32) -> Vec<Pos2> {
    let mut pts = Vec::with_capacity(32);
    let push_corner = |pts: &mut Vec<Pos2>, cx: f32, cy: f32, rad: f32, a0: f32, a1: f32| {
        if rad <= 0.5 {
            pts.push(Pos2::new(cx + rad * a0.cos(), cy + rad * a0.sin()));
        } else {
            pts.extend(arc_points(cx, cy, rad, rad, a0, a1, 6));
        }
    };
    push_corner(&mut pts, r_tl, r_tl, r_tl, PI, 1.5 * PI);
    push_corner(&mut pts, w - r_tr, r_tr, r_tr, 1.5 * PI, TAU);
    push_corner(&mut pts, w - r_br, h - r_br, r_br, 0.0, FRAC_PI_2);
    push_corner(&mut pts, r_bl, h - r_bl, r_bl, FRAC_PI_2, PI);
    pts
}

fn regular_polygon_local(w: f32, h: f32, sides: usize, start_angle: f32) -> Vec<Pos2> {
    let cx = w * 0.5;
    let cy = h * 0.5;
    let rx = (w * 0.5).max(1.0);
    let ry = (h * 0.5).max(1.0);
    (0..sides)
        .map(|i| {
            let a = start_angle + (i as f32) * TAU / sides as f32;
            Pos2::new(cx + rx * a.cos(), cy + ry * a.sin())
        })
        .collect()
}

pub fn star_local(w: f32, h: f32, points: usize, inner_ratio: f32) -> Vec<Pos2> {
    let cx = w * 0.5;
    let cy = h * 0.5;
    let rx = (w * 0.5).max(1.0);
    let ry = (h * 0.5).max(1.0);
    let r_in = inner_ratio.clamp(0.12, 0.85);
    let total = points * 2;
    (0..total)
        .map(|i| {
            let a = -FRAC_PI_2 + (i as f32) * TAU / total as f32;
            let k = if i % 2 == 0 { 1.0 } else { r_in };
            Pos2::new(cx + rx * k * a.cos(), cy + ry * k * a.sin())
        })
        .collect()
}

fn cubic_bezier(p0: Pos2, p1: Pos2, p2: Pos2, p3: Pos2, steps: usize) -> Vec<Pos2> {
    (0..=steps)
        .map(|i| {
            let t = i as f32 / steps as f32;
            let mt = 1.0 - t;
            let mt2 = mt * mt;
            let t2 = t * t;
            Pos2::new(
                mt2 * mt * p0.x + 3.0 * mt2 * t * p1.x + 3.0 * mt * t2 * p2.x + t2 * t * p3.x,
                mt2 * mt * p0.y + 3.0 * mt2 * t * p1.y + 3.0 * mt * t2 * p2.y + t2 * t * p3.y,
            )
        })
        .collect()
}

fn cloud_contour_local(w: f32, h: f32) -> Vec<Pos2> {
    // 10-puff smooth cloud contour in normalized [0..1]² coordinates
    let puffs: [(f32, f32, f32, f32, f32, f32); 8] = [
        (0.24, 0.42, 0.16, 0.18, PI * 0.72, PI * 1.48),
        (0.42, 0.28, 0.19, 0.21, PI * 1.05, PI * 1.88),
        (0.65, 0.30, 0.18, 0.20, PI * 1.15, PI * 1.98),
        (0.82, 0.47, 0.15, 0.19, -PI * 0.38, PI * 0.42),
        (0.75, 0.68, 0.16, 0.18, -PI * 0.12, PI * 0.62),
        (0.55, 0.74, 0.18, 0.17, PI * 0.08, PI * 0.88),
        (0.32, 0.72, 0.17, 0.17, PI * 0.16, PI * 0.94),
        (0.16, 0.60, 0.13, 0.16, PI * 0.42, PI * 1.18),
    ];
    let mut pts = Vec::with_capacity(64);
    for (cx, cy, rx, ry, a0, a1) in puffs {
        for p in arc_points(cx * w, cy * h, rx * w, ry * h, a0, a1, 5) {
            if pts.last().is_none_or(|&prev: &Pos2| prev.distance_sq(p) > 0.5) {
                pts.push(p);
            }
        }
    }
    pts
}

fn insert_callout_tail(body: &[Pos2], tip: Pos2) -> Vec<Pos2> {
    if body.len() < 4 {
        return body.to_vec();
    }
    let mut cx = 0.0f32;
    let mut cy = 0.0f32;
    for p in body {
        cx += p.x;
        cy += p.y;
    }
    let center = Pos2::new(cx / body.len() as f32, cy / body.len() as f32);
    // Find segment closest to the ray from center -> tip
    let dir = tip - center;
    if dir.length_sq() < 1.0 {
        return body.to_vec();
    }
    let mut best_idx = 0usize;
    let mut best_dist = f32::INFINITY;
    for (i, &p) in body.iter().enumerate() {
        let d = p.distance_sq(tip);
        if d < best_dist {
            best_dist = d;
            best_idx = i;
        }
    }
    // Check if tip is already inside the body bounding box closely
    let prev = body[(best_idx + body.len() - 1) % body.len()];
    let curr = body[best_idx];
    let next = body[(best_idx + 1) % body.len()];
    // Build a clean wedge opening around curr
    let span_a = curr + (prev - curr).normalized() * (prev.distance(curr) * 0.45).min(14.0);
    let span_b = curr + (next - curr).normalized() * (next.distance(curr) * 0.45).min(14.0);
    let mut out = Vec::with_capacity(body.len() + 3);
    for (i, &p) in body.iter().enumerate() {
        if i == best_idx {
            out.push(span_a);
            out.push(tip);
            out.push(span_b);
        } else {
            out.push(p);
        }
    }
    out
}

/// 生成某形状在给定矩形、旋转、翻转与变形参数下的屏幕原语列表。
pub fn build_primitives(
    kind: ShapeKind,
    rect: Rect,
    rot_deg: f32,
    flip_h: bool,
    flip_v: bool,
    adj1: Option<f32>,
    adj2: Option<f32>,
) -> Vec<ShapePrimitive> {
    let frame = ShapeFrame::new(rect, rot_deg, flip_h, flip_v);
    let w = rect.width();
    let h = rect.height();
    let (def1, def2) = kind.default_adjs();
    let a1 = adj1.or(def1).unwrap_or(0.25);
    let a2 = adj2.or(def2).unwrap_or(0.35);

    let map_pts = |local: Vec<Pos2>| -> Vec<Pos2> {
        let safe_w = w.max(1e-3);
        let safe_h = h.max(1e-3);
        local
            .into_iter()
            .map(|p| frame.uv_to_world(p.x / safe_w, p.y / safe_h))
            .collect()
    };

    // 线条/连接符单独处理（允许 w == 0 或 h == 0 的纯水平/垂直线！）
    match kind {
        ShapeKind::Line | ShapeKind::ArrowLine | ShapeKind::DoubleArrowLine => {
            let p0 = frame.uv_to_world(0.0, 0.0);
            let p1 = frame.uv_to_world(1.0, 1.0);
            return vec![ShapePrimitive::Polyline {
                pts: vec![p0, p1],
                arrows: true,
            }];
        }
        ShapeKind::ElbowConnector | ShapeKind::ElbowArrowConnector => {
            let mid = a1.clamp(0.05, 0.95);
            let pts = vec![
                frame.uv_to_world(0.0, 0.0),
                frame.uv_to_world(mid, 0.0),
                frame.uv_to_world(mid, 1.0),
                frame.uv_to_world(1.0, 1.0),
            ];
            return vec![ShapePrimitive::Polyline { pts, arrows: true }];
        }
        ShapeKind::CurvedConnector => {
            let mid = a1.clamp(0.05, 0.95);
            let p0 = frame.uv_to_world(0.0, 0.0);
            let p1 = frame.uv_to_world(mid, 0.0);
            let p2 = frame.uv_to_world(mid, 1.0);
            let p3 = frame.uv_to_world(1.0, 1.0);
            let pts = cubic_bezier(p0, p1, p2, p3, 24);
            return vec![ShapePrimitive::Polyline { pts, arrows: true }];
        }
        _ => {}
    }

    let w = w.max(4.0);
    let h = h.max(4.0);
    let m = w.min(h);

    match kind {
        ShapeKind::TextBox | ShapeKind::Rect | ShapeKind::FlowProcess => {
            vec![ShapePrimitive::Polygon(map_pts(vec![
                Pos2::new(0.0, 0.0),
                Pos2::new(w, 0.0),
                Pos2::new(w, h),
                Pos2::new(0.0, h),
            ]))]
        }
        ShapeKind::RoundedRect => {
            let rad = (m * a1.clamp(0.0, 0.5)).min(m * 0.5);
            vec![ShapePrimitive::Polygon(map_pts(rounded_rect_local(
                w, h, rad, rad, rad, rad,
            )))]
        }
        ShapeKind::RoundSingleCornerRect => {
            let rad = (m * a1.clamp(0.0, 0.5)).min(m * 0.5);
            vec![ShapePrimitive::Polygon(map_pts(rounded_rect_local(
                w, h, 0.0, rad, 0.0, 0.0,
            )))]
        }
        ShapeKind::SnipSingleCornerRect => {
            let cut = (m * a1.clamp(0.0, 0.5)).min(m * 0.5);
            vec![ShapePrimitive::Polygon(map_pts(vec![
                Pos2::new(0.0, 0.0),
                Pos2::new(w - cut, 0.0),
                Pos2::new(w, cut),
                Pos2::new(w, h),
                Pos2::new(0.0, h),
            ]))]
        }
        ShapeKind::SnipSameSideRect => {
            let cut = (m * a1.clamp(0.0, 0.5)).min(m * 0.5);
            vec![ShapePrimitive::Polygon(map_pts(vec![
                Pos2::new(cut, 0.0),
                Pos2::new(w - cut, 0.0),
                Pos2::new(w, cut),
                Pos2::new(w, h),
                Pos2::new(0.0, h),
                Pos2::new(0.0, cut),
            ]))]
        }
        ShapeKind::Ellipse => {
            vec![ShapePrimitive::Polygon(map_pts(regular_polygon_local(
                w, h, 40, 0.0,
            )))]
        }
        ShapeKind::Triangle => {
            let apex = a1.clamp(0.0, 1.0) * w;
            vec![ShapePrimitive::Polygon(map_pts(vec![
                Pos2::new(apex, 0.0),
                Pos2::new(w, h),
                Pos2::new(0.0, h),
            ]))]
        }
        ShapeKind::RightTriangle => {
            vec![ShapePrimitive::Polygon(map_pts(vec![
                Pos2::new(0.0, 0.0),
                Pos2::new(w, h),
                Pos2::new(0.0, h),
            ]))]
        }
        ShapeKind::Parallelogram => {
            let skew = (w * a1.clamp(0.0, 0.48)).min(w * 0.48);
            vec![ShapePrimitive::Polygon(map_pts(vec![
                Pos2::new(skew, 0.0),
                Pos2::new(w, 0.0),
                Pos2::new(w - skew, h),
                Pos2::new(0.0, h),
            ]))]
        }
        ShapeKind::FlowData => {
            // ECMA-376 `flowChartInputOutput` has fixed 1/5 slant and no `<a:avLst>` guide.
            let skew = w * 0.20;
            vec![ShapePrimitive::Polygon(map_pts(vec![
                Pos2::new(skew, 0.0),
                Pos2::new(w, 0.0),
                Pos2::new(w - skew, h),
                Pos2::new(0.0, h),
            ]))]
        }
        ShapeKind::Trapezoid => {
            let inset = (w * a1.clamp(0.0, 0.45)).min(w * 0.45);
            vec![ShapePrimitive::Polygon(map_pts(vec![
                Pos2::new(inset, 0.0),
                Pos2::new(w - inset, 0.0),
                Pos2::new(w, h),
                Pos2::new(0.0, h),
            ]))]
        }
        ShapeKind::Diamond | ShapeKind::FlowDecision => {
            vec![ShapePrimitive::Polygon(map_pts(vec![
                Pos2::new(w * 0.5, 0.0),
                Pos2::new(w, h * 0.5),
                Pos2::new(w * 0.5, h),
                Pos2::new(0.0, h * 0.5),
            ]))]
        }
        ShapeKind::Pentagon => {
            vec![ShapePrimitive::Polygon(map_pts(regular_polygon_local(
                w, h, 5, -FRAC_PI_2,
            )))]
        }
        ShapeKind::Hexagon => {
            let dx = (w * a1.clamp(0.05, 0.45)).min(w * 0.45);
            vec![ShapePrimitive::Polygon(map_pts(vec![
                Pos2::new(dx, 0.0),
                Pos2::new(w - dx, 0.0),
                Pos2::new(w, h * 0.5),
                Pos2::new(w - dx, h),
                Pos2::new(dx, h),
                Pos2::new(0.0, h * 0.5),
            ]))]
        }
        ShapeKind::Octagon => {
            let k = a1.clamp(0.05, 0.45);
            let dx = w * k;
            let dy = h * k;
            vec![ShapePrimitive::Polygon(map_pts(vec![
                Pos2::new(dx, 0.0),
                Pos2::new(w - dx, 0.0),
                Pos2::new(w, dy),
                Pos2::new(w, h - dy),
                Pos2::new(w - dx, h),
                Pos2::new(dx, h),
                Pos2::new(0.0, h - dy),
                Pos2::new(0.0, dy),
            ]))]
        }
        ShapeKind::Plus => {
            let arm = a1.clamp(0.10, 0.85);
            let x0 = w * (0.5 - arm * 0.5);
            let x1 = w * (0.5 + arm * 0.5);
            let y0 = h * (0.5 - arm * 0.5);
            let y1 = h * (0.5 + arm * 0.5);
            vec![ShapePrimitive::Polygon(map_pts(vec![
                Pos2::new(x0, 0.0),
                Pos2::new(x1, 0.0),
                Pos2::new(x1, y0),
                Pos2::new(w, y0),
                Pos2::new(w, y1),
                Pos2::new(x1, y1),
                Pos2::new(x1, h),
                Pos2::new(x0, h),
                Pos2::new(x0, y1),
                Pos2::new(0.0, y1),
                Pos2::new(0.0, y0),
                Pos2::new(x0, y0),
            ]))]
        }
        ShapeKind::Donut => {
            let thick = a1.clamp(0.08, 0.46);
            let n = 40;
            let outer = regular_polygon_local(w, h, n, 0.0);
            let cx = w * 0.5;
            let cy = h * 0.5;
            let irx = (w * (0.5 - thick)).max(1.0);
            let iry = (h * (0.5 - thick)).max(1.0);
            let inner: Vec<Pos2> = (0..n)
                .map(|i| {
                    let a = (i as f32) * TAU / n as f32;
                    Pos2::new(cx + irx * a.cos(), cy + iry * a.sin())
                })
                .collect();
            vec![ShapePrimitive::Ring {
                outer: map_pts(outer),
                inner: map_pts(inner),
            }]
        }
        ShapeKind::Heart => {
            let mut pts = Vec::with_capacity(48);
            let c = |x: f32, y: f32| Pos2::new(x * w, y * h);
            pts.extend(cubic_bezier(
                c(0.50, 0.24),
                c(0.42, 0.02),
                c(0.05, 0.02),
                c(0.05, 0.34),
                12,
            ));
            pts.extend(cubic_bezier(
                c(0.05, 0.34),
                c(0.05, 0.62),
                c(0.32, 0.78),
                c(0.50, 0.98),
                12,
            ));
            pts.extend(cubic_bezier(
                c(0.50, 0.98),
                c(0.68, 0.78),
                c(0.95, 0.62),
                c(0.95, 0.34),
                12,
            ));
            pts.extend(cubic_bezier(
                c(0.95, 0.34),
                c(0.95, 0.02),
                c(0.58, 0.02),
                c(0.50, 0.24),
                12,
            ));
            pts.dedup_by(|a, b| a.distance_sq(*b) < 0.25);
            vec![ShapePrimitive::Polygon(map_pts(pts))]
        }
        ShapeKind::LightningBolt => {
            let p = |x: f32, y: f32| Pos2::new(x * w, y * h);
            vec![ShapePrimitive::Polygon(map_pts(vec![
                p(0.42, 0.0),
                p(0.84, 0.0),
                p(0.56, 0.38),
                p(0.80, 0.38),
                p(0.24, 1.0),
                p(0.44, 0.54),
                p(0.18, 0.54),
            ]))]
        }
        ShapeKind::Cloud => {
            vec![ShapePrimitive::Polygon(map_pts(cloud_contour_local(w, h)))]
        }
        ShapeKind::LeftBrace => {
            let c = |x: f32, y: f32| Pos2::new(x * w, y * h);
            let mut pts = Vec::with_capacity(32);
            pts.extend(cubic_bezier(
                c(0.92, 0.02),
                c(0.45, 0.02),
                c(0.52, 0.14),
                c(0.52, 0.34),
                8,
            ));
            pts.extend(cubic_bezier(
                c(0.52, 0.34),
                c(0.52, 0.46),
                c(0.32, 0.50),
                c(0.08, 0.50),
                8,
            ));
            pts.extend(cubic_bezier(
                c(0.08, 0.50),
                c(0.32, 0.50),
                c(0.52, 0.54),
                c(0.52, 0.66),
                8,
            ));
            pts.extend(cubic_bezier(
                c(0.52, 0.66),
                c(0.52, 0.86),
                c(0.45, 0.98),
                c(0.92, 0.98),
                8,
            ));
            vec![ShapePrimitive::Polyline {
                pts: map_pts(pts),
                arrows: false,
            }]
        }
        ShapeKind::RightBrace => {
            let c = |x: f32, y: f32| Pos2::new(x * w, y * h);
            let mut pts = Vec::with_capacity(32);
            pts.extend(cubic_bezier(
                c(0.08, 0.02),
                c(0.55, 0.02),
                c(0.48, 0.14),
                c(0.48, 0.34),
                8,
            ));
            pts.extend(cubic_bezier(
                c(0.48, 0.34),
                c(0.48, 0.46),
                c(0.68, 0.50),
                c(0.92, 0.50),
                8,
            ));
            pts.extend(cubic_bezier(
                c(0.92, 0.50),
                c(0.68, 0.50),
                c(0.48, 0.54),
                c(0.48, 0.66),
                8,
            ));
            pts.extend(cubic_bezier(
                c(0.48, 0.66),
                c(0.48, 0.86),
                c(0.55, 0.98),
                c(0.08, 0.98),
                8,
            ));
            vec![ShapePrimitive::Polyline {
                pts: map_pts(pts),
                arrows: false,
            }]
        }
        ShapeKind::RightArrow => {
            let shaft = a1.clamp(0.15, 0.92);
            let head = a2.clamp(0.10, 0.88);
            let hx = w * (1.0 - head);
            let sy0 = h * (0.5 - shaft * 0.5);
            let sy1 = h * (0.5 + shaft * 0.5);
            vec![ShapePrimitive::Polygon(map_pts(vec![
                Pos2::new(0.0, sy0),
                Pos2::new(hx, sy0),
                Pos2::new(hx, 0.0),
                Pos2::new(w, h * 0.5),
                Pos2::new(hx, h),
                Pos2::new(hx, sy1),
                Pos2::new(0.0, sy1),
            ]))]
        }
        ShapeKind::LeftArrow => {
            let shaft = a1.clamp(0.15, 0.92);
            let head = a2.clamp(0.10, 0.88);
            let hx = w * head;
            let sy0 = h * (0.5 - shaft * 0.5);
            let sy1 = h * (0.5 + shaft * 0.5);
            vec![ShapePrimitive::Polygon(map_pts(vec![
                Pos2::new(0.0, h * 0.5),
                Pos2::new(hx, 0.0),
                Pos2::new(hx, sy0),
                Pos2::new(w, sy0),
                Pos2::new(w, sy1),
                Pos2::new(hx, sy1),
                Pos2::new(hx, h),
            ]))]
        }
        ShapeKind::UpArrow => {
            let shaft = a1.clamp(0.15, 0.92);
            let head = a2.clamp(0.10, 0.88);
            let hy = h * head;
            let sx0 = w * (0.5 - shaft * 0.5);
            let sx1 = w * (0.5 + shaft * 0.5);
            vec![ShapePrimitive::Polygon(map_pts(vec![
                Pos2::new(w * 0.5, 0.0),
                Pos2::new(w, hy),
                Pos2::new(sx1, hy),
                Pos2::new(sx1, h),
                Pos2::new(sx0, h),
                Pos2::new(sx0, hy),
                Pos2::new(0.0, hy),
            ]))]
        }
        ShapeKind::DownArrow => {
            let shaft = a1.clamp(0.15, 0.92);
            let head = a2.clamp(0.10, 0.88);
            let hy = h * (1.0 - head);
            let sx0 = w * (0.5 - shaft * 0.5);
            let sx1 = w * (0.5 + shaft * 0.5);
            vec![ShapePrimitive::Polygon(map_pts(vec![
                Pos2::new(sx0, 0.0),
                Pos2::new(sx1, 0.0),
                Pos2::new(sx1, hy),
                Pos2::new(w, hy),
                Pos2::new(w * 0.5, h),
                Pos2::new(0.0, hy),
                Pos2::new(sx0, hy),
            ]))]
        }
        ShapeKind::LeftRightArrow => {
            let shaft = a1.clamp(0.15, 0.92);
            let head = a2.clamp(0.10, 0.48);
            let lx = w * head;
            let rx = w * (1.0 - head);
            let sy0 = h * (0.5 - shaft * 0.5);
            let sy1 = h * (0.5 + shaft * 0.5);
            vec![ShapePrimitive::Polygon(map_pts(vec![
                Pos2::new(0.0, h * 0.5),
                Pos2::new(lx, 0.0),
                Pos2::new(lx, sy0),
                Pos2::new(rx, sy0),
                Pos2::new(rx, 0.0),
                Pos2::new(w, h * 0.5),
                Pos2::new(rx, h),
                Pos2::new(rx, sy1),
                Pos2::new(lx, sy1),
                Pos2::new(lx, h),
            ]))]
        }
        ShapeKind::UpDownArrow => {
            let shaft = a1.clamp(0.15, 0.92);
            let head = a2.clamp(0.10, 0.48);
            let ty = h * head;
            let by = h * (1.0 - head);
            let sx0 = w * (0.5 - shaft * 0.5);
            let sx1 = w * (0.5 + shaft * 0.5);
            vec![ShapePrimitive::Polygon(map_pts(vec![
                Pos2::new(w * 0.5, 0.0),
                Pos2::new(w, ty),
                Pos2::new(sx1, ty),
                Pos2::new(sx1, by),
                Pos2::new(w, by),
                Pos2::new(w * 0.5, h),
                Pos2::new(0.0, by),
                Pos2::new(sx0, by),
                Pos2::new(sx0, ty),
                Pos2::new(0.0, ty),
            ]))]
        }
        ShapeKind::QuadArrow => {
            let p = |x: f32, y: f32| Pos2::new(x * w, y * h);
            vec![ShapePrimitive::Polygon(map_pts(vec![
                p(0.50, 0.00),
                p(0.68, 0.22),
                p(0.58, 0.22),
                p(0.58, 0.42),
                p(0.78, 0.42),
                p(0.78, 0.32),
                p(1.00, 0.50),
                p(0.78, 0.68),
                p(0.78, 0.58),
                p(0.58, 0.58),
                p(0.58, 0.78),
                p(0.68, 0.78),
                p(0.50, 1.00),
                p(0.32, 0.78),
                p(0.42, 0.78),
                p(0.42, 0.58),
                p(0.22, 0.58),
                p(0.22, 0.68),
                p(0.00, 0.50),
                p(0.22, 0.32),
                p(0.22, 0.42),
                p(0.42, 0.42),
                p(0.42, 0.22),
                p(0.32, 0.22),
            ]))]
        }
        ShapeKind::Chevron => {
            let tip = (w * a1.clamp(0.06, 0.60)).min(w * 0.60);
            vec![ShapePrimitive::Polygon(map_pts(vec![
                Pos2::new(0.0, 0.0),
                Pos2::new(w - tip, 0.0),
                Pos2::new(w, h * 0.5),
                Pos2::new(w - tip, h),
                Pos2::new(0.0, h),
                Pos2::new(tip, h * 0.5),
            ]))]
        }
        ShapeKind::PentagonArrow => {
            let tip = (w * a1.clamp(0.06, 0.65)).min(w * 0.65);
            vec![ShapePrimitive::Polygon(map_pts(vec![
                Pos2::new(0.0, 0.0),
                Pos2::new(w - tip, 0.0),
                Pos2::new(w, h * 0.5),
                Pos2::new(w - tip, h),
                Pos2::new(0.0, h),
            ]))]
        }
        ShapeKind::FlowTerminator => {
            let rad = (m * 0.5).min(w * 0.45);
            vec![ShapePrimitive::Polygon(map_pts(rounded_rect_local(
                w, h, rad, rad, rad, rad,
            )))]
        }
        ShapeKind::FlowDocument => {
            let mut pts = vec![Pos2::new(0.0, 0.0), Pos2::new(w, 0.0), Pos2::new(w, h * 0.84)];
            pts.extend(cubic_bezier(
                Pos2::new(w, h * 0.84),
                Pos2::new(w * 0.68, h * 0.66),
                Pos2::new(w * 0.34, h * 1.06),
                Pos2::new(0.0, h * 0.88),
                16,
            ));
            vec![ShapePrimitive::Polygon(map_pts(pts))]
        }
        ShapeKind::FlowDatabase => {
            let ry = (h * 0.16).clamp(3.0, 22.0);
            let mut body = Vec::with_capacity(40);
            body.extend(arc_points(w * 0.5, ry, w * 0.5, ry, PI, TAU, 16));
            body.extend(arc_points(w * 0.5, h - ry, w * 0.5, ry, 0.0, PI, 16));
            let top_rim = arc_points(w * 0.5, ry, w * 0.5, ry, 0.0, PI, 16);
            vec![
                ShapePrimitive::Polygon(map_pts(body)),
                ShapePrimitive::Polyline {
                    pts: map_pts(top_rim),
                    arrows: false,
                },
            ]
        }
        ShapeKind::Star4 => vec![ShapePrimitive::Polygon(map_pts(star_local(w, h, 4, a1)))],
        ShapeKind::Star5 => vec![ShapePrimitive::Polygon(map_pts(star_local(w, h, 5, a1)))],
        ShapeKind::Star6 => vec![ShapePrimitive::Polygon(map_pts(star_local(w, h, 6, a1)))],
        ShapeKind::Star8 => vec![ShapePrimitive::Polygon(map_pts(star_local(w, h, 8, a1)))],
        ShapeKind::RibbonBanner => {
            let p = |x: f32, y: f32| Pos2::new(x * w, y * h);
            let outer = vec![
                p(0.16, 0.06),
                p(0.84, 0.06),
                p(0.84, 0.28),
                p(1.00, 0.28),
                p(0.92, 0.56),
                p(1.00, 0.88),
                p(0.74, 0.88),
                p(0.74, 0.72),
                p(0.26, 0.72),
                p(0.26, 0.88),
                p(0.00, 0.88),
                p(0.08, 0.56),
                p(0.00, 0.28),
                p(0.16, 0.28),
            ];
            let fold_l = vec![p(0.16, 0.28), p(0.16, 0.72), p(0.26, 0.72)];
            let fold_r = vec![p(0.84, 0.28), p(0.84, 0.72), p(0.74, 0.72)];
            vec![
                ShapePrimitive::Polygon(map_pts(outer)),
                ShapePrimitive::Polyline {
                    pts: map_pts(fold_l),
                    arrows: false,
                },
                ShapePrimitive::Polyline {
                    pts: map_pts(fold_r),
                    arrows: false,
                },
            ]
        }
        ShapeKind::Callout => {
            let rad = (m * 0.16).clamp(4.0, 18.0);
            let body = rounded_rect_local(w, h, rad, rad, rad, rad);
            let tip = Pos2::new((0.5 + a1) * w, (0.5 + a2) * h);
            vec![ShapePrimitive::Polygon(map_pts(insert_callout_tail(&body, tip)))]
        }
        ShapeKind::RectCallout => {
            let body = vec![
                Pos2::new(0.0, 0.0),
                Pos2::new(w * 0.5, 0.0),
                Pos2::new(w, 0.0),
                Pos2::new(w, h * 0.5),
                Pos2::new(w, h),
                Pos2::new(w * 0.5, h),
                Pos2::new(0.0, h),
                Pos2::new(0.0, h * 0.5),
            ];
            let tip = Pos2::new((0.5 + a1) * w, (0.5 + a2) * h);
            vec![ShapePrimitive::Polygon(map_pts(insert_callout_tail(&body, tip)))]
        }
        ShapeKind::OvalCallout => {
            let body = regular_polygon_local(w, h, 36, 0.0);
            let tip = Pos2::new((0.5 + a1) * w, (0.5 + a2) * h);
            vec![ShapePrimitive::Polygon(map_pts(insert_callout_tail(&body, tip)))]
        }
        ShapeKind::CloudCallout => {
            let body = cloud_contour_local(w, h);
            let tip = Pos2::new((0.5 + a1) * w, (0.5 + a2) * h);
            // 云形标注：主云体 + 两个递减气泡指向尖端
            let c = Pos2::new(w * 0.5, h * 0.5);
            let b1_c = c + (tip - c) * 0.72;
            let b2_c = tip;
            let r1 = (m * 0.09).clamp(3.0, 10.0);
            let r2 = (m * 0.055).clamp(2.0, 6.0);
            let bubble = |bc: Pos2, r: f32| -> Vec<Pos2> {
                (0..16)
                    .map(|i| {
                        let a = (i as f32) * TAU / 16.0;
                        Pos2::new(bc.x + r * a.cos(), bc.y + r * a.sin())
                    })
                    .collect()
            };
            vec![
                ShapePrimitive::Polygon(map_pts(body)),
                ShapePrimitive::Polygon(map_pts(bubble(b1_c, r1))),
                ShapePrimitive::Polygon(map_pts(bubble(b2_c, r2))),
            ]
        }
        // 已在上方线条分支 return
        ShapeKind::Line
        | ShapeKind::ArrowLine
        | ShapeKind::DoubleArrowLine
        | ShapeKind::ElbowConnector
        | ShapeKind::ElbowArrowConnector
        | ShapeKind::CurvedConnector => Vec::new(),
    }
}
