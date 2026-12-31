//! 界面基座：照 Excel 365 的尺寸与配色重做。
//!
//! 参考值来自本机 Excel 16.0 的 UIA 实测（96 DPI，窗口客户区坐标）：
//! 标题栏 48、页签行 30、功能区 102、编辑栏 44、列头 19、行头 29、
//! 默认列宽 72、默认行高 19、工作表标签条 32、状态栏 22。
//!
//! 所有尺寸集中在这里，别再往各处写魔法数字。

use eframe::egui::{
    self, Align2, Color32, FontFamily, FontId, Rect, Response, RichText, Sense, Stroke, Vec2,
};
use crate::ui_icons::{self, Icon};
use std::cell::Cell;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

mod range_input;
pub(crate) use range_input::{
    RangePickAction, finish_pick_frame, pick_button, pick_input, pick_requested, pick_returning, picked_sheet,
    pick_sheet_input, range_input, range_pick_bar, return_pick,
};
pub(crate) use crate::app_dialogs::range_picker::PickField;
mod slider;
pub(crate) use slider::{slider_edit_finished, vector_zoom_slider, VectorSlider};
mod checkmark;
pub(crate) use checkmark::{checkbox, checkbox_enabled, paint_tristate_check};
mod actions;
mod list_table;
pub(crate) use list_table::*;
pub(crate) use actions::*;
pub(crate) mod workspace_panels;

/// CELLAN 品牌主强调色默认值（极光钴蓝 Aurora Cobalt `#2563EB`，与 `theme::AppAccent::Cobalt` 一致；仅测试断言保留）。
#[cfg(test)]
pub const ACCENT: Color32 = Color32::from_rgb(37, 99, 235);

/// CELLAN 品牌色板：Material 3 双区极光流体 2×2 C-网格（蓝紫电光 C + 青翠翡翠叠角协同格）。
/// `BRAND_NAVY` 保持高对比度墨水深蓝（仅测试断言保留，生产代码统一通过 `palette().brand_ink()` 获取）。
#[cfg(test)]
pub const BRAND_NAVY: Color32 = Color32::from_rgb(31, 69, 158);
#[allow(dead_code)]
pub const BRAND_MINT: Color32 = Color32::from_rgb(16, 185, 129);
#[allow(dead_code)]
pub const BRAND_AQUA: Color32 = Color32::from_rgb(6, 182, 212);
#[allow(dead_code)]
pub const BRAND_AQUA_LIGHT: Color32 = Color32::from_rgb(153, 246, 228);

/// 卡片圆角：功能区卡片 8px
pub const CARD_R: u8 = crate::tokens::surface::CARD_R;
/// 语义表面圆角：控件 4px / 胶囊 6px / 卡片与弹窗 8px
#[allow(dead_code)]
pub const SURFACE_RADIUS_CONTROL: u8 = crate::tokens::surface::CONTROL_R;
#[allow(dead_code)]
pub const SURFACE_RADIUS_PILL: u8 = crate::tokens::surface::PILL_R;
#[allow(dead_code)]
pub const SURFACE_RADIUS_CARD: u8 = crate::tokens::surface::CARD_R;
#[allow(dead_code)]
pub const SURFACE_RADIUS_DIALOG: u8 = crate::tokens::surface::DIALOG_R;
/// 单行精简功能区高度（约 38px）
#[allow(dead_code)]
pub const COMPACT_RIBBON_H: f32 = crate::tokens::surface::COMPACT_RIBBON_H;
/// 统一折线箭头描边宽度（与 Lucide/Fluent-2 12-18px 小图标视觉字重对齐）
pub const CARET_STROKE_W: f32 = 1.25;

const BRAND_LOGO_C_COLORS: ([f32; 3], [f32; 3], [f32; 3]) = (
    [99.0, 102.0, 241.0],  // #6366F1
    [59.0, 130.0, 246.0],  // #3B82F6
    [14.0, 165.0, 233.0],  // #0EA5E9
);

#[inline]
fn brand_rgb_lerp(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    let t = t.clamp(0.0, 1.0);
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
    ]
}

#[inline]
fn brand_lin_t(x: f32, y: f32, x1: f32, y1: f32, x2: f32, y2: f32) -> f32 {
    let dx = x2 - x1;
    let dy = y2 - y1;
    (((x - x1) * dx + (y - y1) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0)
}

#[inline]
fn brand_rad_t(x: f32, y: f32, cx: f32, cy: f32, r: f32) -> f32 {
    ((x - cx).hypot(y - cy) / r).clamp(0.0, 1.0)
}

#[inline]
fn brand_stop3_alpha(t: f32, c0: [f32; 3], a0: f32, m: f32, c1: [f32; 3], a1: f32) -> ([f32; 3], f32) {
    if t <= m {
        let k = (t / m).clamp(0.0, 1.0);
        (brand_rgb_lerp(c0, c1, k), a0 + (a1 - a0) * k)
    } else {
        let k = ((t - m) / (1.0 - m)).clamp(0.0, 1.0);
        (c1, a1 * (1.0 - k))
    }
}

#[inline]
fn brand_to_color32(rgb: [f32; 3]) -> Color32 {
    Color32::from_rgb(
        rgb[0].round().clamp(0.0, 255.0) as u8,
        rgb[1].round().clamp(0.0, 255.0) as u8,
        rgb[2].round().clamp(0.0, 255.0) as u8,
    )
}

/// 精确还原 `assets/logo.svg` 左侧 C 环的双区极光流体渐变（240×240 坐标系）。
fn brand_eval_c_rgb(x: f32, y: f32) -> [f32; 3] {
    let (c0, c1, c2) = BRAND_LOGO_C_COLORS;
    let tb = brand_lin_t(x, y, 12.0, 16.0, 114.0, 224.0);
    let mut rgb = if tb <= 0.48 {
        brand_rgb_lerp(c0, c1, tb / 0.48)
    } else {
        brand_rgb_lerp(c1, c2, (tb - 0.48) / 0.52)
    };
    let (b1_c, b1_a) = brand_stop3_alpha(
        brand_rad_t(x, y, 30.0, 40.0, 110.0),
        [99.0, 102.0, 241.0],
        1.0,
        0.55,
        [79.0, 70.0, 229.0],
        0.40,
    );
    rgb = brand_rgb_lerp(rgb, b1_c, b1_a);
    let (b2_c, b2_a) = brand_stop3_alpha(
        brand_rad_t(x, y, 95.0, 206.0, 105.0),
        [34.0, 211.0, 238.0],
        1.0,
        0.55,
        [6.0, 182.0, 212.0],
        0.50,
    );
    brand_rgb_lerp(rgb, b2_c, b2_a)
}

/// 精确还原 `assets/logo.svg` 右侧双格的青翠翡翠流体渐变（240×240 坐标系）。
fn brand_eval_r_rgb(x: f32, y: f32) -> [f32; 3] {
    let tb = brand_lin_t(x, y, 132.0, 16.0, 228.0, 224.0);
    let mut rgb = if tb <= 0.46 {
        brand_rgb_lerp([6.0, 182.0, 212.0], [16.0, 185.0, 129.0], tb / 0.46)
    } else {
        brand_rgb_lerp([16.0, 185.0, 129.0], [52.0, 211.0, 153.0], (tb - 0.46) / 0.54)
    };
    let (b1_c, b1_a) = brand_stop3_alpha(
        brand_rad_t(x, y, 145.0, 30.0, 100.0),
        [56.0, 189.0, 248.0],
        1.0,
        0.55,
        [6.0, 182.0, 212.0],
        0.55,
    );
    rgb = brand_rgb_lerp(rgb, b1_c, b1_a);
    let (b2_c, b2_a) = brand_stop3_alpha(
        brand_rad_t(x, y, 222.0, 110.0, 95.0),
        [5.0, 150.0, 105.0],
        1.0,
        0.60,
        [5.0, 150.0, 105.0],
        0.35,
    );
    rgb = brand_rgb_lerp(rgb, b2_c, b2_a);
    let (b3_c, b3_a) = brand_stop3_alpha(
        brand_rad_t(x, y, 215.0, 215.0, 110.0),
        [110.0, 231.0, 183.0],
        1.0,
        0.55,
        [52.0, 211.0, 153.0],
        0.55,
    );
    brand_rgb_lerp(rgb, b3_c, b3_a)
}

/// 精确还原 `assets/logo.svg` 右下 Material 3 叠角叠加在底格上的混合色（240×240 坐标系）。
fn brand_eval_fold_rgb(x: f32, y: f32) -> [f32; 3] {
    let base = brand_eval_r_rgb(x, y);
    let tf = brand_lin_t(x, y, 132.0, 128.0, 188.0, 184.0);
    let fc = brand_rgb_lerp([236.0, 253.0, 245.0], [153.0, 246.0, 228.0], tf);
    let fa = 0.72 + (0.35 - 0.72) * tf;
    brand_rgb_lerp(base, fc, fa)
}

/// 计算顺时针闭合多边形每个顶点的单位外法线（屏幕坐标 y 向下），用于 sRGB 零白边羽化抗锯齿。
fn brand_cw_outward_normals(pts: &[egui::Pos2]) -> Vec<Vec2> {
    let n = pts.len();
    let mut edge_n = Vec::with_capacity(n);
    for i in 0..n {
        let a = pts[i];
        let b = pts[(i + 1) % n];
        let d = b - a;
        let len = d.length();
        if len > 1e-5 {
            edge_n.push(Vec2::new(d.y / len, -d.x / len));
        } else {
            edge_n.push(Vec2::ZERO);
        }
    }
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let n0 = edge_n[(i + n - 1) % n];
        let n1 = edge_n[i];
        let sum = n0 + n1;
        let len = sum.length();
        if len > 1e-4 {
            let dir = sum / len;
            let cos_half = dir.dot(n1).max(0.62);
            out.push(dir / cos_half);
        } else {
            out.push(n1);
        }
    }
    out
}

/// 纯矢量绘制 CELLAN 品牌标志（240×240 归一化坐标系，与 `assets/logo.svg`、`assets/app.ico` 严格同源）。
/// 结构：Material 3 双区极光流体 2×2 C-网格——左侧紫蓝→天青流畅 C 环，右上天青→翡翠格，
/// 右下翡翠→薄荷格配 Material 3 叠角。全程采用逐顶点 sRGB 渐变三角网 + 零白边羽化抗锯齿，
/// 彻底规避 SRGB 纹理线性采样产生的边缘白晕，在任意尺寸与 DPI 下均锐利顺滑。
pub fn draw_brand_logo(painter: &egui::Painter, rect: Rect) {
    let side = rect.width().min(rect.height());
    if side < 6.0 {
        return;
    }
    let ppp = painter.pixels_per_point().max(1.0);
    let x0 = ((rect.center().x - side * 0.5) * ppp).round() / ppp;
    let y0 = ((rect.center().y - side * 0.5) * ppp).round() / ppp;
    let sq = Rect::from_min_size(egui::pos2(x0, y0), Vec2::splat(side));
    let to_screen = |x: f32, y: f32| egui::pos2(sq.left() + x / 240.0 * side, sq.top() + y / 240.0 * side);
    let to_logo = |p: egui::Pos2| ((p.x - sq.left()) / side * 240.0, (p.y - sq.top()) / side * 240.0);
    let half_f = (0.5 / ppp).min(side * 0.04);

    let mut mesh = egui::epaint::Mesh::default();

    // 通用凸多边形渐变填充（同心 3 环加密渐变 + 外圈 sRGB 羽化抗锯齿，可选仅羽化部分边）
    let fill_convex_grad = |mesh: &mut egui::epaint::Mesh,
                            logo_pts: &[(f32, f32)],
                            feather_edges: Option<&[bool]>,
                            eval_rgb: &dyn Fn(f32, f32) -> [f32; 3]| {
        let n = logo_pts.len();
        if n < 3 {
            return;
        }
        let scr_pts: Vec<egui::Pos2> = logo_pts.iter().map(|&(x, y)| to_screen(x, y)).collect();
        let normals = brand_cw_outward_normals(&scr_pts);

        // 内缩半像素得到内轮廓（不透明）；外扩半像素得到羽化外轮廓（全零透明）。
        // 即使某条边在 `feather_edges` 中关闭外羽化，也统一沿法线内缩半像素，
        // 保证叠层与底格的外轮廓逐像素精确重合、不露底缝也不外溢。
        let mut inner = Vec::with_capacity(n);
        let mut outer = Vec::with_capacity(n);
        for i in 0..n {
            let shift = normals[i] * half_f;
            inner.push(scr_pts[i] - shift);
            outer.push(scr_pts[i] + shift);
        }

        // 质心 + 3 圈同心细分环，确保径向光晕在块内部无比顺滑
        let mut cx = 0.0f32;
        let mut cy = 0.0f32;
        for &(x, y) in logo_pts {
            cx += x;
            cy += y;
        }
        cx /= n as f32;
        cy /= n as f32;
        let center_scr = to_screen(cx, cy);
        let center_idx = mesh.vertices.len() as u32;
        mesh.colored_vertex(center_scr, brand_to_color32(eval_rgb(cx, cy)));

        let ring_t = [0.38f32, 0.72f32, 1.0f32];
        let mut ring_bases = [0u32; 3];
        for (ri, &t) in ring_t.iter().enumerate() {
            ring_bases[ri] = mesh.vertices.len() as u32;
            for i in 0..n {
                let p = if ri == 2 {
                    inner[i]
                } else {
                    egui::pos2(
                        center_scr.x + (inner[i].x - center_scr.x) * t,
                        center_scr.y + (inner[i].y - center_scr.y) * t,
                    )
                };
                let (lx, ly) = to_logo(p);
                mesh.colored_vertex(p, brand_to_color32(eval_rgb(lx, ly)));
            }
        }
        // 中心到第 0 环
        for i in 0..n as u32 {
            let next = (i + 1) % (n as u32);
            mesh.add_triangle(center_idx, ring_bases[0] + i, ring_bases[0] + next);
        }
        // 环与环之间
        for ri in 0..2 {
            let b0 = ring_bases[ri];
            let b1 = ring_bases[ri + 1];
            for i in 0..n as u32 {
                let next = (i + 1) % (n as u32);
                mesh.add_triangle(b0 + i, b1 + i, b1 + next);
                mesh.add_triangle(b0 + i, b1 + next, b0 + next);
            }
        }
        // 外圈羽化抗锯齿带（sRGB 线性到 TRANSPARENT，绝对零白边）
        let in_base = ring_bases[2];
        let out_base = mesh.vertices.len() as u32;
        for &p in &outer {
            mesh.colored_vertex(p, Color32::TRANSPARENT);
        }
        for i in 0..n {
            if let Some(mask) = feather_edges {
                if !mask[i] {
                    continue;
                }
            }
            let iu = i as u32;
            let nu = ((i + 1) % n) as u32;
            mesh.add_triangle(in_base + iu, out_base + iu, out_base + nu);
            mesh.add_triangle(in_base + iu, out_base + nu, in_base + nu);
        }
    };

    // 构造顺时针圆角矩形点列（每角 8 段圆弧）
    let build_rrect = |x: f32, y: f32, w: f32, h: f32, rad: [f32; 4]| -> Vec<(f32, f32)> {
        const SEG: usize = 7;
        let [nw, ne, se, sw] = rad;
        let corners = [
            (x + w - ne, y + ne, ne, -std::f32::consts::FRAC_PI_2, 0.0f32, (x + w, y)),
            (x + w - se, y + h - se, se, 0.0, std::f32::consts::FRAC_PI_2, (x + w, y + h)),
            (x + sw, y + h - sw, sw, std::f32::consts::FRAC_PI_2, std::f32::consts::PI, (x, y + h)),
            (x + nw, y + nw, nw, std::f32::consts::PI, 1.5 * std::f32::consts::PI, (x, y)),
        ];
        let mut pts = Vec::with_capacity(4 * (SEG + 1));
        for (cx, cy, r, a0, a1, corner) in corners {
            if r <= 0.05 {
                pts.push(corner);
            } else {
                for k in 0..=SEG {
                    let a = a0 + (a1 - a0) * (k as f32 / SEG as f32);
                    pts.push((cx + r * a.cos(), cy + r * a.sin()));
                }
            }
        }
        pts
    };

    // ---------------- 1. 左侧紫蓝→天青 C 环（无自交连续条带 + 闭合外轮廓零白边羽化） ----------------
    {
        let mut outer_side: Vec<(f32, f32)> = Vec::with_capacity(48);
        let mut inner_side: Vec<(f32, f32)> = Vec::with_capacity(48);
        let push_pair = |o: &mut Vec<(f32, f32)>, i: &mut Vec<(f32, f32)>, op: (f32, f32), ip: (f32, f32)| {
            o.push(op);
            i.push(ip);
        };

        // 上臂右端圆头：从右中点 (114, 38) 分开沿右上/右下 r=14 圆弧到 x=100
        push_pair(&mut outer_side, &mut inner_side, (114.0, 34.0), (114.0, 42.0));
        const CAP_SEG: usize = 6;
        for k in 0..=CAP_SEG {
            let t = k as f32 / CAP_SEG as f32;
            let ao = -std::f32::consts::FRAC_PI_2 * t;
            let ai = std::f32::consts::FRAC_PI_2 * t;
            push_pair(
                &mut outer_side,
                &mut inner_side,
                (100.0 + 14.0 * ao.cos(), 30.0 + 14.0 * ao.sin()),
                (100.0 + 14.0 * ai.cos(), 46.0 + 14.0 * ai.sin()),
            );
        }
        // 上横臂
        for k in 1..=3 {
            let t = k as f32 / 3.0;
            push_pair(
                &mut outer_side,
                &mut inner_side,
                (100.0 + (36.0 - 100.0) * t, 16.0),
                (100.0 + (68.0 - 100.0) * t, 60.0),
            );
        }
        // 左上弯角（外 r=24 圆心 (36,40)，内 r=14 圆心 (68,74)，同步转角 -90° -> -180°）
        const BEND_SEG: usize = 8;
        for k in 1..=BEND_SEG {
            let a = -std::f32::consts::FRAC_PI_2 - std::f32::consts::FRAC_PI_2 * (k as f32 / BEND_SEG as f32);
            push_pair(
                &mut outer_side,
                &mut inner_side,
                (36.0 + 24.0 * a.cos(), 40.0 + 24.0 * a.sin()),
                (68.0 + 14.0 * a.cos(), 74.0 + 14.0 * a.sin()),
            );
        }
        // 左竖干
        for k in 1..=5 {
            let t = k as f32 / 5.0;
            push_pair(
                &mut outer_side,
                &mut inner_side,
                (12.0, 40.0 + (200.0 - 40.0) * t),
                (54.0, 74.0 + (166.0 - 74.0) * t),
            );
        }
        // 左下弯角（外 r=24 圆心 (36,200)，内 r=14 圆心 (68,166)，同步转角 180° -> 90°）
        for k in 1..=BEND_SEG {
            let a = std::f32::consts::PI - std::f32::consts::FRAC_PI_2 * (k as f32 / BEND_SEG as f32);
            push_pair(
                &mut outer_side,
                &mut inner_side,
                (36.0 + 24.0 * a.cos(), 200.0 + 24.0 * a.sin()),
                (68.0 + 14.0 * a.cos(), 166.0 + 14.0 * a.sin()),
            );
        }
        // 下横臂
        for k in 1..=3 {
            let t = k as f32 / 3.0;
            push_pair(
                &mut outer_side,
                &mut inner_side,
                (36.0 + (100.0 - 36.0) * t, 224.0),
                (68.0 + (100.0 - 68.0) * t, 180.0),
            );
        }
        // 下臂右端圆头
        for k in 1..=CAP_SEG {
            let t = k as f32 / CAP_SEG as f32;
            let ao = std::f32::consts::FRAC_PI_2 * (1.0 - t);
            let ai = -std::f32::consts::FRAC_PI_2 * (1.0 - t);
            push_pair(
                &mut outer_side,
                &mut inner_side,
                (100.0 + 14.0 * ao.cos(), 210.0 + 14.0 * ao.sin()),
                (100.0 + 14.0 * ai.cos(), 194.0 + 14.0 * ai.sin()),
            );
        }
        push_pair(&mut outer_side, &mut inner_side, (114.0, 206.0), (114.0, 198.0));

        // 拼成顺时针闭合外轮廓：inner_side 正序 + outer_side 逆序（屏幕坐标系 y 向下，经核对为严格顺时针）
        let m = outer_side.len();
        let mut loop_scr: Vec<egui::Pos2> = Vec::with_capacity(2 * m);
        for &(x, y) in &inner_side {
            loop_scr.push(to_screen(x, y));
        }
        for &(x, y) in outer_side.iter().rev() {
            loop_scr.push(to_screen(x, y));
        }
        let normals = brand_cw_outward_normals(&loop_scr);
        let loop_n = loop_scr.len();

        let mut in_ring = Vec::with_capacity(loop_n);
        let mut out_ring = Vec::with_capacity(loop_n);
        for i in 0..loop_n {
            let sh = normals[i] * half_f;
            in_ring.push(loop_scr[i] - sh);
            out_ring.push(loop_scr[i] + sh);
        }

        // 添加内轮廓顶点（与外羽化带共享）
        let in_base = mesh.vertices.len() as u32;
        for &p in &in_ring {
            let (lx, ly) = to_logo(p);
            mesh.colored_vertex(p, brand_to_color32(brand_eval_c_rgb(lx, ly)));
        }
        // 中轴采样顶点，进一步提升横截面渐变精度
        let mid_base = mesh.vertices.len() as u32;
        for k in 0..m {
            let pi = in_ring[k];
            let po = in_ring[loop_n - 1 - k];
            let pm = egui::pos2((pi.x + po.x) * 0.5, (pi.y + po.y) * 0.5);
            let (lx, ly) = to_logo(pm);
            mesh.colored_vertex(pm, brand_to_color32(brand_eval_c_rgb(lx, ly)));
        }
        // 两排内部三角带连接 inner <-> mid <-> outer
        for k in 0..(m - 1) {
            let i0 = in_base + k as u32;
            let i1 = in_base + (k + 1) as u32;
            let m0 = mid_base + k as u32;
            let m1 = mid_base + (k + 1) as u32;
            let o0 = in_base + (loop_n - 1 - k) as u32;
            let o1 = in_base + (loop_n - 2 - k) as u32;
            mesh.add_triangle(i0, m0, m1);
            mesh.add_triangle(i0, m1, i1);
            mesh.add_triangle(m0, o0, o1);
            mesh.add_triangle(m0, o1, m1);
        }
        // 外圈完整闭合零白边羽化抗锯齿带
        let out_base = mesh.vertices.len() as u32;
        for &p in &out_ring {
            mesh.colored_vertex(p, Color32::TRANSPARENT);
        }
        for i in 0..loop_n {
            let iu = i as u32;
            let nu = ((i + 1) % loop_n) as u32;
            mesh.add_triangle(in_base + iu, out_base + iu, out_base + nu);
            mesh.add_triangle(in_base + iu, out_base + nu, in_base + nu);
        }
    }

    // ---------------- 2. 右上天青→翡翠单元格（132..228 × 16..112，r=24） ----------------
    let tr_pts = build_rrect(132.0, 16.0, 96.0, 96.0, [24.0; 4]);
    fill_convex_grad(&mut mesh, &tr_pts, None, &brand_eval_r_rgb);

    // ---------------- 3. 右下翡翠→薄荷单元格 + Material 3 叠角（132..228 × 128..224，r=24） ----------------
    // 在顶边 x=188 与左边 y=184 处插入极窄切分点，使底格属于叠角段的外缘羽化直接采用叠角色，
    // 非叠角段严格保持纯翡翠色——既零露底绿点、零串色，又保持整块外轮廓单层完美抗锯齿。
    {
        const SEG: usize = 7;
        let mut br_pts: Vec<(f32, f32)> = Vec::with_capacity(4 * (SEG + 1) + 4);
        // 顶边分段：(156,128) 经 (187.95,128) | (188.05,128) 到右上圆角 (204,128)
        br_pts.push((187.95, 128.0));
        br_pts.push((188.05, 128.0));
        // 右上角 r=24 圆心 (204, 152)
        for k in 0..=SEG {
            let a = -std::f32::consts::FRAC_PI_2 + std::f32::consts::FRAC_PI_2 * (k as f32 / SEG as f32);
            br_pts.push((204.0 + 24.0 * a.cos(), 152.0 + 24.0 * a.sin()));
        }
        // 右下角 r=24 圆心 (204, 200)
        for k in 0..=SEG {
            let a = std::f32::consts::FRAC_PI_2 * (k as f32 / SEG as f32);
            br_pts.push((204.0 + 24.0 * a.cos(), 200.0 + 24.0 * a.sin()));
        }
        // 左下角 r=24 圆心 (156, 200)
        for k in 0..=SEG {
            let a = std::f32::consts::FRAC_PI_2 + std::f32::consts::FRAC_PI_2 * (k as f32 / SEG as f32);
            br_pts.push((156.0 + 24.0 * a.cos(), 200.0 + 24.0 * a.sin()));
        }
        // 左边分段：(132,200) 经 (132,184.05) | (132,183.95) 到左上圆角 (132,152)
        br_pts.push((132.0, 184.05));
        br_pts.push((132.0, 183.95));
        // 左上角 r=24 圆心 (156, 152)
        for k in 0..=SEG {
            let a = std::f32::consts::PI + std::f32::consts::FRAC_PI_2 * (k as f32 / SEG as f32);
            br_pts.push((156.0 + 24.0 * a.cos(), 152.0 + 24.0 * a.sin()));
        }
        let eval_br_split = |x: f32, y: f32| {
            // 仅外缘属于叠角区段 (x <= 188.0 && y <= 184.0) 采样叠角色，内部统一由上方 fold 叠片精确绘制
            if x <= 188.0 && y <= 184.0 && (x <= 156.5 || y <= 152.5 || (x <= 188.0 && y <= 132.0) || (x <= 136.0 && y <= 184.0)) {
                brand_eval_fold_rgb(x, y)
            } else {
                brand_eval_r_rgb(x, y)
            }
        };
        fill_convex_grad(&mut mesh, &br_pts, None, &eval_br_split);
    }

    // 叠角凸多边形（左上 r=24 与右下格共享完全一致的内缩边界；仅在内侧右边、右下 r=20 圆弧与底边做羽化抗锯齿）
    {
        const SEG: usize = 7;
        let mut fold_pts: Vec<(f32, f32)> = Vec::with_capacity(2 * SEG + 4);
        let mut feather_mask: Vec<bool> = Vec::with_capacity(2 * SEG + 4);

        // 右上直角 (188, 128) -> 右下圆弧 r=20 圆心 (168, 164) -> 左下直角 (132, 184) -> 左上圆弧 r=24 圆心 (156, 152)
        fold_pts.push((188.0, 128.0));
        feather_mask.push(true); // 内部右侧直边 (188,128)->(188,164)
        for k in 0..=SEG {
            let a = std::f32::consts::FRAC_PI_2 * (k as f32 / SEG as f32);
            fold_pts.push((168.0 + 20.0 * a.cos(), 164.0 + 20.0 * a.sin()));
            feather_mask.push(true); // 右下圆弧与内部底边 (168,184)->(132,184)
        }
        fold_pts.push((132.0, 184.0));
        feather_mask.push(false); // 贴合右下格左外边，不额外羽化
        for k in 0..=SEG {
            let a = std::f32::consts::PI + std::f32::consts::FRAC_PI_2 * (k as f32 / SEG as f32);
            fold_pts.push((156.0 + 24.0 * a.cos(), 152.0 + 24.0 * a.sin()));
            feather_mask.push(false); // 贴合右下格左上外圆角与顶外边，不额外羽化
        }
        fill_convex_grad(&mut mesh, &fold_pts, Some(&feather_mask), &brand_eval_fold_rgb);
    }

    painter.add(egui::Shape::mesh(mesh));
}

/// Chrome 风格标签页轮廓：顶部圆角 + 底部左右外撇凹圆角平滑过渡到底栏，避免“上圆下尖”。
#[allow(dead_code)]
pub fn paint_chrome_tab(
    painter: &egui::Painter,
    rect: Rect,
    top_r: f32,
    flare_r: f32,
    fill: Color32,
    contour: Option<Stroke>,
) {
    paint_chrome_tab_lifted(painter, rect, top_r, flare_r, 0.0, fill, contour);
}

/// Chrome 风格标签页轮廓（支持拖拽悬浮态 `lift_t: 0.0..=1.0`）：
/// - `lift_t == 0`：底部左右外撇凹圆角平滑汇入下方功能区；
/// - `lift_t > 0`：底部凹角柔和收回为圆角浮动卡片，叠柔和弥散投影与细腻边线，放下时再自然融回功能区。
pub fn paint_chrome_tab_lifted(
    painter: &egui::Painter,
    rect: Rect,
    top_r: f32,
    flare_r: f32,
    lift_t: f32,
    fill: Color32,
    contour: Option<Stroke>,
) {
    let lift_t = lift_t.clamp(0.0, 1.0);
    let top_r = top_r.clamp(0.0, (rect.width() * 0.45).min(rect.height() * 0.48));
    // 拖拽提起前半段先平滑收回外撇凹角，后半段柔和过渡出底部圆角
    let flare_t = (1.0 - lift_t * 2.0).clamp(0.0, 1.0);
    let round_t = ((lift_t - 0.35) / 0.65).clamp(0.0, 1.0);
    let r = (flare_r * flare_t).clamp(0.0, (rect.height() - top_r).max(0.0));
    let top_u8 = top_r.round().clamp(0.0, 255.0) as u8;
    let bot_u8 = (6.5 * round_t).round().clamp(0.0, 255.0) as u8;
    let body_bottom = rect.bottom() + 0.5 * flare_t - 2.0 * round_t;
    let body = Rect::from_min_max(rect.min, egui::pos2(rect.right(), body_bottom.max(rect.top() + 8.0)));
    let corners = egui::CornerRadius { nw: top_u8, ne: top_u8, sw: bot_u8, se: bot_u8 };

    if lift_t > 0.01 {
        let pal = crate::theme::palette();
        let shadow = surface_shadow(
            pal,
            (10.0 * lift_t).round().max(2.0) as u8,
            (2.0 * lift_t).round() as i8,
            lift_t,
        );
        if shadow != egui::epaint::Shadow::NONE {
            painter.add(shadow.as_shape(body, corners));
        }
    }

    painter.rect_filled(body, corners, fill);

    const SEG: usize = 10;
    let paint_flare = |corner: egui::Pos2, center: egui::Pos2, a0: f32, a1: f32| {
        if r < 0.5 {
            return;
        }
        let mut mesh = egui::epaint::Mesh::default();
        mesh.colored_vertex(corner, fill);
        for k in 0..=SEG {
            let a = a0 + (a1 - a0) * (k as f32 / SEG as f32);
            mesh.colored_vertex(egui::pos2(center.x + r * a.cos(), center.y + r * a.sin()), fill);
        }
        for k in 0..SEG as u32 {
            mesh.add_triangle(0, 1 + k, 2 + k);
        }
        painter.add(egui::Shape::mesh(mesh));
        let r_aa = r + 0.25;
        let aa_pts: Vec<egui::Pos2> = (0..=SEG)
            .map(|k| {
                let a = a0 + (a1 - a0) * (k as f32 / SEG as f32);
                egui::pos2(center.x + r_aa * a.cos(), center.y + r_aa * a.sin())
            })
            .collect();
        painter.add(egui::Shape::line(aa_pts, Stroke::new(0.75_f32, fill)));
    };

    let center_l = egui::pos2(rect.left() - r, rect.bottom() - r);
    let center_r = egui::pos2(rect.right() + r, rect.bottom() - r);
    paint_flare(
        egui::pos2(rect.left() + 0.25, rect.bottom() + 0.5),
        center_l,
        0.0,
        std::f32::consts::FRAC_PI_2,
    );
    paint_flare(
        egui::pos2(rect.right() - 0.25, rect.bottom() + 0.5),
        center_r,
        std::f32::consts::FRAC_PI_2,
        std::f32::consts::PI,
    );

    if let Some(stroke) = contour {
        if round_t > 0.05 && r < 0.5 {
            painter.rect_stroke(body, corners, stroke, egui::StrokeKind::Inside);
        } else {
            let mut pts = Vec::with_capacity(4 * (SEG + 1));
            if r >= 0.5 {
                for k in 0..=SEG {
                    let a = std::f32::consts::FRAC_PI_2 * (1.0 - k as f32 / SEG as f32);
                    pts.push(egui::pos2(center_l.x + r * a.cos(), center_l.y + r * a.sin()));
                }
            } else {
                pts.push(body.left_bottom());
            }
            if top_r >= 0.5 {
                let tl = egui::pos2(rect.left() + top_r, rect.top() + top_r);
                for k in 0..=SEG {
                    let a = std::f32::consts::PI + std::f32::consts::FRAC_PI_2 * (k as f32 / SEG as f32);
                    pts.push(egui::pos2(tl.x + top_r * a.cos(), tl.y + top_r * a.sin()));
                }
                let tr = egui::pos2(rect.right() - top_r, rect.top() + top_r);
                for k in 0..=SEG {
                    let a = -std::f32::consts::FRAC_PI_2 + std::f32::consts::FRAC_PI_2 * (k as f32 / SEG as f32);
                    pts.push(egui::pos2(tr.x + top_r * a.cos(), tr.y + top_r * a.sin()));
                }
            } else {
                pts.push(rect.left_top());
                pts.push(rect.right_top());
            }
            if r >= 0.5 {
                for k in 0..=SEG {
                    let a = std::f32::consts::PI - std::f32::consts::FRAC_PI_2 * (k as f32 / SEG as f32);
                    pts.push(egui::pos2(center_r.x + r * a.cos(), center_r.y + r * a.sin()));
                }
            } else {
                pts.push(body.right_bottom());
            }
            painter.add(egui::Shape::line(pts, stroke));
        }
    } else if lift_t > 0.05 {
        let pal = crate::theme::palette();
        let lift_border = lerp_color(Color32::TRANSPARENT, pal.card_border, lift_t * 0.85);
        if lift_border != Color32::TRANSPARENT {
            painter.rect_stroke(body, corners, Stroke::new(1.0_f32, lift_border), egui::StrokeKind::Inside);
        }
    }
}

/// 把一块已经画满（直角）的区域收成圆角卡片：四角先用页面底色「抠」掉，再描 1px 边。
/// egui 的裁切只有矩形，网格、表头、滚动条又各自直角铺色，只能事后盖住四个角。
#[allow(dead_code)]
pub fn card_outline(painter: &egui::Painter, rect: Rect, r: f32, bg: Color32, border: Color32) {
    use egui::epaint::{Mesh, Shape};
    let mut mesh = Mesh::default();
    // (角点, 圆心)：每个角从角点向四分之一圆弧做扇形
    let corners = [
        (rect.left_top(), egui::pos2(rect.left() + r, rect.top() + r), 180.0f32),
        (rect.right_top(), egui::pos2(rect.right() - r, rect.top() + r), 270.0),
        (rect.right_bottom(), egui::pos2(rect.right() - r, rect.bottom() - r), 0.0),
        (rect.left_bottom(), egui::pos2(rect.left() + r, rect.bottom() - r), 90.0),
    ];
    const SEG: usize = 8;
    for (corner, c, start) in corners {
        let base = mesh.vertices.len() as u32;
        mesh.colored_vertex(corner, bg);
        for k in 0..=SEG {
            let a = (start + 90.0 * k as f32 / SEG as f32).to_radians();
            mesh.colored_vertex(egui::pos2(c.x + r * a.cos(), c.y + r * a.sin()), bg);
        }
        for k in 0..SEG as u32 {
            mesh.add_triangle(base, base + 1 + k, base + 2 + k);
        }
    }
    painter.add(Shape::mesh(mesh));
    painter.rect_stroke(
        rect,
        egui::CornerRadius::same(r as u8),
        Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    );
}

/// 界面字号统一源自 [`crate::tokens::text`]（单一真源），避免半像素字号导致中文发虚。
pub const T_TITLE: f32 = crate::tokens::text::DISPLAY;
pub const T_H2: f32 = crate::tokens::text::H2;
pub const T_BODY: f32 = crate::tokens::text::BODY;
pub const T_SMALL: f32 = crate::tokens::text::SMALL;

static UI_FONTS_GEN: AtomicU64 = AtomicU64::new(1);

/// 字体集（内嵌字体 / 异步系统字体）重新安装后递增，驱动 `ui_kit` 字族存在缓存失效。
pub fn notify_fonts_changed() {
    UI_FONTS_GEN.fetch_add(1, Ordering::AcqRel);
}

fn fam_default_bold() -> FontFamily {
    static F: OnceLock<FontFamily> = OnceLock::new();
    F.get_or_init(|| FontFamily::Name("default-bold".into())).clone()
}

fn fam_ui_bold() -> FontFamily {
    static F: OnceLock<FontFamily> = OnceLock::new();
    F.get_or_init(|| FontFamily::Name("ui-bold".into())).clone()
}

fn fam_ui_medium() -> FontFamily {
    static F: OnceLock<FontFamily> = OnceLock::new();
    F.get_or_init(|| FontFamily::Name("ui-medium".into())).clone()
}

fn fam_ui_medium_hinted() -> FontFamily {
    static F: OnceLock<FontFamily> = OnceLock::new();
    F.get_or_init(|| FontFamily::Name("ui-medium-hinted".into())).clone()
}

fn fam_ui_italic() -> FontFamily {
    static F: OnceLock<FontFamily> = OnceLock::new();
    F.get_or_init(|| FontFamily::Name("ui-italic".into())).clone()
}

const MASK_DEFAULT_BOLD: u8 = 1 << 0;
const MASK_UI_BOLD: u8 = 1 << 1;
const MASK_UI_MEDIUM: u8 = 1 << 2;
const MASK_UI_ITALIC: u8 = 1 << 3;
const MASK_UI_MEDIUM_HINTED: u8 = 1 << 4;

/// 按 `(UI_FONTS_GEN, system_fonts::generation())` 缓存常用 UI 字族是否存在，
/// 消除每次调用 `ctx.fonts(|f| f.families())` 产生的 `Vec<FontFamily>` 堆分配。
fn font_family_mask(ctx: &egui::Context) -> u8 {
    let key = (
        UI_FONTS_GEN.load(Ordering::Acquire),
        crate::system_fonts::generation(),
    );
    let id = egui::Id::new("ui_kit_font_family_mask");
    if let Some((k, mask)) = ctx.data(|d| d.get_temp::<((u64, u64), u8)>(id)) {
        if k == key {
            return mask;
        }
    }
    let mask = ctx.fonts(|f| {
        let fams = f.families();
        let mut m = 0u8;
        if fams.contains(&fam_default_bold()) {
            m |= MASK_DEFAULT_BOLD;
        }
        if fams.contains(&fam_ui_bold()) {
            m |= MASK_UI_BOLD;
        }
        if fams.contains(&fam_ui_medium()) {
            m |= MASK_UI_MEDIUM;
        }
        if fams.contains(&fam_ui_italic()) {
            m |= MASK_UI_ITALIC;
        }
        if fams.contains(&fam_ui_medium_hinted()) {
            m |= MASK_UI_MEDIUM_HINTED;
        }
        m
    });
    ctx.data_mut(|d| d.insert_temp(id, (key, mask)));
    mask
}

/// 真 700 字重（内嵌 Noto Sans SC Bold / Inter Bold）。
/// egui 的 `RichText::strong()` 只改颜色、不换字形，标题看起来和正文一样细；
/// 这也是「界面没有层次」的直接原因。
pub fn bold(size: f32) -> FontId {
    FontId::new(size, fam_default_bold())
}

/// 单测若直接构造裸 `egui::Context::default()`（未调用 `install_fonts`），回落到 Proportional，避免缺失字族 panic。
pub fn bold_in(ctx: &egui::Context, size: f32) -> FontId {
    if font_family_mask(ctx) & MASK_DEFAULT_BOLD != 0 {
        FontId::new(size, fam_default_bold())
    } else {
        FontId::proportional(size)
    }
}

/// 系统原生 UI 粗体（拉丁走 Segoe UI Bold 700，中文走 Microsoft YaHei UI Bold 700，回退内嵌 Bold）。
/// 与正文 `Microsoft YaHei UI` + `Segoe UI` 同属一套字族骨架，彻底消除混用思源黑体造成的字面大小跳变。
pub fn ui_bold_in(ctx: &egui::Context, size: f32) -> FontId {
    let m = font_family_mask(ctx);
    if m & MASK_UI_BOLD != 0 {
        FontId::new(size, fam_ui_bold())
    } else if m & MASK_DEFAULT_BOLD != 0 {
        FontId::new(size, fam_default_bold())
    } else {
        FontId::proportional(size)
    }
}

/// 500~600 中黑字重（拉丁走 Segoe UI Semibold 600，中文按物理像素自动选择）。
/// 小物理像素（`< 16px`，如 100% DPI 下 12~14pt 按钮与弹窗标题）优先走 TrueType 提示字族
/// `ui-medium-hinted`（拉丁 Semibold + 微软雅黑 UI），避免无 hinting 思源黑体在低 DPI 笔画粘连、
/// 与相邻雅黑正文混骨；高 DPI（150%+）或大字号（`>= 16px`）使用 `ui-medium`。
pub fn medium_in(ctx: &egui::Context, size: f32) -> FontId {
    let m = font_family_mask(ctx);
    let phys_px = size * ctx.pixels_per_point();
    if phys_px < 16.0 && (m & MASK_UI_MEDIUM_HINTED != 0) {
        FontId::new(size, fam_ui_medium_hinted())
    } else if m & MASK_UI_MEDIUM != 0 {
        FontId::new(size, fam_ui_medium())
    } else {
        FontId::proportional(size)
    }
}

/// 真斜体西文字族（`ui-italic`，由 `system_fonts` 挂载 `segoeuii.ttf` 时生效）；未注册时返回 `None`。
pub fn ui_italic_in(ctx: &egui::Context, size: f32) -> Option<FontId> {
    if font_family_mask(ctx) & MASK_UI_ITALIC != 0 {
        Some(FontId::new(size, fam_ui_italic()))
    } else {
        None
    }
}

/// 绘制商用 UI 层级强调文本：17px 及以上大字号主标题走同族真 Bold（`ui-bold`），
/// 16px 及以下章节标题/按钮/文件名走单遍通透 `ui-medium`（拉丁 Semibold + 雅黑 UI），避免小字号中文粗体笔画粘连。
pub fn paint_medium(
    painter: &egui::Painter,
    pos: egui::Pos2,
    align: Align2,
    text: &str,
    size: f32,
    col: Color32,
) {
    let font = if size >= 17.0 {
        ui_bold_in(painter.ctx(), size)
    } else {
        medium_in(painter.ctx(), size)
    };
    painter.text(pos, align, text, font, col);
}

/// 统一线性几何图标（0=主页, 1=新建工作簿, 2=打开文件夹），按光学尺寸自动对齐 Lucide/Fluent-2 图集描边权重，纯单色连续折线适配深浅按钮与侧栏。
pub fn draw_clean_icon(painter: &egui::Painter, rect: Rect, kind: u8, col: Color32) {
    let s = rect.width().min(rect.height());
    let sq = Rect::from_center_size(rect.center(), Vec2::splat(s));
    let px = |u: f32| sq.left() + u * s;
    let py = |v: f32| sq.top() + v * s;
    let stroke_w = (s * (1.85 / 24.0)).clamp(CARET_STROKE_W, 1.85);
    let st = Stroke::new(stroke_w, col);
    match kind {
        0 => {
            // 主页：连续屋脊 + 墙体 + 门框
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(px(0.14), py(0.48)),
                    egui::pos2(px(0.50), py(0.17)),
                    egui::pos2(px(0.86), py(0.48)),
                ],
                st,
            ));
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(px(0.24), py(0.43)),
                    egui::pos2(px(0.24), py(0.84)),
                    egui::pos2(px(0.76), py(0.84)),
                    egui::pos2(px(0.76), py(0.43)),
                ],
                st,
            ));
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(px(0.42), py(0.84)),
                    egui::pos2(px(0.42), py(0.58)),
                    egui::pos2(px(0.58), py(0.58)),
                    egui::pos2(px(0.58), py(0.84)),
                ],
                st,
            ));
        }
        1 => {
            // 新建工作簿：折角文档连续外框 + 居中十字加号
            let l = px(0.21);
            let r = px(0.79);
            let t = py(0.12);
            let b = py(0.88);
            let fold = s * 0.21;
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(l, t),
                    egui::pos2(r - fold, t),
                    egui::pos2(r, t + fold),
                    egui::pos2(r, b),
                    egui::pos2(l, b),
                    egui::pos2(l, t),
                ],
                st,
            ));
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(r - fold, t),
                    egui::pos2(r - fold, t + fold),
                    egui::pos2(r, t + fold),
                ],
                st,
            ));
            let cx = px(0.50);
            let cy = py(0.58);
            let arm = s * 0.14;
            painter.line_segment([egui::pos2(cx - arm, cy), egui::pos2(cx + arm, cy)], st);
            painter.line_segment([egui::pos2(cx, cy - arm), egui::pos2(cx, cy + arm)], st);
        }
        _ => {
            // 打开文件夹：现代平顶耳标文件夹连续轮廓
            let l = px(0.14);
            let r = px(0.86);
            let t = py(0.22);
            let tab_b = py(0.35);
            let b = py(0.82);
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(l, t),
                    egui::pos2(px(0.41), t),
                    egui::pos2(px(0.49), tab_b),
                    egui::pos2(r, tab_b),
                    egui::pos2(r, b),
                    egui::pos2(l, b),
                    egui::pos2(l, t),
                ],
                st,
            ));
            painter.line_segment(
                [egui::pos2(l, py(0.44)), egui::pos2(r, py(0.44))],
                Stroke::new((stroke_w * 0.78).max(1.0), col.gamma_multiply(0.55)),
            );
        }
    }
}
/// 禁用态：Excel 的禁用图标是中性灰 #A6A6A6，比正文浅、比分隔线深
pub const DISABLED: Color32 = Color32::from_rgb(166, 166, 166);
#[cfg(test)]
pub const TEXT: Color32 = Color32::from_rgb(26, 31, 39);
#[cfg(test)]
pub const HOVER: Color32 = Color32::from_rgb(238, 242, 247);
#[cfg(test)]
pub const PRESSED: Color32 = Color32::from_rgb(222, 228, 237);

/// 标题栏（自绘，含文档标签与窗口按钮）
pub const TITLE_H: f32 = 38.0;
/// 页签行（直接铺在 PAGE_BG 上）
pub const TAB_H: f32 = 30.0;
/// 功能区纯白悬浮卡片高度（含顶部 6px 与底部 8px 呼吸留白，杜绝组名贴底边）
pub const RIBBON_BODY_H: f32 = 110.0;
/// 功能区总高
pub const RIBBON_H: f32 = TAB_H + RIBBON_BODY_H;
/// 编辑栏（名称框 + fx + 输入行）
pub const FX_H: f32 = 34.0;
/// 命令区高度：大按钮 76 高
pub const GROUP_BODY_H: f32 = 76.0;
/// 分组名行高（居中绘制，下方仍留 8px 卡片呼吸边距）
pub const GROUP_LABEL_H: f32 = 16.0;

thread_local! {
    static GROUP_FIRST: Cell<bool> = const { Cell::new(true) };
    static GROUP_PAD: Cell<f32> = const { Cell::new(8.0) };
    /// 当前正在绘制的 `Dlg` 是否为阻塞背景的模态对话框（仅模态弹窗内 `primary_button` 响应全局回车）。
    static CURRENT_DLG_MODAL: Cell<bool> = const { Cell::new(false) };
}

struct ModalDlgGuard(bool);
impl Drop for ModalDlgGuard {
    fn drop(&mut self) {
        CURRENT_DLG_MODAL.with(|c| c.set(self.0));
    }
}

/// 每组 ribbon 内容开始前调用：第一组不画左侧分隔线
pub fn reset_groups() {
    GROUP_FIRST.with(|c| c.set(true));
}

/// 设置当前功能区每组左右内边距
pub fn set_group_pad(pad: f32) {
    GROUP_PAD.with(|c| c.set(pad));
}

pub(crate) fn text_color(v: &egui::Visuals) -> Color32 {
    v.override_text_color
        .unwrap_or_else(|| crate::theme::palette().text)
}

/// 禁用态前景（文字与图标）：浅色主题与经典禁用灰 `DISABLED`（#A6A6A6）一致，
/// 护眼 / 深色 / 高对比主题沿用当前调色板 `text_muted`。
pub fn disabled_color(pal: crate::theme::ThemePalette) -> Color32 {
    if pal.theme == crate::theme::AppTheme::Light {
        DISABLED
    } else {
        pal.text_muted
    }
}

const HOVER_ANIM_SECS: f32 = 0.11;
const TOGGLE_ANIM_SECS: f32 = 0.14;
const ENTER_ANIM_SECS: f32 = 0.12;

#[inline]
fn motion_duration(base_secs: f32) -> f32 {
    if crate::theme::current_theme() == crate::theme::AppTheme::HighContrast
        || crate::debug_flags::is_set("SC_SHOT")
    {
        0.0
    } else {
        base_secs
    }
}

/// Gamma-space premultiplied color interpolation matching egui's renderer blend contract.
///
/// - Exact endpoints: `t <= 0.001` (or `NaN`) returns `a`; `t >= 0.999` returns `b`.
/// - Interpolates premultiplied sRGBA channels directly (`Color32::lerp_to_gamma`), which
///   commutes with egui's gamma-space `ONE + ONE_MINUS_SRC_ALPHA` compositing (`Color32::blend`):
///   fading from/to `Color32::TRANSPARENT` stays strictly monotonic over any background
///   (neither blending through black nor over-brightening to white).
pub fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
    if t.is_nan() || t <= 0.001 {
        return a;
    }
    if t >= 0.999 {
        return b;
    }
    a.lerp_to_gamma(b, t.clamp(0.0, 1.0))
}

/// Smooth custom-duration boolean ease-out (`0.0..=1.0`). Zero repaints at rest; immediate in HighContrast / `SC_SHOT`.
pub fn anim_bool(ctx: &egui::Context, id: egui::Id, active: bool, secs: f32) -> f32 {
    let dur = motion_duration(secs.max(0.0));
    if dur <= 0.0 {
        return if active { 1.0 } else { 0.0 };
    }
    ctx.animate_bool_with_time_and_easing(id, active, dur, egui::emath::easing::cubic_out)
}

/// Smooth ~110ms hover ease-out (`0.0..=1.0`). Zero repaints at rest; immediate in HighContrast / `SC_SHOT`.
pub fn anim_hover(ctx: &egui::Context, id: egui::Id, active: bool) -> f32 {
    anim_bool(ctx, id, active, HOVER_ANIM_SECS)
}

/// Smooth ~140ms toggle/active ease-out (`0.0..=1.0`). Zero repaints at rest; immediate in HighContrast / `SC_SHOT`.
pub fn anim_toggle(ctx: &egui::Context, id: egui::Id, on: bool) -> f32 {
    anim_bool(ctx, id, on, TOGGLE_ANIM_SECS)
}

/// Smooth ~115ms drag-lift elevation ease-out (`0.0..=1.0`). Immediate in HighContrast / `SC_SHOT`.
pub fn anim_drag_lift(ctx: &egui::Context, id: egui::Id, lifted: bool) -> f32 {
    let dur = motion_duration(0.115);
    if dur <= 0.0 || ctx.input(|i| i.time <= 0.0) {
        return if lifted { 1.0 } else { 0.0 };
    }
    ctx.animate_bool_with_time_and_easing(id, lifted, dur, egui::emath::easing::cubic_out)
}

/// 纯物理阻尼弹簧单步积分（无全局主题/上下文副作用，供 `anim_spring` 与单元测试共用）。
pub fn anim_spring_step(
    value: &mut f32,
    velocity: &mut f32,
    target: f32,
    dt: f32,
    omega: f32,
    zeta: f32,
) -> bool {
    if !dt.is_finite() || dt <= 0.0 {
        return (*value - target).abs() >= 0.25 || velocity.abs() >= 4.0;
    }
    let step_dt = dt.min(0.05);
    let sub_steps = if step_dt > 0.02 { 4 } else { 2 };
    let sub = step_dt / sub_steps as f32;
    for _ in 0..sub_steps {
        let acc = -omega * omega * (*value - target) - 2.0 * zeta * omega * (*velocity);
        *velocity += acc * sub;
        *value += *velocity * sub;
    }
    if (*value - target).abs() < 0.25 && velocity.abs() < 4.0 {
        *value = target;
        *velocity = 0.0;
        false
    } else {
        true
    }
}

/// 轻量阻尼弹簧单步推进（像素坐标）：用于标签页拖拽让位、松手落位回弹等灵动微动效。
///
/// - 推荐 `omega = 26.0`, `zeta = 0.86`：约 140ms 自然加减速落位，柔和不死板、不晃眼。
/// - 高对比主题、`SC_SHOT` 截图或静态单帧测试（`time <= 0`）直接一步到位；
///   同一时间戳内的多遍重排（`time > 0 && dt == 0`）保持当前位置不误瞬移。
pub fn anim_spring(
    ctx: &egui::Context,
    value: &mut f32,
    velocity: &mut f32,
    target: f32,
    omega: f32,
    zeta: f32,
) -> bool {
    if motion_duration(1.0) <= 0.0 {
        *value = target;
        *velocity = 0.0;
        return false;
    }
    let (now, dt) = ctx.input(|i| (i.time, i.unstable_dt));
    if now <= 0.0 || !dt.is_finite() {
        *value = target;
        *velocity = 0.0;
        return false;
    }
    if dt <= 0.0 {
        return (*value - target).abs() >= 0.25 || velocity.abs() >= 4.0;
    }
    let moving = anim_spring_step(value, velocity, target, dt, omega, zeta);
    if moving {
        ctx.request_repaint();
    }
    moving
}

/// Subtle ~120ms entrance ease-out (`0.0..=1.0`) from the first shown pass.
///
/// Snaps immediately to `1.0` when `dt == 0.0`, in static single-frame test harnesses
/// (`time <= 0.0`), in HighContrast, or during `SC_SHOT` captures so unit tests and
/// screenshots always settle at crisp final opacity and geometry.
pub fn anim_enter(ctx: &egui::Context, id: egui::Id) -> f32 {
    let dur = motion_duration(ENTER_ANIM_SECS);
    if dur <= 0.0 {
        return 1.0;
    }
    let pass = ctx.cumulative_pass_nr();
    let (now, dt) = ctx.input(|i| (i.time, i.unstable_dt));
    let key = id.with("__anim_enter");
    let (start_time, opening) = ctx.data_mut(|d| {
        let prev = d.get_temp::<(u64, f64)>(key);
        let opening = prev.is_none_or(|(last_pass, _)| pass.saturating_sub(last_pass) > 1);
        let start = if opening {
            // On initial boot / single-frame test pass (`pass == 0`), or when `now <= 0.0` / `dt <= 0.0`,
            // settle immediately at 1.0 so static tests and startup frames land crisp.
            if pass == 0 || now <= 0.0 || dt <= 0.0 {
                -10.0
            } else {
                now
            }
        } else {
            prev.unwrap().1
        };
        d.insert_temp(key, (pass, start));
        (start, opening)
    });
    if start_time < 0.0 || (!opening && (now - start_time) <= 0.0) {
        return 1.0;
    }
    let elapsed = (now - start_time).max(0.0) as f32;
    if elapsed >= dur {
        return 1.0;
    }
    let t = (elapsed / dur).clamp(0.0, 1.0);
    let eased = egui::emath::easing::cubic_out(t);
    ctx.request_repaint();
    eased
}

/// 深色模式下在浮层卡片/弹窗顶部内沿绘制 1 物理像素柔和顶部高光棱线（Fluent 2 光学受光面）。
/// 浅色、护眼与高对比主题自动跳过（零开销）。
pub fn paint_dark_top_specular(
    painter: &egui::Painter,
    rect: Rect,
    corner_radius: f32,
    pal: crate::theme::ThemePalette,
    alpha_scale: f32,
) {
    if pal.theme != crate::theme::AppTheme::Dark
        || !alpha_scale.is_finite()
        || alpha_scale <= 0.01
    {
        return;
    }
    let inset = (corner_radius * 0.72).max(2.0);
    if rect.width() <= inset * 2.0 + 4.0 || rect.height() <= 4.0 {
        return;
    }
    let ppp = painter.pixels_per_point().max(1.0);
    let px = 1.0 / ppp;
    let alpha = (20.0 * alpha_scale.clamp(0.0, 1.0)).round().clamp(0.0, 255.0) as u8;
    if alpha == 0 {
        return;
    }
    painter.hline(
        (rect.left() + inset)..=(rect.right() - inset),
        rect.top() + px * 1.5,
        Stroke::new(px, Color32::from_white_alpha(alpha)),
    );
}

/// 拆分命令提示末尾的快捷键后缀（例如 `"保存 (Ctrl+S)"` → `("保存", Some("Ctrl+S"), None)`），
/// 以及多行说明（`\n` 之后为次级说明文案）。仅识别真实键盘组合，避免误拆普通中文括号说明。
pub fn split_tip_shortcut(tip: &str) -> (&str, Option<&str>, Option<&str>) {
    let (first_line, rest) = match tip.split_once('\n') {
        Some((head, tail)) => (head.trim_end(), Some(tail.trim()).filter(|s| !s.is_empty())),
        None => (tip.trim_end(), None),
    };
    let extract = |open: char, close: char| -> Option<(&str, &str)> {
        let stripped = first_line.strip_suffix(close)?;
        let idx = stripped.rfind(open)?;
        let title = stripped[..idx].trim_end();
        let sc = stripped[idx + open.len_utf8()..].trim();
        if title.is_empty() || sc.is_empty() || sc.len() > 28 || !sc.is_ascii() {
            return None;
        }
        let is_shortcut = sc.contains("Ctrl")
            || sc.contains("Alt")
            || sc.contains("Shift")
            || matches!(sc, "Esc" | "Tab" | "Enter" | "Del" | "Delete" | "Home" | "End")
            || (sc.starts_with('F')
                && sc.len() <= 3
                && sc[1..].bytes().all(|b| b.is_ascii_digit()));
        is_shortcut.then_some((title, sc))
    };
    if let Some((title, sc)) = extract('(', ')').or_else(|| extract('（', '）')) {
        (title, Some(sc), rest)
    } else {
        (first_line, None, rest)
    }
}

/// 为命令类控件附加带键帽徽标的精巧悬停气泡（自动将 `"保存 (Ctrl+S)"` 拆成标题 + 右侧键帽；
/// 无快捷键且单行时无缝退回轻量 `on_hover_text`，保持零额外开销）。
pub fn on_hover_command_tip(resp: Response, tip: &str) -> Response {
    if tip.is_empty() {
        return resp;
    }
    let (title, shortcut, detail) = split_tip_shortcut(tip);
    if shortcut.is_none() && detail.is_none() {
        return resp.on_hover_text(tip);
    }
    let title_owned = title.to_owned();
    let sc_owned = shortcut.map(str::to_owned);
    let detail_owned = detail.map(str::to_owned);
    resp.on_hover_ui(move |ui| {
        ui.set_max_width(320.0);
        let pal = crate::theme::palette();
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(6.0, 3.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.label(
                    RichText::new(&title_owned)
                        .font(medium_in(ui.ctx(), T_BODY))
                        .color(pal.text),
                );
                if let Some(sc) = sc_owned.as_deref() {
                    let cap_w = (ui
                        .painter()
                        .layout_no_wrap(sc.to_owned(), FontId::monospace(11.0), Color32::PLACEHOLDER)
                        .size()
                        .x
                        + 10.0)
                        .max(24.0);
                    let (cap_r, _) = ui.allocate_exact_size(Vec2::new(cap_w, 18.0), Sense::hover());
                    paint_keycap(ui.painter(), cap_r, sc, pal, false);
                }
            });
            if let Some(sub) = detail_owned.as_deref() {
                ui.label(RichText::new(sub).size(T_SMALL).color(pal.text_weak));
            }
        });
    })
}

/// 绘制功能区切换按钮（加粗/斜体/对齐/换行/冻结等）的柔和背景与开启态描边，并返回对应前景色。
/// - 关闭态：悬停中性柔灰、按下 `pressed`；
/// - 开启态：平滑过渡到主题 `accent_tint` 底色 + 1px `accent_border` 细边 + `brand_ink` 前景（高对比自动强化）。
fn paint_ribbon_toggle_surface(
    ui: &egui::Ui,
    rect: Rect,
    radius: f32,
    resp: &Response,
    enabled: bool,
    on: bool,
    base_ink: Color32,
) -> Color32 {
    let pal = crate::theme::palette();
    let is_hc = pal.theme == crate::theme::AppTheme::HighContrast;
    let hover_t = anim_hover(ui.ctx(), resp.id.with("__hov"), enabled && resp.hovered());
    let on_t = anim_toggle(ui.ctx(), resp.id.with("__on"), enabled && on);
    if !enabled {
        return disabled_color(pal);
    }
    let down = resp.is_pointer_button_down_on();
    let on_fill = if is_hc {
        pal.accent_tint
    } else if resp.hovered() {
        lerp_color(pal.accent_tint, pal.header_sel, 0.45)
    } else {
        pal.accent_tint
    };
    let bg = if down {
        if on {
            lerp_color(pal.accent_tint, pal.pressed, 0.55)
        } else {
            pal.pressed
        }
    } else {
        let hover_col = lerp_color(Color32::TRANSPARENT, pal.hover, hover_t);
        lerp_color(hover_col, on_fill, on_t)
    };
    if bg != Color32::TRANSPARENT {
        ui.painter().rect_filled(rect, radius, bg);
    }
    if on_t > 0.01 {
        let border_target = if is_hc { pal.accent } else { pal.accent_border() };
        let border_col = lerp_color(Color32::TRANSPARENT, border_target, on_t);
        let stroke_w = if is_hc { crate::tokens::stroke::FOCUS } else { 1.0_f32 };
        ui.painter().rect_stroke(
            rect,
            radius,
            Stroke::new(stroke_w, border_col),
            egui::StrokeKind::Inside,
        );
    }
    let active_ink = if is_hc { pal.accent } else { pal.brand_ink() };
    lerp_color(base_ink, active_ink, on_t)
}

/// Smoothly animated control surface background:
/// disabled → transparent, pointer down → immediate crisp `pressed`,
/// hover → 110ms alpha-safe fade to `hover`, toggled `on` → 140ms fade to `pressed`.
pub fn anim_state_bg(
    ctx: &egui::Context,
    id: egui::Id,
    enabled: bool,
    on: bool,
    hovered: bool,
    down: bool,
    dark: bool,
) -> Color32 {
    let pal = crate::theme::palette();
    let effective = if dark && !pal.theme.is_dark() {
        crate::theme::palette_for(crate::theme::AppTheme::Dark)
    } else {
        pal
    };
    let hover_t = anim_hover(ctx, id.with("__hov"), enabled && hovered);
    let on_t = anim_toggle(ctx, id.with("__on"), enabled && on);
    if !enabled {
        return Color32::TRANSPARENT;
    }
    if down {
        return effective.pressed;
    }
    let hover_col = lerp_color(Color32::TRANSPARENT, effective.hover, hover_t);
    lerp_color(hover_col, effective.pressed, on_t)
}

/// 启动与运行时切换主题共用相同的控件状态、边框与阴影。
pub(crate) fn apply_widget_visuals(v: &mut egui::Visuals, pal: crate::theme::ThemePalette) {
    let dark = pal.theme.is_dark();
    v.dark_mode = dark;
    v.panel_fill = pal.page_bg;
    v.window_fill = pal.dialog_bg;
    v.window_corner_radius = egui::CornerRadius::same(SURFACE_RADIUS_DIALOG);
    v.menu_corner_radius = egui::CornerRadius::same(SURFACE_RADIUS_DIALOG);
    v.window_stroke = Stroke::new(1.0_f32, pal.card_border);
    v.popup_shadow = popup_shadow(pal);
    v.window_shadow = dialog_shadow(pal);
    v.extreme_bg_color = pal.grid_bg;
    v.faint_bg_color = pal.hover;
    // Let egui derive weak hint colors from the foreground instead of forcing every
    // unstyled text span (including placeholders) to use the regular foreground.
    v.override_text_color = None;
    v.widgets.noninteractive.bg_fill = pal.card_bg;
    v.widgets.noninteractive.weak_bg_fill = pal.card_bg;
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, pal.card_border);
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, pal.text);
    v.widgets.inactive.bg_fill = if pal.theme != crate::theme::AppTheme::Light {
        pal.card_bg
    } else {
        pal.surface_subtle()
    };
    v.widgets.inactive.weak_bg_fill = pal.card_bg;
    v.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, pal.card_border);
    v.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, pal.text);
    v.widgets.inactive.corner_radius = egui::CornerRadius::same(SURFACE_RADIUS_PILL);
    v.widgets.hovered.bg_fill = pal.hover;
    v.widgets.hovered.weak_bg_fill = pal.hover;
    v.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, pal.accent);
    v.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, pal.text);
    v.widgets.hovered.corner_radius = egui::CornerRadius::same(SURFACE_RADIUS_PILL);
    v.widgets.active.bg_fill = pal.pressed;
    v.widgets.active.weak_bg_fill = pal.pressed;
    v.widgets.active.bg_stroke = Stroke::new(crate::tokens::stroke::FOCUS, pal.accent);
    v.widgets.active.fg_stroke = Stroke::new(1.0_f32, pal.text);
    v.widgets.active.corner_radius = egui::CornerRadius::same(SURFACE_RADIUS_PILL);
    v.widgets.open = v.widgets.active;
}

/// 统一基础排版、间距与浅/深色默认视觉风格（完全从 `theme::palette_for` 派生，与 `theme::apply_app_theme` 零冲突）。
/// 两套主题都要显式写入：egui 切主题时会用「该主题已保存的样式」，
/// 只改当前主题会让系统深色模式下功能区变成默认灰。
pub fn apply_theme(ctx: &egui::Context) {
    let mut base = (*ctx.style()).clone();
    base.text_styles = [
        (egui::TextStyle::Heading, FontId::proportional(14.0)),
        (egui::TextStyle::Body, FontId::proportional(12.0)),
        (egui::TextStyle::Button, FontId::proportional(12.0)),
        (egui::TextStyle::Small, FontId::proportional(11.0)),
        (egui::TextStyle::Monospace, FontId::monospace(12.0)),
    ]
    .into();
    base.spacing.item_spacing = Vec2::new(4.0, 3.0);
    base.spacing.button_padding = Vec2::new(7.0, 2.0);
    base.spacing.interact_size.y = 24.0;
    base.spacing.scroll.floating = false;
    base.spacing.scroll.foreground_color = false;
    base.spacing.scroll.bar_width = 6.0;
    base.spacing.scroll.bar_inner_margin = 3.0;
    base.spacing.scroll.bar_outer_margin = 1.0;
    base.spacing.scroll.handle_min_length = 24.0;
    base.spacing.menu_margin = egui::Margin::same(6);
    base.interaction.show_tooltips_only_when_still = true;
    base.interaction.tooltip_delay = 0.42;
    base.interaction.tooltip_grace_time = 0.25;

    let build_visuals = |base_vis: egui::Visuals, pal: crate::theme::ThemePalette| {
        let mut v = base_vis;
        let dark = pal.theme.is_dark();
        apply_widget_visuals(&mut v, pal);
        v.selection.bg_fill = pal.accent_tint;
        v.selection.stroke = Stroke::new(1.0_f32, if dark { pal.text } else { pal.accent });
        v.text_cursor.stroke = Stroke::new(1.25_f32, pal.text);
        v.hyperlink_color = pal.info_fg;
        v
    };

    let light_pal = crate::theme::palette_for(crate::theme::AppTheme::Light);
    let mut light = base.clone();
    light.visuals = build_visuals(egui::Visuals::light(), light_pal);

    let dark_pal = crate::theme::palette_for(crate::theme::AppTheme::Dark);
    let mut dark = base;
    dark.visuals = build_visuals(egui::Visuals::dark(), dark_pal);

    ctx.set_style_of(egui::Theme::Dark, dark);
    ctx.set_style_of(egui::Theme::Light, light);
    // 禁用 egui 内置 Ctrl+-/Ctrl+= 整窗缩放，防止与 Excel 删除/插入单元格快捷键冲突
    ctx.options_mut(|o| o.zoom_with_keyboard = false);
    ctx.set_theme(if crate::theme::current_theme().is_dark() {
        egui::ThemePreference::Dark
    } else {
        egui::ThemePreference::Light
    });
}

/// 统一商用下拉菜单 / 气泡浮层外壳（8px 圆角、柔和弥散投影、1px CARD_BORDER；高对比无阴影）
pub fn popup_frame(style: &egui::Style) -> egui::Frame {
    let _ = style;
    let pal = crate::theme::palette();
    egui::Frame::NONE
        .fill(pal.dialog_bg)
        .stroke(Stroke::new(1.0_f32, pal.card_border))
        .corner_radius(egui::CornerRadius::same(SURFACE_RADIUS_DIALOG))
        .shadow(popup_shadow(pal))
        .inner_margin(egui::Margin::same(6))
}

fn menu_row_focus(ui: &egui::Ui, response: &Response, rect: Rect) {
    focus_ring(ui, response, rect, 4.0);
    if response.gained_focus() {
        response.scroll_to_me(None);
    }
}

/// 浮层菜单标准行（27px 舒适行高、左对齐、5px 圆角悬停高亮）
pub fn popup_item(ui: &mut egui::Ui, label: &str, enabled: bool, min_w: f32) -> Response {
    popup_item_inner(ui, label, enabled, min_w, None)
}

/// 带前导图标的菜单项，共用普通浮层行的命中区、焦点和主题。
pub(crate) fn popup_icon_item(ui: &mut egui::Ui, icon: Icon, label: &str, enabled: bool) -> Response {
    popup_item_inner(ui, label, enabled, 0.0, Some(icon))
}

fn popup_item_inner(ui: &mut egui::Ui, label: &str, enabled: bool, min_w: f32, icon: Option<Icon>) -> Response {
    let pal = crate::theme::palette();
    let col = if !enabled {
        disabled_color(pal)
    } else {
        text_color(ui.visuals())
    };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), FontId::proportional(12.0), col);
    let indent = if icon.is_some() { 24.0 } else { 0.0 };
    let w = (galley.size().x + 24.0 + indent).max(min_w).max(ui.available_width());
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 27.0), sense);
    let bg = anim_state_bg(
        ui.ctx(),
        resp.id,
        enabled,
        false,
        resp.hovered(),
        resp.is_pointer_button_down_on(),
        pal.theme.is_dark(),
    );
    if bg != Color32::TRANSPARENT {
        ui.painter().rect_filled(rect, 5.0, bg);
    }
    if let Some(icon) = icon {
        let bounds = Rect::from_center_size(rect.left_center() + Vec2::new(17.0, 0.0), Vec2::splat(15.0));
        ui_icons::draw_mono(ui.painter(), bounds, icon, col);
        a11y_role(&resp, label, egui::accesskit::Role::MenuItem, None);
    } else {
        a11y_name(&resp, label, enabled, None);
    }
    let pos = Align2::LEFT_CENTER
        .anchor_size(egui::pos2(rect.left() + 10.0 + indent, rect.center().y), galley.size())
        .min;
    ui.painter().galley(pos, galley, col);
    menu_row_focus(ui, &resp, rect);
    resp
}

/// 一个功能区小组：内容 + 底部组名（上下充裕留白，绝不紧贴悬浮卡片边线）
pub fn group(ui: &mut egui::Ui, title: &str, add: impl FnOnce(&mut egui::Ui)) -> Rect {
    let first = GROUP_FIRST.with(|c| c.replace(false));
    if !first {
        let pal = crate::theme::palette();
        let top = ui.cursor().top() + 10.0;
        let bot = ui.cursor().top() + RIBBON_BODY_H - 18.0;
        let x = ui.cursor().left() + 1.0;
        ui.painter().vline(
            x,
            top..=bot,
            Stroke::new(crate::tokens::stroke::HAIR, pal.chrome_separator()),
        );
        ui.add_space(3.0);
    }
    let out = ui
        .vertical(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(3.0, 0.0);
            // 顶部留 6px 呼吸间距，使首行下拉框/大按钮不贴卡片上边线
            ui.add_space(6.0);
            let pad = GROUP_PAD.with(|c| c.get());
            let row = ui.horizontal_top(|ui| {
                ui.add_space(pad);
                ui.set_height(GROUP_BODY_H);
                add(ui);
                ui.allocate_exact_size(Vec2::new(pad, 0.0), Sense::hover());
            });
            let w = row.response.rect.width().max(crate::tokens::space::XXXL);
            // 6(顶) + 76(命令) + 4(间隙) + 16(组名居中行) = 102，距 110 高卡片底边留足 8px 白边！
            ui.add_space(4.0);
            let (lbl_rect, _) = ui.allocate_exact_size(Vec2::new(w, GROUP_LABEL_H), Sense::hover());
            let c = crate::theme::palette().text_weak;
            ui.painter().text(
                lbl_rect.center(),
                Align2::CENTER_CENTER,
                title,
                FontId::proportional(11.0),
                c,
            );
        })
        .response;
    // 布局自证：SC_UI_LOG=1 时打出每个分组框的几何
    let group_rect = out.rect;
    if crate::debug_flags::ui_log() {
        let r = out.rect;
        eprintln!(
            "[ui] 组 {:<8} x={:6.1} y={:6.1} w={:6.1} h={:5.1}",
            title,
            r.min.x,
            r.min.y,
            r.width(),
            r.height()
        );
    }
    ui.add_space(crate::tokens::space::HAIR);
    group_rect
}

/// 分组的“对话框启动器”：与底部组名水平居中对齐，离右分隔线与底边线均留出充足边距
#[allow(dead_code)]
pub fn launcher_at(ui: &mut egui::Ui, group_rect: Rect, id: &str) -> bool {
    launcher_at_tip(ui, group_rect, id, "")
}

/// 带提示与可访问名称的分组“对话框启动器”（18×18 易点热区 + 焦点圈 + 悬停提示）
pub fn launcher_at_tip(ui: &mut egui::Ui, group_rect: Rect, id: &str, tip: &str) -> bool {
    let s = 18.0;
    let size = Vec2::new(s, s);
    let rect = Rect::from_center_size(
        egui::pos2(
            group_rect.right() - 10.0,
            group_rect.bottom() - GROUP_LABEL_H * 0.5,
        ),
        size,
    );
    let resp = ui.interact(rect, egui::Id::new(("grp_launch", id)), Sense::click());
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let a11y_lbl = if tip.is_empty() {
        crate::i18n::pick("打开分组设置", "Open Group Settings")
    } else {
        tip
    };
    a11y_name(&resp, a11y_lbl, true, None);
    let pal = crate::theme::palette();
    let hov_t = anim_hover(ui.ctx(), resp.id.with("hov"), resp.hovered());
    let bg = if resp.is_pointer_button_down_on() {
        pal.pressed
    } else {
        lerp_color(Color32::TRANSPARENT, pal.hover, hov_t)
    };
    if bg != Color32::TRANSPARENT {
        ui.painter().rect_filled(rect, 3.0, bg);
    }
    focus_ring(ui, &resp, rect, 3.0);
    let c = lerp_color(pal.text_weak, pal.accent, hov_t);
    let p = ui.painter();
    let st = Stroke::new(1.15_f32, c);
    let inner = rect.shrink(4.0);
    // 标准 Office 右下角对话框启动器（半框 + 右下斜箭头）
    p.line_segment([inner.left_top(), egui::pos2(inner.right() - 2.0, inner.top())], st);
    p.line_segment([inner.left_top(), egui::pos2(inner.left(), inner.bottom() - 2.0)], st);
    p.line_segment([inner.center() - Vec2::splat(1.5), inner.right_bottom()], st);
    p.line_segment([egui::pos2(inner.right() - 4.0, inner.bottom()), inner.right_bottom()], st);
    p.line_segment([egui::pos2(inner.right(), inner.bottom() - 4.0), inner.right_bottom()], st);
    let resp = if !tip.is_empty() && (resp.hovered() || resp.contains_pointer()) {
        resp.on_hover_text(tip)
    } else {
        resp
    };
    resp.clicked()
}

/// 带对话框启动器的分组
#[allow(dead_code)]
pub fn group_l(ui: &mut egui::Ui, title: &str, id: &str, add: impl FnOnce(&mut egui::Ui)) -> bool {
    group_l_tip(ui, title, id, "", add)
}

pub fn group_l_tip(
    ui: &mut egui::Ui,
    title: &str,
    id: &str,
    tip: &str,
    add: impl FnOnce(&mut egui::Ui),
) -> bool {
    let r = group(ui, title, add);
    launcher_at_tip(ui, r, id, tip)
}
pub fn big_sized(ui: &mut egui::Ui, icon: Icon, label: &str, size: Vec2) -> Response {
    let pal = crate::theme::palette();
    let col = if ui.is_enabled() {
        text_color(ui.visuals())
    } else {
        disabled_color(pal)
    };
    let galley = (!label.is_empty()).then(|| {
        ui.painter()
            .layout_no_wrap(label.to_owned(), FontId::proportional(12.0), col)
    });
    big_sized_galley(ui, icon, galley, size)
}

pub fn big_sized_galley(
    ui: &mut egui::Ui,
    icon: Icon,
    galley: Option<Arc<egui::Galley>>,
    size: Vec2,
) -> Response {
    big_sized_on_galley(ui, icon, galley, size, false)
}

pub fn big_sized_on_galley(
    ui: &mut egui::Ui,
    icon: Icon,
    galley: Option<Arc<egui::Galley>>,
    size: Vec2,
    on: bool,
) -> Response {
    let txt_col = text_color(ui.visuals());
    let enabled = ui.is_enabled();
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let col = paint_ribbon_toggle_surface(ui, rect, 5.0, &resp, enabled, on, txt_col);
    focus_ring(ui, &resp, rect, 5.0);
    let multi = galley.as_ref().is_some_and(|g| g.rows.len() > 1);
    let icon_size = if multi {
        24.0_f32.min(size.y - 34.0).max(16.0)
    } else {
        30.0_f32.min(size.y - 26.0).max(16.0)
    };
    let icon_top = if multi { 5.0 } else { 8.0 };
    let icon_rect = egui::Rect::from_center_size(
        egui::pos2(rect.center().x, rect.top() + icon_top + icon_size / 2.0),
        Vec2::splat(icon_size),
    );
    ui_icons::draw_control(ui, icon_rect, icon, col, enabled);
    if let Some(g) = galley {
        let label_y = if multi { rect.bottom() - 18.0 } else { rect.bottom() - 15.0 };
        let pos = egui::pos2(
            rect.center().x - g.rect.center().x,
            label_y - g.rect.center().y,
        );
        ui.painter().galley_with_override_text_color(pos, g, col);
    }
    resp
}

/// 同上，可指定按钮尺寸（大号拆分/下拉按钮，仅悬停时显现分割细线，消除常态碎线杂乱感）
#[allow(dead_code)]
pub fn big_sized_split(
    ui: &mut egui::Ui,
    icon: Icon,
    label: &str,
    size: Vec2,
) -> (Response, Response) {
    let pal = crate::theme::palette();
    let col = if ui.is_enabled() {
        text_color(ui.visuals())
    } else {
        disabled_color(pal)
    };
    let galley = (!label.is_empty()).then(|| {
        ui.painter()
            .layout_no_wrap(label.to_owned(), FontId::proportional(12.0), col)
    });
    big_sized_split_galley(ui, icon, galley, size)
}

/// 纯菜单大按钮（整体单击展开下拉菜单，不画虚假拆分横线、仅单一可访问目标）
pub fn big_sized_menu_galley(
    ui: &mut egui::Ui,
    icon: Icon,
    galley: Option<Arc<egui::Galley>>,
    size: Vec2,
) -> Response {
    let pal = crate::theme::palette();
    let txt_col = text_color(ui.visuals());
    let enabled = ui.is_enabled();
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let bg = anim_state_bg(
        ui.ctx(),
        resp.id,
        enabled,
        false,
        resp.hovered(),
        resp.is_pointer_button_down_on(),
        pal.theme.is_dark(),
    );
    if bg != Color32::TRANSPARENT {
        ui.painter().rect_filled(rect, 5.0, bg);
    }
    focus_ring(ui, &resp, rect, 5.0);
    let col = if enabled { txt_col } else { disabled_color(pal) };
    let multi = galley.as_ref().is_some_and(|g| g.rows.len() > 1);
    let icon_size = if multi {
        24.0_f32.min(size.y - 36.0).max(16.0)
    } else {
        28.0_f32.min(size.y - 28.0).max(16.0)
    };
    let icon_top = if multi { 4.0 } else { 8.0 };
    let icon_rect = Rect::from_center_size(
        egui::pos2(rect.center().x, rect.top() + icon_top + icon_size / 2.0),
        Vec2::splat(icon_size),
    );
    ui_icons::draw_control(ui, icon_rect, icon, col, enabled);
    if let Some(g) = galley {
        let label_y = if multi { rect.bottom() - 26.0 } else { rect.bottom() - 23.0 };
        let pos = egui::pos2(
            rect.center().x - g.rect.center().x,
            label_y - g.rect.center().y,
        );
        ui.painter().galley(pos, g, col);
    }
    caret(
        ui,
        egui::pos2(rect.center().x, rect.bottom() - if multi { 7.5 } else { 8.5 }),
        if enabled { pal.text_weak } else { disabled_color(pal) },
    );
    resp
}

pub fn big_sized_split_galley(
    ui: &mut egui::Ui,
    icon: Icon,
    galley: Option<Arc<egui::Galley>>,
    size: Vec2,
) -> (Response, Response) {
    big_sized_split_on_galley(ui, icon, galley, size, false)
}

pub fn big_sized_split_on_galley(
    ui: &mut egui::Ui,
    icon: Icon,
    galley: Option<Arc<egui::Galley>>,
    size: Vec2,
    on: bool,
) -> (Response, Response) {
    let pal = crate::theme::palette();
    let txt_col = text_color(ui.visuals());
    let enabled = ui.is_enabled();
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let split_y = rect.bottom() - 16.0;
    let top_rect = Rect::from_min_max(rect.min, egui::pos2(rect.right(), split_y));
    let arrow_rect = Rect::from_min_max(egui::pos2(rect.left(), split_y), rect.max);
    let aresp = ui.interact(arrow_rect, resp.id.with("arrow"), Sense::click());
    let over_arrow = aresp.hovered() || arrow_rect.contains(resp.hover_pos().unwrap_or(egui::pos2(-1.0, -1.0)));
    let top_hov = enabled && resp.hovered() && !over_arrow;
    let bot_hov = enabled && aresp.hovered();
    let hovered_any = top_hov || bot_hov;
    let on_t = anim_toggle(ui.ctx(), resp.id.with("split_on"), enabled && on);
    let container_t = anim_hover(ui.ctx(), resp.id.with("split_box"), hovered_any);
    let top_t = anim_hover(ui.ctx(), resp.id.with("split_top"), top_hov);
    let bot_t = anim_hover(ui.ctx(), resp.id.with("split_bot"), bot_hov);
    if enabled {
        let top_bg = if resp.is_pointer_button_down_on() && !over_arrow {
            pal.pressed
        } else {
            let hover_col = lerp_color(Color32::TRANSPARENT, pal.hover, top_t);
            let active_col = lerp_color(pal.accent_tint, pal.header_sel, top_t);
            lerp_color(hover_col, active_col, on_t)
        };
        if top_bg != Color32::TRANSPARENT {
            ui.painter().rect_filled(
                top_rect,
                egui::CornerRadius { nw: 5, ne: 5, sw: 0, se: 0 },
                top_bg,
            );
        }
        let bot_bg = if aresp.is_pointer_button_down_on() {
            pal.pressed
        } else {
            lerp_color(Color32::TRANSPARENT, pal.hover, bot_t)
        };
        if bot_bg != Color32::TRANSPARENT {
            ui.painter().rect_filled(
                arrow_rect,
                egui::CornerRadius { nw: 0, ne: 0, sw: 5, se: 5 },
                bot_bg,
            );
        }
        let hover_outline = lerp_color(Color32::TRANSPARENT, pal.card_border, container_t);
        let outline_col = lerp_color(hover_outline, pal.accent_border(), on_t);
        if outline_col != Color32::TRANSPARENT {
            ui.painter().rect_stroke(
                rect,
                5.0,
                Stroke::new(1.0_f32, outline_col),
                egui::StrokeKind::Inside,
            );
            ui.painter().line_segment(
                [egui::pos2(rect.left() + 1.0, split_y), egui::pos2(rect.right() - 1.0, split_y)],
                Stroke::new(1.0_f32, outline_col),
            );
        }
    }
    focus_ring(ui, &resp, top_rect, 4.0);
    focus_ring(ui, &aresp, arrow_rect, 4.0);
    let col = if enabled {
        lerp_color(txt_col, pal.brand_ink(), on_t)
    } else {
        disabled_color(pal)
    };
    let multi = galley.as_ref().is_some_and(|g| g.rows.len() > 1);
    let icon_size = if multi {
        24.0_f32.min(size.y - 36.0).max(16.0)
    } else {
        28.0_f32.min(size.y - 28.0).max(16.0)
    };
    let icon_top = if multi { 4.0 } else { 8.0 };
    let icon_rect = Rect::from_center_size(
        egui::pos2(rect.center().x, rect.top() + icon_top + icon_size / 2.0),
        Vec2::splat(icon_size),
    );
    ui_icons::draw_control(ui, icon_rect, icon, col, enabled);
    if let Some(g) = galley {
        let label_y = if multi { split_y - 14.0 } else { split_y - 9.0 };
        let pos = egui::pos2(
            rect.center().x - g.rect.center().x,
            label_y - g.rect.center().y,
        );
        ui.painter().galley_with_override_text_color(pos, g, col);
    }
    caret(
        ui,
        egui::pos2(rect.center().x, arrow_rect.center().y),
        if enabled { pal.text_weak } else { disabled_color(pal) },
    );
    (resp, aresp)
}
pub fn small_on(ui: &mut egui::Ui, icon: Icon, on: bool, tip: &str) -> Response {
    let txt_col = text_color(ui.visuals());
    let enabled = ui.is_enabled();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(24.0, 24.0), Sense::click());
    let col = paint_ribbon_toggle_surface(ui, rect, 4.0, &resp, enabled, on, txt_col);
    focus_ring(ui, &resp, rect, 4.0);
    ui_icons::draw_control(ui, rect.shrink(4.0), icon, col, enabled);
    if !tip.is_empty() && (resp.hovered() || resp.contains_pointer()) {
        on_hover_command_tip(resp, tip)
    } else {
        resp
    }
}

/// 带可访问名称、开关状态与焦点圈的小号图标按钮（供右键迷你工具栏与自绘图标条复用）。
pub fn small_icon_action(
    ui: &mut egui::Ui,
    icon: Icon,
    label: &str,
    toggled: Option<bool>,
) -> Response {
    let enabled = ui.is_enabled();
    let resp = small_on(ui, icon, toggled.unwrap_or(false), label);
    a11y_name(&resp, label, enabled, toggled);
    resp
}

/// 键盘焦点圈：功能区自绘按钮此前完全没有焦点指示（QA-05.3 五态里缺 focus）。
/// 只在拿到焦点时画，1.5px 主题绿内描边，和 hover/pressed 的底色互不冲突。
pub fn focus_ring(ui: &egui::Ui, resp: &egui::Response, rect: egui::Rect, radius: f32) {
    if resp.has_focus() {
        ui.painter().rect_stroke(
            rect.shrink(1.0),
            radius,
            Stroke::new(crate::tokens::stroke::FOCUS, crate::theme::palette().accent),
            egui::StrokeKind::Inside,
        );
    }
}

/// 菜单与筛选行使用同一勾选标记。
pub fn check_row(ui: &mut egui::Ui, label: &str, checked: bool, enabled: bool, width: f32) -> Response {
    let (dark, txt_col) = {
        let v = ui.visuals();
        (v.dark_mode, text_color(v))
    };
    let enabled = enabled && ui.is_enabled();
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 22.0), sense);
    let bg = anim_state_bg(
        ui.ctx(),
        resp.id,
        enabled,
        false,
        resp.hovered(),
        resp.is_pointer_button_down_on(),
        dark,
    );
    if bg != Color32::TRANSPARENT {
        ui.painter().rect_filled(rect, 2.0, bg);
    }
    let pal = crate::theme::palette();
    let box_rect = Rect::from_center_size(
        egui::pos2(rect.left() + 14.0, rect.center().y),
        Vec2::splat(13.0),
    );
    paint_tristate_check(ui.painter(), box_rect, pal, checked, false);
    a11y_name(&resp, label, enabled, Some(checked));
    menu_row_focus(ui, &resp, rect);
    let fg = if enabled { txt_col } else { disabled_color(pal) };
    ui.painter().text(
        egui::pos2(rect.left() + 26.0, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(12.0),
        fg,
    );
    resp
}

/// 固定宽度的图标文字按钮：Excel 的「剪切/复制」是 81×24，「插入」也是 81×24
#[allow(dead_code)]
pub fn labeled_w(
    ui: &mut egui::Ui,
    icon: Icon,
    label: &str,
    width: f32,
    tip: &str,
) -> Response {
    labeled_w_on(ui, icon, label, width, false, tip)
}

/// 固定宽度的图标文字按钮，可显示按下状态
#[allow(dead_code)]
pub fn labeled_w_on(
    ui: &mut egui::Ui,
    icon: Icon,
    label: &str,
    width: f32,
    on: bool,
    tip: &str,
) -> Response {
    let pal = crate::theme::palette();
    let col = if ui.is_enabled() {
        text_color(ui.visuals())
    } else {
        disabled_color(pal)
    };
    let galley = (!label.is_empty()).then(|| {
        ui.painter()
            .layout_no_wrap(label.to_owned(), FontId::proportional(12.0), col)
    });
    labeled_w_on_galley(ui, icon, galley, width, on, tip)
}

pub fn labeled_w_on_galley(
    ui: &mut egui::Ui,
    icon: Icon,
    galley: Option<Arc<egui::Galley>>,
    width: f32,
    on: bool,
    tip: &str,
) -> Response {
    let txt_col = text_color(ui.visuals());
    let enabled = ui.is_enabled();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 24.0), Sense::click());
    let col = paint_ribbon_toggle_surface(ui, rect, 4.0, &resp, enabled, on, txt_col);
    let ir = egui::Rect::from_min_size(
        egui::pos2(rect.left() + 4.0, rect.center().y - 8.0),
        Vec2::splat(16.0),
    );
    ui_icons::draw_control(ui, ir, icon, col, enabled);
    if let Some(g) = galley {
        let pos = Align2::LEFT_CENTER
            .anchor_size(egui::pos2(rect.left() + 24.0, rect.center().y), g.size())
            .min;
        ui.painter().galley_with_override_text_color(pos, g, col);
    }
    if !tip.is_empty() && (resp.hovered() || resp.contains_pointer()) {
        on_hover_command_tip(resp, tip)
    } else {
        resp
    }
}

/// 固定宽度的图标+文字按钮，指定文字/图标颜色（Excel 的“共享”是绿色）
#[allow(dead_code)]
pub fn labeled_tint(
    ui: &mut egui::Ui,
    icon: Icon,
    label: &str,
    width: f32,
    tint: Color32,
    tip: &str,
) -> Response {
    let pal = crate::theme::palette();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 24.0), Sense::click());
    let hov_t = anim_hover(ui.ctx(), resp.id.with("tint_hov"), resp.hovered());
    let bg = if resp.is_pointer_button_down_on() {
        pal.pressed
    } else {
        lerp_color(Color32::TRANSPARENT, pal.hover_on_page, hov_t)
    };
    if bg != Color32::TRANSPARENT {
        ui.painter().rect_filled(rect, 4.0, bg);
    }
    let ir = egui::Rect::from_min_size(
        egui::pos2(rect.left() + 4.0, rect.center().y - 8.0),
        Vec2::splat(16.0),
    );
    ui_icons::draw(ui.painter(), ir, icon, tint);
    ui.painter().text(
        egui::pos2(rect.left() + 24.0, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(12.0),
        tint,
    );
    if !tip.is_empty() && (resp.hovered() || resp.contains_pointer()) {
        resp.on_hover_text(tip)
    } else {
        resp
    }
}

/// 顶栏右上角三张同高悬浮微卡视觉变体（统一 24px 高度、6px Fluent 圆角、1px 细边与 5px 上下留白）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TopBarPillStyle {
    /// 品牌 AI 悬浮微卡：逐顶点极光渐变双四芒星 + 同款悬浮卡表面 + 中性正文。
    AiBrand { active: bool },
    /// 批注悬浮微卡：像素对齐净空圆角气泡 + 同款悬浮卡表面 + 中性正文（有批注时行内附 `· N`）。
    CommentGhost { active: bool, count: usize },
    /// 共享悬浮微卡（未开启会话）：翠绿双人协作矢量图标 + 同款悬浮卡表面 + 中性正文（切入共享中 0 跳变）。
    ShareIdle { open: bool },
    /// 实时共享/协作悬浮微卡：同款悬浮卡表面 + 锐利双层翠绿在线点 + 深色状态字 + 翠绿行内 `· N人`。
    ShareLive { open: bool, peers: usize },
    /// 协作断线/重连警示微卡：同款悬浮卡尺寸 + 柔和警示底 + 空心状态环 + 警示文本。
    ShareAlert { open: bool },
}

/// 现代 6px 同高悬浮微卡顶栏按钮（三张卡共享统一底板、描边与上下留白，完整适配四套主题与无障碍）。
pub fn top_bar_action_pill(
    ui: &mut egui::Ui,
    id_salt: &'static str,
    label: &str,
    style: TopBarPillStyle,
    tip: &str,
) -> Response {
    let pal = crate::theme::palette();
    let dark = pal.theme.is_dark();
    let is_hc = pal.theme == crate::theme::AppTheme::HighContrast;
    let h = crate::tokens::size::BTN_H;
    let radius = crate::tokens::radius::PILL;
    let font = medium_in(ui.ctx(), crate::tokens::text::BODY);
    let text_galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font.clone(), Color32::PLACEHOLDER);

    let (pad_l, lead_w, gap, pad_r) = match style {
        TopBarPillStyle::AiBrand { .. } => (9.0_f32, 15.0_f32, 5.0_f32, 9.5_f32),
        TopBarPillStyle::CommentGhost { .. } | TopBarPillStyle::ShareIdle { .. } => {
            (9.0_f32, 14.5_f32, 5.0_f32, 9.5_f32)
        }
        TopBarPillStyle::ShareLive { .. } | TopBarPillStyle::ShareAlert { .. } => {
            (8.5_f32, 10.0_f32, 4.5_f32, 9.5_f32)
        }
    };
    let gap = if label.is_empty() { 0.0 } else { gap };

    let suffix_text: Option<String> = match style {
        TopBarPillStyle::CommentGhost { count, .. } if count > 0 => Some(if count > 99 {
            "· 99+".to_owned()
        } else {
            format!("· {count}")
        }),
        TopBarPillStyle::ShareLive { peers, .. } => {
            let n = peers.max(1);
            Some(if crate::i18n::is_en() {
                format!("· {n}")
            } else {
                format!("· {n}人")
            })
        }
        _ => None,
    };

    let suffix_galley = suffix_text.as_ref().map(|txt| {
        ui.painter()
            .layout_no_wrap(txt.clone(), font, Color32::PLACEHOLDER)
    });
    let suffix_gap = 4.0_f32;
    let suffix_extra = suffix_galley
        .as_ref()
        .map_or(0.0, |g| suffix_gap + g.size().x);
    let total_w = (pad_l + lead_w + gap + text_galley.size().x + suffix_extra + pad_r).ceil();

    let (rect, resp) = ui.allocate_exact_size(Vec2::new(total_w, h), Sense::click());
    let toggled = match style {
        TopBarPillStyle::AiBrand { active } | TopBarPillStyle::CommentGhost { active, .. } => {
            active
        }
        TopBarPillStyle::ShareIdle { open }
        | TopBarPillStyle::ShareLive { open, .. }
        | TopBarPillStyle::ShareAlert { open } => open,
    };
    let a11y_owned = match (style, suffix_text.as_deref()) {
        (TopBarPillStyle::ShareLive { .. }, Some(sfx)) => Some(format!("{label} {sfx}")),
        _ => None,
    };
    a11y_name(
        &resp,
        a11y_owned.as_deref().unwrap_or(label),
        ui.is_enabled(),
        Some(toggled),
    );

    let hov_t = anim_hover(ui.ctx(), resp.id.with(id_salt), resp.hovered());
    let down = resp.is_pointer_button_down_on();

    let card_idle_bg = Color32::TRANSPARENT;
    let border_idle = if is_hc { pal.card_border } else { Color32::TRANSPARENT };

    let (fill, stroke_col, text_ink, icon_ink, suffix_ink): (
        Color32,
        Color32,
        Color32,
        Color32,
        Color32,
    ) = match style {
        TopBarPillStyle::AiBrand { active } | TopBarPillStyle::CommentGhost { active, .. } => {
            let selected = anim_toggle(ui.ctx(), resp.id.with("panel_selected"), active);
            let fill = if down { pal.pressed } else {
                lerp_color(lerp_color(card_idle_bg, pal.hover_on_page, hov_t), pal.accent_tint, selected)
            };
            let stroke = if is_hc {
                if active { pal.accent } else { pal.card_border }
            } else {
                lerp_color(border_idle, pal.accent.gamma_multiply(0.38), selected)
            };
            let label = if active { pal.brand_ink() } else { pal.text };
            let icon = if active {
                pal.brand_ink()
            } else {
                lerp_color(pal.text_weak, pal.text, hov_t)
            };
            (fill, stroke, label, icon, if active { label } else { pal.text_weak })
        }
        TopBarPillStyle::ShareIdle { open } | TopBarPillStyle::ShareLive { open, .. } => {
            let active = anim_toggle(ui.ctx(), resp.id.with("open"), open);
            let hover = lerp_color(card_idle_bg, pal.hover_on_page, hov_t);
            let fill = if down {
                pal.pressed
            } else {
                lerp_color(hover, if is_hc { pal.header_sel } else { pal.accent_tint }, active)
            };
            let stroke = lerp_color(border_idle, pal.accent_border(), active);
            let text = lerp_color(pal.text, pal.accent, active);
            let icon = if matches!(style, TopBarPillStyle::ShareLive { .. }) || open {
                pal.accent
            } else {
                lerp_color(lerp_color(pal.text_weak, pal.text, hov_t), pal.accent, active)
            };
            (fill, stroke, text, icon, pal.text_weak)
        }
        TopBarPillStyle::ShareAlert { open } => {
            let idle_bg = if is_hc {
                Color32::TRANSPARENT
            } else if dark {
                pal.err_bg
            } else {
                pal.card_bg.lerp_to_gamma(pal.err_bg, 0.72)
            };
            let fill = if open {
                pal.err_fg
            } else if down {
                pal.err_bg.lerp_to_gamma(pal.err_fg, 0.18)
            } else {
                lerp_color(idle_bg, pal.err_bg, hov_t)
            };
            let stroke_col = if is_hc || open {
                pal.err_fg
            } else {
                pal.err_border()
            };
            let ink = if open { pal.on_err() } else { pal.err_fg };
            (fill, stroke_col, ink, ink, ink)
        }
    };

    if fill != Color32::TRANSPARENT {
        ui.painter().rect_filled(rect, radius, fill);
    }
    ui.painter().rect_stroke(
        rect,
        radius,
        Stroke::new(crate::tokens::stroke::HAIR, stroke_col),
        egui::StrokeKind::Inside,
    );

    let lead_rect = Rect::from_min_size(
        egui::pos2(rect.left() + pad_l, rect.center().y - lead_w * 0.5),
        Vec2::splat(lead_w),
    );
    match style {
        TopBarPillStyle::AiBrand { .. } => {
            ui_icons::draw_ai_sparkle_aurora(
                ui.painter(),
                lead_rect,
                dark,
                Some(icon_ink),
            );
        }
        TopBarPillStyle::CommentGhost { .. } => {
            ui_icons::draw_comment_bubble_vector(ui.painter(), lead_rect, icon_ink);
        }
        TopBarPillStyle::ShareIdle { .. } => {
            ui_icons::draw_collab_users_vector(ui.painter(), lead_rect, icon_ink);
        }
        TopBarPillStyle::ShareLive { .. } => {
            let dot_c = lead_rect.center();
            if !is_hc {
                let ring_col = if dark {
                    Color32::from_rgb(20, 72, 52)
                } else {
                    Color32::from_rgb(209, 250, 229)
                };
                ui.painter().circle_filled(dot_c, 4.4, ring_col);
            }
            let core_col = if is_hc {
                pal.accent
            } else if dark {
                Color32::from_rgb(52, 211, 153)
            } else {
                BRAND_MINT
            };
            ui.painter().circle_filled(dot_c, 2.3, core_col);
        }
        TopBarPillStyle::ShareAlert { .. } => {
            let dot_c = lead_rect.center();
            ui.painter()
                .circle_stroke(dot_c, 3.1, Stroke::new(1.35_f32, icon_ink));
            ui.painter().circle_filled(dot_c, 1.0, icon_ink);
        }
    }

    let text_x = rect.left() + pad_l + lead_w + gap;
    let text_w = text_galley.size().x;
    let text_pos = Align2::LEFT_CENTER
        .anchor_size(egui::pos2(text_x, rect.center().y), text_galley.size())
        .min;
    ui.painter()
        .galley_with_override_text_color(text_pos, text_galley, text_ink);

    if let Some(sfx_galley) = suffix_galley {
        let sfx_pos = Align2::LEFT_CENTER
            .anchor_size(
                egui::pos2(text_x + text_w + suffix_gap, rect.center().y),
                sfx_galley.size(),
            )
            .min;
        ui.painter()
            .galley_with_override_text_color(sfx_pos, sfx_galley, suffix_ink);
    }

    focus_ring(ui, &resp, rect, radius);
    if !tip.is_empty() && (resp.hovered() || resp.contains_pointer()) {
        resp.on_hover_text(tip)
    } else {
        resp
    }
}

/// 选项右侧的小三角（下拉菜单按钮用），统一 `CARET_STROKE_W` 连续折线描边
pub fn caret(ui: &mut egui::Ui, center: egui::Pos2, color: Color32) {
    let st = Stroke::new(CARET_STROKE_W, color);
    let (w, h) = (2.6, 1.5);
    ui.painter().add(egui::Shape::line(
        vec![
            center + Vec2::new(-w, -h),
            center + Vec2::new(0.0, h),
            center + Vec2::new(w, -h),
        ],
        st,
    ));
}

/// 右向细折线箭头（子菜单 / 折叠展开）
pub fn caret_right(ui: &mut egui::Ui, center: egui::Pos2, color: Color32) {
    let st = Stroke::new(CARET_STROKE_W, color);
    ui.painter().add(egui::Shape::line(
        vec![
            center + Vec2::new(-1.5, -2.6),
            center + Vec2::new(1.5, 0.0),
            center + Vec2::new(-1.5, 2.6),
        ],
        st,
    ));
}

/// 左向细折线箭头（翻页 / 左翻子菜单）
pub fn caret_left(ui: &mut egui::Ui, center: egui::Pos2, color: Color32) {
    let st = Stroke::new(CARET_STROKE_W, color);
    ui.painter().add(egui::Shape::line(
        vec![
            center + Vec2::new(1.5, -2.6),
            center + Vec2::new(-1.5, 0.0),
            center + Vec2::new(1.5, 2.6),
        ],
        st,
    ));
}

/// 直达最左端 `|<`：左向折线箭头加左侧竖线
pub fn caret_first(ui: &mut egui::Ui, center: egui::Pos2, color: Color32) {
    caret_left(ui, center + Vec2::new(1.5, 0.0), color);
    caret_end_bar(ui, center - Vec2::new(2.5, 0.0), color);
}

/// 直达最右端 `>|`：右向折线箭头加右侧竖线
pub fn caret_last(ui: &mut egui::Ui, center: egui::Pos2, color: Color32) {
    caret_right(ui, center - Vec2::new(1.5, 0.0), color);
    caret_end_bar(ui, center + Vec2::new(2.5, 0.0), color);
}

fn caret_end_bar(ui: &mut egui::Ui, center: egui::Pos2, color: Color32) {
    ui.painter().vline(
        center.x,
        center.y - 3.2..=center.y + 3.2,
        Stroke::new(CARET_STROKE_W, color),
    );
}

/// 向上细折线箭头（收起面板）
pub fn caret_up(ui: &mut egui::Ui, center: egui::Pos2, color: Color32) {
    let st = Stroke::new(CARET_STROKE_W, color);
    let (w, h) = (2.6, 1.5);
    ui.painter().add(egui::Shape::line(
        vec![
            center + Vec2::new(-w, h),
            center + Vec2::new(0.0, -h),
            center + Vec2::new(w, h),
        ],
        st,
    ));
}

/// 纯矢量对勾（替代易错位且形态像根号的 `√` 字符）
pub fn paint_check(painter: &egui::Painter, center: egui::Pos2, size: f32, color: Color32) {
    let r = size * 0.5;
    let st = Stroke::new((size * 0.16).clamp(1.3, 2.0), color);
    let p0 = center + Vec2::new(-r * 0.72, r * 0.05);
    let p1 = center + Vec2::new(-r * 0.15, r * 0.62);
    let p2 = center + Vec2::new(r * 0.76, -r * 0.52);
    painter.line_segment([p0, p1], st);
    painter.line_segment([p1, p2], st);
}

/// 统一浮层外部点击/Esc 失焦关闭检测（支持左/右/中键按下与首帧保护）
pub fn should_dismiss_popup(ctx: &egui::Context, pass_id: egui::Id, rects: &[Rect]) -> bool {
    let cur_pass = ctx.cumulative_pass_nr();
    let opened_pass = ctx.data_mut(|d| {
        let v = d.get_temp::<u64>(pass_id);
        if v.is_none() {
            d.insert_temp::<u64>(pass_id, cur_pass);
        }
        v
    });
    if opened_pass.is_none() || opened_pass == Some(cur_pass) {
        return false;
    }
    if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
        return true;
    }
    let pressed_any = ctx.input(|i| {
        i.pointer.primary_pressed()
            || i.pointer.secondary_pressed()
            || i.pointer.button_pressed(egui::PointerButton::Middle)
    });
    if pressed_any {
        if let Some(p) = ctx.input(|i| i.pointer.interact_pos()) {
            if !rects.iter().any(|r| r.contains(p)) {
                return true;
            }
        }
    }
    false
}

pub fn clear_popup_dismiss_pass(ctx: &egui::Context, pass_id: egui::Id) {
    ctx.data_mut(|d| {
        d.remove_temp::<u64>(pass_id);
    });
}



/// 控件状态底色：禁用不给底、按下/选中用当前主题 `pressed`、悬停用 `hover`
pub fn state_bg(enabled: bool, on: bool, hovered: bool, down: bool, dark: bool) -> Color32 {
    if !enabled {
        return Color32::TRANSPARENT;
    }
    let pal = crate::theme::palette();
    let effective = if dark && !pal.theme.is_dark() {
        crate::theme::palette_for(crate::theme::AppTheme::Dark)
    } else {
        pal
    };
    if down || on {
        effective.pressed
    } else if hovered {
        effective.hover
    } else {
        Color32::TRANSPARENT
    }
}

/// 拆分按钮右侧的小箭头按钮：悬停底色 + 细折线箭头
pub fn arrow_glyph_button(ui: &mut egui::Ui, size: Vec2, color: Color32) -> Response {
    let pal = crate::theme::palette();
    let dark = ui.visuals().dark_mode || pal.theme.is_dark();
    let enabled = ui.is_enabled();
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let bg = anim_state_bg(
        ui.ctx(),
        resp.id,
        enabled,
        false,
        resp.hovered(),
        resp.is_pointer_button_down_on(),
        dark,
    );
    if bg != Color32::TRANSPARENT {
        ui.painter().rect_filled(rect.shrink(1.0), 2.0, bg);
    }
    focus_ring(ui, &resp, rect, 2.0);
    let c = if enabled { color } else { disabled_color(pal) };
    caret(ui, rect.center(), c);
    resp
}

/// 带可访问名称与焦点圈的颜色按钮主体（用于右键迷你工具栏等独立调用点）。
pub fn color_button_named(
    ui: &mut egui::Ui,
    icon: Icon,
    color: Color32,
    label: &str,
) -> Response {
    let enabled = ui.is_enabled();
    let resp = color_button(ui, icon, color, label);
    a11y_name(&resp, label, enabled, None);
    resp
}

/// 颜色拆分按钮的主体：点击应用当前色，右侧独立箭头打开调色板。
pub fn color_button(
    ui: &mut egui::Ui,
    icon: Icon,
    color: Color32,
    tip: &str,
) -> Response {
    let pal = crate::theme::palette();
    let enabled = ui.is_enabled();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(24.0, 24.0), Sense::click());
    let bg = anim_state_bg(
        ui.ctx(),
        resp.id,
        enabled,
        false,
        resp.hovered(),
        resp.is_pointer_button_down_on(),
        pal.theme.is_dark(),
    );
    if bg != Color32::TRANSPARENT {
        ui.painter().rect_filled(rect, 2.0, bg);
    }
    focus_ring(ui, &resp, rect, 2.0);
    let fg = if enabled { pal.text } else { disabled_color(pal) };
    let center = rect.center() - Vec2::new(0.0, 2.0);
    if icon == Icon::FontColor {
        ui.painter().text(
            center,
            Align2::CENTER_CENTER,
            "A",
            FontId::proportional(15.0),
            fg,
        );
    } else {
        ui_icons::draw_mono(ui.painter(), Rect::from_center_size(center, Vec2::splat(17.0)), icon, fg);
    }
    let bar = Rect::from_min_size(
        egui::pos2(rect.left() + 4.0, rect.bottom() - 6.0),
        Vec2::new(16.0, 4.0),
    );
    let swatch = if enabled { color } else { disabled_color(pal) };
    ui.painter().rect_filled(bar, 1.0, swatch);
    let lum = |c: Color32| egui::Rgba::from(c).intensity() + 0.05;
    let (a, b) = (lum(swatch), lum(pal.ribbon_bg));
    if a.max(b) / a.min(b) < 3.0 {
        ui.painter().rect_stroke(bar, 1.0, Stroke::new(1.0_f32, pal.text_muted), egui::StrokeKind::Inside);
    }
    if !tip.is_empty() && (resp.hovered() || resp.contains_pointer()) {
        resp.on_hover_text(tip)
    } else {
        resp
    }
}

/// 字体类开关（B / I / U）：使用真实粗体字族、真实斜体字族（缺失时矢量斜体 `I`）与精细下划线。
pub fn text_toggle(
    ui: &mut egui::Ui,
    label: &str,
    on: bool,
    tip: &str,
    strong: bool,
    italic: bool,
    underline: bool,
) -> Response {
    let txt_col = text_color(ui.visuals());
    let enabled = ui.is_enabled();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(24.0, 24.0), Sense::click());
    let col = paint_ribbon_toggle_surface(ui, rect, 4.0, &resp, enabled, on, txt_col);
    focus_ring(ui, &resp, rect, 4.0);
    let pos = rect.center() - Vec2::new(0.0, 0.5);
    if italic {
        if let Some(italic_font) = ui_italic_in(ui.ctx(), 13.0) {
            let g = ui.painter().layout_no_wrap(label.to_owned(), italic_font, col);
            let gp = Align2::CENTER_CENTER.anchor_size(pos, g.size()).min;
            ui.painter().galley(gp, g, col);
        } else if label == "I" {
            // 未注册 `ui-italic` 时绘制清晰光学倾斜矢量 `I`（顶部衬线 + 14° 倾斜竖干 + 底部衬线）
            let p = ui.painter();
            let c = rect.center();
            let st = Stroke::new(1.35_f32, col);
            p.line_segment([egui::pos2(c.x - 1.2, c.y - 4.8), egui::pos2(c.x + 3.6, c.y - 4.8)], st);
            p.line_segment([egui::pos2(c.x + 1.2, c.y - 4.8), egui::pos2(c.x - 1.2, c.y + 4.8)], st);
            p.line_segment([egui::pos2(c.x - 3.6, c.y + 4.8), egui::pos2(c.x + 1.2, c.y + 4.8)], st);
        } else {
            let g = ui
                .painter()
                .layout_no_wrap(label.to_owned(), FontId::proportional(13.0), col);
            let gp = Align2::CENTER_CENTER.anchor_size(pos, g.size()).min;
            ui.painter().galley(gp, g, col);
        }
    } else {
        let font = if strong {
            ui_bold_in(ui.ctx(), 13.0)
        } else {
            FontId::proportional(13.0)
        };
        let g = ui.painter().layout_no_wrap(label.to_owned(), font, col);
        let gp = Align2::CENTER_CENTER.anchor_size(pos, g.size()).min;
        ui.painter().galley(gp, g, col);
    }
    if underline {
        let uy = pos.y + 6.5;
        ui.painter().line_segment(
            [egui::pos2(pos.x - 4.5, uy), egui::pos2(pos.x + 4.5, uy)],
            Stroke::new(1.25_f32, col),
        );
    }
    if !tip.is_empty() && (resp.hovered() || resp.contains_pointer()) {
        resp.on_hover_text(tip)
    } else {
        resp
    }
}

/// 带可访问名称、开关态与焦点圈的字体样式切换按钮（B / I / U）。
#[allow(clippy::too_many_arguments)]
pub fn text_toggle_named(
    ui: &mut egui::Ui,
    glyph: &str,
    on: bool,
    label: &str,
    strong: bool,
    italic: bool,
    underline: bool,
) -> Response {
    let enabled = ui.is_enabled();
    let resp = text_toggle(ui, glyph, on, label, strong, italic, underline);
    a11y_name(&resp, label, enabled, Some(on));
    resp
}

/// 浮于页面底色（`page_bg` / `title_bg`）之上的当前页签底色和文字色：
/// 采用清晰抬升的卡片纯白/亮面 `card_bg` + 墨色 `text`（配底部主题强调线）；高对比使用反白。
pub fn active_tab_colors(pal: crate::theme::ThemePalette) -> (Color32, Color32) {
    if pal.theme == crate::theme::AppTheme::HighContrast {
        (pal.text, pal.page_bg)
    } else {
        (pal.card_bg, pal.text)
    }
}

/// 位于弹窗/浮层底面（`dialog_bg`）内部的选中项底色和文字色：
/// 采用柔和强调底色 `accent_tint` + 清晰主题墨色；高对比反白。
pub fn active_dialog_tab_colors(pal: crate::theme::ThemePalette) -> (Color32, Color32) {
    if pal.theme == crate::theme::AppTheme::HighContrast {
        (pal.text, pal.page_bg)
    } else {
        (pal.accent_tint, pal.text)
    }
}

/// 高对比反白页签内的黑色焦点环，在白底上仍然可见。
pub fn tab_focus_ring(ui: &egui::Ui, resp: &Response, chip: Rect, radius: f32, active: bool) {
    let pal = crate::theme::palette();
    if active && pal.theme == crate::theme::AppTheme::HighContrast {
        if resp.has_focus() {
            ui.painter().rect_stroke(chip.shrink(1.0), radius,
                Stroke::new(crate::tokens::stroke::FOCUS, pal.page_bg), egui::StrokeKind::Inside);
        }
    } else {
        focus_ring(ui, resp, chip, radius);
    }
}

/// 按实际字重测量标签，溢出布局与最终绘制共用同一份字形。
pub fn layout_tab(ui: &egui::Ui, name: &str, emphasized: bool) -> (Arc<egui::Galley>, f32) {
    let font = if emphasized {
        medium_in(ui.ctx(), 12.0)
    } else {
        FontId::proportional(12.0)
    };
    let galley = ui
        .painter()
        .layout_no_wrap(name.to_owned(), font, Color32::PLACEHOLDER);
    let width = galley.size().x + 20.0;
    (galley, width)
}

pub fn tab_ex(ui: &mut egui::Ui, layout: (Arc<egui::Galley>, f32), active: bool, green: bool) -> Response {
    tab_ex_with_indicator(ui, layout, active, green, true)
}

/// 功能区页签渲染：`draw_indicator == false` 时由外层页签条统一绘制平滑横向滑动的活动指示条。
pub fn tab_ex_with_indicator(
    ui: &mut egui::Ui,
    layout: (Arc<egui::Galley>, f32),
    active: bool,
    green: bool,
    draw_indicator: bool,
) -> Response {
    let (galley, width) = layout;
    let pal = crate::theme::palette();
    let dark = ui.visuals().dark_mode || pal.theme.is_dark();
    let is_hc = pal.theme == crate::theme::AppTheme::HighContrast;
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, TAB_H), Sense::click());
    let pill = rect.shrink2(Vec2::new(2.0, 3.0));
    let (selected_fill, selected_ink) = active_tab_colors(pal);
    let hov_t = anim_hover(ui.ctx(), resp.id.with("tab_hov"), resp.hovered());
    if green {
        let hover_fill = if dark {
            pal.pressed
        } else {
            pal.accent_tint.lerp_to_gamma(pal.accent, 0.14)
        };
        let fill = if active {
            pal.accent
        } else if resp.is_pointer_button_down_on() {
            pal.pressed
        } else {
            lerp_color(pal.accent_tint, hover_fill, hov_t)
        };
        ui.painter().rect_filled(pill, 5.0, fill);
        if is_hc || active {
            ui.painter().rect_stroke(
                pill,
                5.0,
                Stroke::new(1.0_f32, pal.accent),
                egui::StrokeKind::Inside,
            );
        }
    } else if active {
        ui.painter().rect_filled(pill, 5.0, selected_fill);
        if !is_hc {
            ui.painter().rect_stroke(
                pill,
                5.0,
                Stroke::new(1.0_f32, pal.card_border),
                egui::StrokeKind::Inside,
            );
            if draw_indicator {
                let bar_w = (pill.width() - 14.0).max(12.0);
                let bar = Rect::from_center_size(
                    egui::pos2(pill.center().x, pill.bottom() - 1.5),
                    Vec2::new(bar_w, 2.0),
                );
                ui.painter().rect_filled(bar, 1.0, pal.accent);
            }
        }
    } else {
        let bg = lerp_color(Color32::TRANSPARENT, pal.hover_on_page, hov_t);
        if bg != Color32::TRANSPARENT {
            ui.painter().rect_filled(pill, 5.0, bg);
        }
    }
    let col = if green {
        if active { pal.on_accent() } else { pal.accent }
    } else if active {
        selected_ink
    } else {
        lerp_color(pal.text_weak, pal.text, hov_t * 0.65)
    };
    let pos = Align2::CENTER_CENTER
        .anchor_size(rect.center(), galley.size())
        .min;
    ui.painter().galley_with_override_text_color(pos, galley, col);
    resp
}

/// 分组之间的竖细线（功能区内手动用）
pub fn hairline(ui: &mut egui::Ui) {
    let line_col = crate::theme::palette().chrome_separator();
    let (rect, _) = ui.allocate_exact_size(Vec2::new(1.0, GROUP_BODY_H), Sense::hover());
    ui.painter().rect_filled(rect, 0.0, line_col);
}

fn footer_separator(ui: &mut egui::Ui) {
    ui.add_space(10.0);
    let r = ui.available_rect_before_wrap();
    ui.painter().line_segment(
        [egui::pos2(r.left(), r.top()), egui::pos2(r.right(), r.top())],
        Stroke::new(1.0_f32, crate::theme::palette().card_border),
    );
    ui.add_space(12.0);
}

/// Space for a scrollable body followed by the standard separator and action row.
pub(crate) fn body_height_above_footer(ui: &egui::Ui) -> f32 {
    let reserved = 22.0 + crate::tokens::dialog::ACTION_MIN[1] + ui.spacing().item_spacing.y;
    (ui.available_height() - reserved).max(1.0)
}

/// Measure inside the scroll area so a vertical scrollbar cannot push the
/// last column off the right edge. The gap includes any per-column padding.
pub(crate) fn preview_column_width(
    ui: &egui::Ui, columns: usize, row_label_width: f32, gap: f32, min: f32, max: f32,
) -> f32 {
    let available = ui.available_width() - row_label_width - 2.0;
    (available / columns.max(1) as f32 - gap).floor().clamp(min, max)
}

/// Keep the standard action row outside the scroll area on short screens.
/// The parent dialog opts out of scrolling so its body height is bounded.
pub(crate) fn body_above_footer(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    scroll_dialog_body(ui, body_height_above_footer(ui), add);
}

/// 窄屏上固定宽度的控件也要能滚到，不允许它们把标题栏和窗口外框撑出视口。
fn scroll_dialog_body(ui: &mut egui::Ui, height: f32, add: impl FnOnce(&mut egui::Ui)) -> Vec2 {
    egui::ScrollArea::both()
        .max_height(height)
        .min_scrolled_width(0.0)
        .min_scrolled_height(0.0)
        .auto_shrink([false, true])
        .animated(false)
        .show(ui, |ui| {
            add(ui);
            scroll_to_focused_control(ui);
        })
        .content_size
}

/// 对话框底部的按钮行（右对齐，统一 12px 呼吸留白与细分割线）
pub fn footer(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    footer_separator(ui);
    ui.allocate_ui_with_layout(
        Vec2::new(ui.available_width(), 32.0),
        egui::Layout::right_to_left(egui::Align::Center).with_main_wrap(true),
        |ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            add(ui);
        },
    );
}

/// 对话框底部左右双栏按钮行（左侧放轻量辅助入口，右侧放主次操作按钮）
pub fn footer_split(
    ui: &mut egui::Ui,
    left: impl FnOnce(&mut egui::Ui),
    right: impl FnOnce(&mut egui::Ui),
) {
    footer_separator(ui);
    ui.allocate_ui_with_layout(
        Vec2::new(ui.available_width(), crate::tokens::dialog::ACTION_MIN[1]),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            left(ui);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                right(ui);
            });
        },
    );
}

/// add_enabled_ui 会按当前行剩余宽度创建子区域，须在进入前为按钮换行。
pub(crate) fn footer_button_scope(
    ui: &mut egui::Ui, enabled: bool, add: impl FnOnce(&mut egui::Ui) -> bool,
) -> bool {
    if ui.available_size_before_wrap().x < crate::tokens::dialog::ACTION_MIN[0] {
        ui.end_row();
    }
    ui.add_enabled_ui(enabled, add).inner
}

/// 标准 Windows / Fluent 底部确认栏：统一右对齐且固定顺序 **`[主按钮（确定）] [次按钮（取消）]`**。
/// 返回 `(ok_clicked, cancel_clicked)`。
pub fn footer_ok_cancel(
    ui: &mut egui::Ui,
    ok_label: &str,
    ok_enabled: bool,
    cancel_label: &str,
) -> (bool, bool) {
    let mut ok_clicked = false;
    let mut cancel_clicked = false;
    footer(ui, |ui| {
        // right_to_left: 先放取消（靠最右），再放确定（靠取消左侧）=> 视觉顺序 [确定] [取消]
        if secondary_button(ui, cancel_label).clicked() {
            cancel_clicked = true;
        }
        if footer_button_scope(ui, ok_enabled, |ui| primary_button(ui, ok_label).clicked()) {
            ok_clicked = true;
        }
    });
    (ok_clicked, cancel_clicked)
}

/// 标准单「关闭」按钮底部栏（右对齐）。
pub fn footer_close(ui: &mut egui::Ui, label: &str) -> bool {
    let mut closed = false;
    footer(ui, |ui| {
        if secondary_button(ui, label).clicked() {
            closed = true;
        }
    });
    closed
}

/// 统一 Fluent 风格折叠区头（替代原生 `egui::CollapsingHeader` 的黑三角与粗糙灰底）。
pub fn disclosure_header(ui: &mut egui::Ui, open: &mut bool, label: &str) -> Response {
    let pal = crate::theme::palette();
    let font = medium_in(ui.ctx(), T_BODY);
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font, pal.text);
    let w = (galley.size().x + 28.0).min(ui.available_width().max(80.0));
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 24.0), Sense::click());
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let hov_t = anim_hover(ui.ctx(), resp.id.with("disc_hov"), resp.hovered());
    let bg = lerp_color(Color32::TRANSPARENT, pal.hover, hov_t);
    if bg != Color32::TRANSPARENT {
        ui.painter().rect_filled(rect, 4.0, bg);
    }
    let c = egui::pos2(rect.left() + 9.0, rect.center().y);
    if *open {
        caret(ui, c, pal.text_weak);
    } else {
        caret_right(ui, c, pal.text_weak);
    }
    let pos = Align2::LEFT_CENTER
        .anchor_size(egui::pos2(rect.left() + 18.0, rect.center().y), galley.size())
        .min;
    ui.painter().galley(pos, galley, pal.text);
    focus_ring(ui, &resp, rect, 4.0);
    a11y_name(&resp, label, true, Some(*open));
    if resp.clicked() {
        *open = !*open;
    }
    resp
}

/// 统一 Fluent 下拉选择框（全仓替代原生 `egui::ComboBox`，彻底消除黑三角与未主题化浮层）。
///
/// - 视觉：`26px` 舒适高度、主题适配底色与 `1px` 边框、细折线箭头 `caret`、`ui_kit::popup_frame`；
/// - 交互：支持键盘 `↑`/`↓`/`Enter`/`Esc`、视口边界自动防裁切/上翻、外部点击立即关闭、AccessKit 可访问角色；
/// - 返回：`true` 表示本帧用户切换了选中值。
pub fn combo_box<T: PartialEq + Copy>(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash,
    selected: &mut T,
    options: &[(T, &str)],
    width: f32,
) -> bool {
    let cur_label = options
        .iter()
        .find(|(v, _)| v == selected)
        .map(|(_, s)| *s)
        .unwrap_or("");
    let mut picked: Option<T> = None;
    let _ = combo_box_custom(ui, id_salt, cur_label, width, |ui, close| {
        for &(val, lbl) in options {
            let is_cur = val == *selected;
            if combo_option_row(ui, lbl, is_cur, (width - 12.0).max(110.0)).clicked() {
                picked = Some(val);
                *close = true;
            }
        }
    });
    if let Some(v) = picked {
        if *selected != v {
            *selected = v;
            return true;
        }
    }
    false
}

/// 统一 Fluent 下拉选择框（自定义列表内容版，供动态枚举/字符串选项复用）。
pub fn combo_box_custom(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash,
    selected_text: &str,
    width: f32,
    add_items: impl FnOnce(&mut egui::Ui, &mut bool),
) -> Response {
    // 弹层 Id 由父级 `Ui` 直接混入 salt 得到；先折成 `Id::new(id_salt)` 会得到另一个 Id。
    let popup_id = ui.make_persistent_id(id_salt);
    let mut add_items = Some(add_items);
    combo_box_popup_dyn(
        ui,
        popup_id,
        selected_text,
        width,
        132.0,
        true,
        &mut |ui, _max_h, close| {
            if let Some(add_items) = add_items.take() {
                add_items(ui, close);
            }
        },
    )
}

/// 统一 Fluent 下拉选择框（自定义弹层体版：供需固定筛选栏与虚拟滚动列表的长列表选择器复用）。
pub fn combo_box_custom_popup(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash,
    selected_text: &str,
    width: f32,
    popup_min_w: f32,
    add_body: impl FnOnce(&mut egui::Ui, f32, &mut bool),
) -> Response {
    let popup_id = ui.make_persistent_id(id_salt);
    let mut add_body = Some(add_body);
    combo_box_popup_dyn(
        ui,
        popup_id,
        selected_text,
        width,
        popup_min_w,
        false,
        &mut |ui, max_h, close| {
            if let Some(add_body) = add_body.take() {
                add_body(ui, max_h, close);
            }
        },
    )
}

/// `combo_box_custom` / `combo_box_custom_popup` 的非泛型内核，全程序只编译一份；新逻辑写在这里，不要写进泛型外壳。
fn combo_box_popup_dyn(
    ui: &mut egui::Ui,
    popup_id: egui::Id,
    selected_text: &str,
    width: f32,
    popup_min_w: f32,
    wrap_scroll: bool,
    add_body: &mut dyn FnMut(&mut egui::Ui, f32, &mut bool),
) -> Response {
    let pal = crate::theme::palette();
    let enabled = ui.is_enabled();
    let pass_id = popup_id.with("pass");
    let is_open = ui.memory(|m| m.is_popup_open(popup_id));
    let h = ui.spacing().interact_size.y.max(26.0);
    let w = width.max(64.0).min(ui.available_width().max(64.0));
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, h), if enabled { Sense::click() } else { Sense::hover() });
    if enabled && resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let focused = resp.has_focus();
    let hov_t = anim_hover(ui.ctx(), resp.id.with("cb_hov"), enabled && resp.hovered() && !is_open);
    let fill = if !enabled {
        pal.surface_subtle()
    } else if is_open {
        pal.grid_bg
    } else {
        lerp_color(pal.card_bg, pal.hover, hov_t * 0.65)
    };
    let border = if is_open || focused {
        Stroke::new(crate::tokens::stroke::FOCUS, pal.accent)
    } else {
        Stroke::new(1.0_f32, lerp_color(pal.card_border, pal.text_muted, hov_t))
    };
    ui.painter().rect(rect, 4.0, fill, border, egui::StrokeKind::Inside);

    let text_col = if enabled { pal.text } else { disabled_color(pal) };
    let text_w = (rect.width() - 28.0).max(12.0);
    let mut job = egui::text::LayoutJob::simple_singleline(
        selected_text.to_owned(),
        FontId::proportional(T_BODY),
        text_col,
    );
    job.wrap = egui::text::TextWrapping::truncate_at_width(text_w);
    let galley = ui.painter().layout_job(job);
    let elided = galley.elided;
    let tpos = Align2::LEFT_CENTER
        .anchor_size(egui::pos2(rect.left() + 8.0, rect.center().y), galley.size())
        .min;
    ui.painter_at(Rect::from_min_max(rect.min, egui::pos2(rect.right() - 20.0, rect.bottom())))
        .galley(tpos, galley, text_col);
    let caret_c = egui::pos2(rect.right() - 10.0, rect.center().y);
    if is_open {
        caret_up(ui, caret_c, if enabled { pal.accent } else { disabled_color(pal) });
    } else {
        caret(ui, caret_c, if enabled { pal.text_weak } else { disabled_color(pal) });
    }
    if is_accesskit_active(ui.ctx()) {
        let val = selected_text.to_string();
        let _ = ui.ctx().accesskit_node_builder(resp.id, |node| {
            node.set_role(egui::accesskit::Role::ComboBox);
            node.set_value(val);
            if !enabled {
                node.set_disabled();
            }
        });
    }
    let open_key = enabled
        && focused
        && ui.input_mut(|i| {
            i.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
                || i.consume_key(egui::Modifiers::NONE, egui::Key::Space)
                || (!is_open && i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown))
        });
    if enabled && (resp.clicked() || open_key) {
        ui.memory_mut(|m| m.toggle_popup(popup_id));
        if !is_open {
            clear_popup_dismiss_pass(ui.ctx(), pass_id);
        }
    }
    if ui.memory(|m| m.is_popup_open(popup_id)) {
        let screen = ui.ctx().screen_rect();
        let min_pop_w = popup_min_w.max(132.0);
        let pop_w = rect
            .width()
            .max(min_pop_w)
            .min((screen.width() - 16.0).max(min_pop_w));
        let below_space = (screen.bottom() - rect.bottom() - 8.0).max(0.0);
        let above_space = (rect.top() - screen.top() - 8.0).max(0.0);
        let max_pop_h = below_space.max(above_space).min(280.0).max(96.0);
        let flip_up = below_space < 140.0 && above_space > below_space;
        let last_h = ui
            .ctx()
            .data(|d| d.get_temp::<f32>(popup_id.with("h")))
            .unwrap_or(180.0)
            .min(max_pop_h + 12.0);
        let pos_x = rect
            .left()
            .clamp(screen.left() + 4.0, (screen.right() - pop_w - 4.0).max(screen.left() + 4.0));
        let pos_y = if flip_up {
            (rect.top() - last_h - 3.0).max(screen.top() + 4.0)
        } else {
            (rect.bottom() + 3.0).min((screen.bottom() - last_h - 4.0).max(screen.top() + 4.0))
        };
        let mut close_now = false;
        let area = egui::Area::new(popup_id)
            .order(egui::Order::Tooltip)
            .fixed_pos(egui::pos2(pos_x, pos_y))
            .default_size(Vec2::new(pop_w, max_pop_h + 12.0))
            .show(ui.ctx(), |ui| {
                popup_frame(ui.style()).show(ui, |ui| {
                    ui.set_width((pop_w - 12.0).max(110.0));
                    ui.spacing_mut().item_spacing.y = 2.0;
                    style_list_scrollbar(ui);
                    if wrap_scroll {
                        egui::ScrollArea::vertical()
                            .id_salt(popup_id.with("scroll"))
                            .max_height(max_pop_h)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                let focus = ui.layer_id().id.with("focus_combo_selection");
                                if open_key && !is_open {
                                    ui.data_mut(|data| data.insert_temp(focus, true));
                                }
                                add_body(ui, max_pop_h, &mut close_now);
                                ui.data_mut(|data| data.remove::<bool>(focus));
                            });
                    } else {
                        add_body(ui, max_pop_h, &mut close_now);
                    }
                });
            });
        ui.ctx()
            .data_mut(|d| d.insert_temp(popup_id.with("h"), area.response.rect.height()));
        let dismiss = !any_text_edit_context_menu_open(ui.ctx())
            && should_dismiss_popup(ui.ctx(), pass_id, &[rect, area.response.rect]);
        if close_now || dismiss {
            // Consume the dismissal while the popup still owns it. Otherwise
            // the parent sees a closed popup and interprets the same Escape.
            let escaped = ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
            if close_now || escaped {
                resp.request_focus();
            }
            ui.memory_mut(|m| m.close_popup());
            clear_popup_dismiss_pass(ui.ctx(), pass_id);
        }
    } else {
        clear_popup_dismiss_pass(ui.ctx(), pass_id);
    }
    if elided {
        resp.on_hover_text(selected_text)
    } else {
        resp
    }
}

/// `combo_box_custom` 内部标准选项行（带当前选中对勾 + 主题高亮）。
pub fn combo_option_row(ui: &mut egui::Ui, label: &str, selected: bool, min_w: f32) -> Response {
    let pal = crate::theme::palette();
    let w = ui.available_width().max(min_w);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 26.0), Sense::click());
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let hov_t = anim_hover(ui.ctx(), resp.id.with("cbo_hov"), !selected && resp.hovered());
    let bg = if selected {
        active_dialog_tab_colors(pal).0
    } else {
        lerp_color(Color32::TRANSPARENT, pal.hover, hov_t)
    };
    if bg != Color32::TRANSPARENT {
        ui.painter().rect_filled(rect, 4.0, bg);
    }
    let text_col = if selected {
        active_dialog_tab_colors(pal).1
    } else {
        pal.text
    };
    if selected {
        paint_check(
            ui.painter(),
            egui::pos2(rect.left() + 11.0, rect.center().y),
            10.0,
            if pal.theme == crate::theme::AppTheme::HighContrast {
                text_col
            } else {
                pal.accent
            },
        );
    }
    let font = if selected {
        medium_in(ui.ctx(), T_BODY)
    } else {
        FontId::proportional(T_BODY)
    };
    let max_tw = (rect.width() - 28.0).max(16.0);
    let mut job = egui::text::LayoutJob::simple_singleline(label.to_owned(), font, text_col);
    job.wrap = egui::text::TextWrapping::truncate_at_width(max_tw);
    let galley = ui.painter().layout_job(job);
    let elided = galley.elided;
    let pos = Align2::LEFT_CENTER
        .anchor_size(egui::pos2(rect.left() + 22.0, rect.center().y), galley.size())
        .min;
    ui.painter_at(rect).galley(pos, galley, text_col);
    a11y_role(&resp, label, egui::accesskit::Role::MenuItem, Some(selected));
    let focus = ui.layer_id().id.with("focus_combo_selection");
    if selected && ui.data_mut(|data| {
        data.remove_temp::<bool>(focus).unwrap_or(false)
    }) {
        resp.request_focus();
    }
    menu_row_focus(ui, &resp, rect);
    if elided {
        resp.on_hover_text(label)
    } else {
        resp
    }
}

/// 统一文本输入框右键菜单状态（全局同时至多开启一个，使用 `Order::Tooltip` 浮于模态弹窗与侧栏之上）。
#[derive(Clone, Debug)]
struct TextCtxMenuState {
    owner: egui::Id,
    pos: egui::Pos2,
    opened_pass: u64,
    last_seen_pass: u64,
    saved_range: Option<(usize, usize)>,
}

const TEXT_CTX_MENU_KEY: &str = "ui_kit_text_edit_ctx_menu";

/// 当前是否正在为指定 `TextEdit` 显示右键编辑菜单。
pub fn text_edit_context_menu_open(ctx: &egui::Context, id: egui::Id) -> bool {
    let pass = ctx.cumulative_pass_nr();
    ctx.data(|d| {
        d.get_temp::<Option<TextCtxMenuState>>(egui::Id::new(TEXT_CTX_MENU_KEY))
            .flatten()
            .is_some_and(|st| st.owner == id && pass <= st.last_seen_pass.saturating_add(2))
    })
}

/// 当前是否有任意 `ui_kit` 文本右键编辑菜单处于打开状态。
pub fn any_text_edit_context_menu_open(ctx: &egui::Context) -> bool {
    let pass = ctx.cumulative_pass_nr();
    ctx.data(|d| {
        d.get_temp::<Option<TextCtxMenuState>>(egui::Id::new(TEXT_CTX_MENU_KEY))
            .flatten()
            .is_some_and(|st| pass <= st.last_seen_pass.saturating_add(2))
    })
}

/// 主动关闭当前打开的文本右键编辑菜单（避免跨窗口/跨单元格切换时残留）。
pub fn close_text_edit_context_menu(ctx: &egui::Context) {
    ctx.data_mut(|d| {
        d.insert_temp(egui::Id::new(TEXT_CTX_MENU_KEY), None::<TextCtxMenuState>);
    });
}

/// 清理指定 `TextEdit` 的持久化与临时交互状态（撤销栈、光标选区、IME 组字态与右键选区缓存），
/// 防止弹窗按单元格切换或连续翻页时跨格泄漏撤销历史或堆叠内存。
pub fn clear_text_edit_widget_state(ctx: &egui::Context, id: egui::Id) {
    let ime_key = id.with("ui_kit_text_edit_ime");
    let sel_key = id.with("ui_kit_text_ctx_last_sel");
    let ctx_key = egui::Id::new(TEXT_CTX_MENU_KEY);
    ctx.data_mut(|d| {
        d.remove::<egui::text_edit::TextEditState>(id);
        d.remove_temp::<TextEditImeState>(ime_key);
        d.remove_temp::<Option<(usize, usize)>>(sel_key);
        if d.get_temp::<Option<TextCtxMenuState>>(ctx_key)
            .flatten()
            .is_some_and(|st| st.owner == id)
        {
            d.insert_temp(ctx_key, None::<TextCtxMenuState>);
        }
    });
}

pub(crate) fn sanitize_text_edit_paste(raw: &str, multiline: bool) -> String {
    if multiline {
        raw.replace("\r\n", "\n").replace('\r', "\n")
    } else {
        raw.replace(['\r', '\n'], "")
    }
}

fn paste_needs_sanitizing(raw: &str, multiline: bool) -> bool {
    if multiline {
        raw.contains('\r')
    } else {
        raw.contains(['\r', '\n'])
    }
}

/// 在 `egui::TextEdit::show` 执行期间按单行/多行语义临时净化 `Event::Paste`，
/// 离开作用域时原样恢复事件内容，避免未获焦的单行控件污染同帧后续的网格粘贴或多行编辑器。
struct ScopedPasteSanitizer {
    ctx: egui::Context,
    saved: Vec<Option<String>>,
}

impl ScopedPasteSanitizer {
    fn enter(ctx: &egui::Context, multiline: bool) -> Option<Self> {
        let needs = ctx.input(|i| {
            i.events.iter().any(|ev| {
                matches!(ev, egui::Event::Paste(raw) if paste_needs_sanitizing(raw, multiline))
            })
        });
        if !needs {
            return None;
        }
        let mut saved = Vec::new();
        ctx.input_mut(|i| {
            for ev in &mut i.events {
                if let egui::Event::Paste(raw) = ev {
                    if paste_needs_sanitizing(raw, multiline) {
                        let sanitized = sanitize_text_edit_paste(raw, multiline);
                        saved.push(Some(std::mem::replace(raw, sanitized)));
                    } else {
                        saved.push(None);
                    }
                }
            }
        });
        Some(Self {
            ctx: ctx.clone(),
            saved,
        })
    }
}

impl Drop for ScopedPasteSanitizer {
    fn drop(&mut self) {
        if self.saved.is_empty() {
            return;
        }
        let mut originals = self.saved.drain(..);
        self.ctx.input_mut(|i| {
            for ev in &mut i.events {
                if let egui::Event::Paste(cur) = ev
                    && let Some(orig) = originals.next().flatten()
                {
                    *cur = orig;
                }
            }
        });
    }
}

fn set_text_edit_cursor(ctx: &egui::Context, id: egui::Id, primary: usize, secondary: usize) {
    let mut st = egui::TextEdit::load_state(ctx, id).unwrap_or_default();
    let range = if primary == secondary {
        egui::text::CCursorRange::one(egui::text::CCursor::new(primary))
    } else {
        egui::text::CCursorRange::two(
            egui::text::CCursor::new(secondary),
            egui::text::CCursor::new(primary),
        )
    };
    st.cursor.set_char_range(Some(range));
    egui::TextEdit::store_state(ctx, id, st);
}

/// 聚焦输入框并全选现有文本（供查找对话框重开等需要即刻覆盖原内容的场景使用）。
///
/// 重建干净的 `TextEditState`（保留撤销栈但清零可能残留的 `ime_enabled` 与横向滚动偏移），
/// 避免 egui 0.31 在 `gained_focus` 时因残留 IME 状态把全选范围折叠为单光标。
pub(crate) fn focus_and_select_all_text_edit(
    ctx: &egui::Context,
    response: &Response,
    text: &str,
) {
    let char_len = text.chars().count();
    let mut st = egui::text_edit::TextEditState::default();
    if let Some(prev) = egui::TextEdit::load_state(ctx, response.id) {
        st.set_undoer(prev.undoer());
    }
    let range = if char_len == 0 {
        egui::text::CCursorRange::one(egui::text::CCursor::new(0))
    } else {
        egui::text::CCursorRange::two(
            egui::text::CCursor::new(0),
            egui::text::CCursor::new(char_len),
        )
    };
    st.cursor.set_char_range(Some(range));
    egui::TextEdit::store_state(ctx, response.id, st);
    let sel_cache_key = response.id.with("ui_kit_text_ctx_last_sel");
    ctx.data_mut(|d| {
        d.insert_temp(sel_cache_key, (char_len > 0).then_some((0usize, char_len)));
    });
    response.request_focus();
    ctx.request_repaint();
}

fn text_ctx_menu_row(ui: &mut egui::Ui, label: &str, shortcut: &str, enabled: bool) -> Response {
    let pal = crate::theme::palette();
    let fg = if enabled {
        text_color(ui.visuals())
    } else {
        disabled_color(pal)
    };
    let hint_fg = if enabled {
        pal.text_weak
    } else {
        disabled_color(pal)
    };
    let label_galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), FontId::proportional(12.0), fg);
    let hint_galley = ui
        .painter()
        .layout_no_wrap(shortcut.to_owned(), FontId::proportional(11.0), hint_fg);
    let w = (label_galley.size().x + hint_galley.size().x + 36.0)
        .max(152.0)
        .max(ui.available_width());
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 26.0), sense);
    let bg = anim_state_bg(
        ui.ctx(),
        resp.id,
        enabled,
        false,
        resp.hovered(),
        resp.is_pointer_button_down_on(),
        pal.theme.is_dark(),
    );
    if bg != Color32::TRANSPARENT {
        ui.painter().rect_filled(rect, 5.0, bg);
    }
    let lpos = Align2::LEFT_CENTER
        .anchor_size(egui::pos2(rect.left() + 10.0, rect.center().y), label_galley.size())
        .min;
    ui.painter().galley(lpos, label_galley, fg);
    let rpos = Align2::RIGHT_CENTER
        .anchor_size(egui::pos2(rect.right() - 10.0, rect.center().y), hint_galley.size())
        .min;
    ui.painter().galley(rpos, hint_galley, hint_fg);
    a11y_role(&resp, label, egui::accesskit::Role::MenuItem, None);
    resp
}

/// 为任意 `egui::TextEdit` 挂载统一 Fluent 右键菜单（剪切 / 复制 / 粘贴 / 全选）。
///
/// - `multiline == false` 时粘贴自动剔除 `\r`/`\n`，避免单行输入框（如 API Key、URL、密码框）混入换行；
/// - `password_masked == true` 时禁用剪切与复制（防止密文泄露），但保持粘贴与全选可用；
/// - 右键瞬间快照选区/光标位置，避免点击菜单项导致失焦后丢失选区。
pub fn text_edit_context_menu(
    ui: &mut egui::Ui,
    response: &mut Response,
    buf: &mut dyn egui::TextBuffer,
    multiline: bool,
    password_masked: bool,
) {
    let ctx = ui.ctx().clone();
    let key = egui::Id::new(TEXT_CTX_MENU_KEY);
    let sel_cache_key = response.id.with("ui_kit_text_ctx_last_sel");
    let (active_menu_owner, prev_sel_raw) = ctx.data(|d| {
        (
            d.get_temp::<Option<TextCtxMenuState>>(key)
                .flatten()
                .map(|s| s.owner),
            d.get_temp::<Option<(usize, usize)>>(sel_cache_key)
                .flatten(),
        )
    });
    let menu_open_for_self = active_menu_owner == Some(response.id);
    let hovered = response.hovered();
    let secondary_clicked = response.secondary_clicked();
    let has_focus = response.has_focus();

    // 快路径：未聚焦、未悬停、未右键点击且本控件未打开右键菜单时直接跳过；
    // 若先前残留非空选区缓存（无论通过何种焦点转移路径失焦），立即清零避免后续直接右键复活过期选区。
    if !has_focus && !hovered && !secondary_clicked && !menu_open_for_self {
        if prev_sel_raw.is_some() {
            ctx.data_mut(|d| d.insert_temp(sel_cache_key, None::<(usize, usize)>));
        }
        return;
    }

    let secondary_pressed_here = hovered && ctx.input(|i| i.pointer.secondary_pressed());

    // 失焦悬停且无右键交互/菜单时同样清空残留选区缓存，避免悬停后直接右键复活旧选区。
    if !has_focus && !secondary_pressed_here && !secondary_clicked && !menu_open_for_self {
        if prev_sel_raw.is_some() {
            ctx.data_mut(|d| d.insert_temp(sel_cache_key, None::<(usize, usize)>));
        }
        return;
    }

    let cur_range_raw = egui::TextEdit::load_state(&ctx, response.id)
        .and_then(|s| s.cursor.char_range())
        .map(|r| {
            let lo = r.primary.index.min(r.secondary.index);
            let hi = r.primary.index.max(r.secondary.index);
            (lo, hi)
        });

    // 打字/悬停常规热路径（无右键交互且右键菜单未打开）：延迟 O(N) `chars().count()`，
    // 仅在非空选区状态变化时写入 `sel_cache_key`，常态打字零 `ctx.data_mut` 写锁。
    if !secondary_pressed_here && !secondary_clicked && !menu_open_for_self {
        let next_cached = cur_range_raw.filter(|&(lo, hi)| lo < hi);
        if next_cached != prev_sel_raw {
            ctx.data_mut(|d| d.insert_temp(sel_cache_key, next_cached));
        }
        return;
    }

    let pass = ctx.cumulative_pass_nr();
    let char_len = buf.as_str().chars().count();
    let cur_range = cur_range_raw.map(|(lo, hi)| (lo.min(char_len), hi.min(char_len)));
    let prev_sel = prev_sel_raw.map(|(lo, hi)| (lo.min(char_len), hi.min(char_len)));
    // egui 0.31 TextCursorState::pointer_interaction 在任意按键按下（含右键）时会把现有选区折叠成单光标；
    // 右键按下瞬间立即恢复上一帧非空选区，确保「全选/拖选 → 右键复制/剪切/覆盖粘贴」选区不丢失。
    let effective_range = if secondary_pressed_here
        && let Some((lo, hi)) = prev_sel
        && lo < hi
    {
        set_text_edit_cursor(&ctx, response.id, hi, lo);
        Some((lo, hi))
    } else {
        if !secondary_pressed_here {
            let next_cached = cur_range.filter(|&(lo, hi)| lo < hi);
            if next_cached != prev_sel_raw {
                ctx.data_mut(|d| d.insert_temp(sel_cache_key, next_cached));
            }
        }
        cur_range
    };

    if secondary_clicked {
        let saved_range = effective_range.or(prev_sel);
        let pos = ctx
            .input(|i| i.pointer.interact_pos().or_else(|| i.pointer.hover_pos()))
            .unwrap_or_else(|| response.rect.center());
        ctx.data_mut(|d| {
            d.insert_temp(
                key,
                Some(TextCtxMenuState {
                    owner: response.id,
                    pos,
                    opened_pass: pass,
                    last_seen_pass: pass,
                    saved_range,
                }),
            );
        });
    }

    let Some(mut state) = ctx.data(|d| d.get_temp::<Option<TextCtxMenuState>>(key).flatten()) else {
        return;
    };
    if state.owner != response.id {
        return;
    }
    if pass > state.last_seen_pass.saturating_add(2) {
        ctx.data_mut(|d| d.insert_temp(key, None::<TextCtxMenuState>));
        return;
    }
    state.last_seen_pass = pass;
    ctx.data_mut(|d| d.insert_temp(key, Some(state.clone())));

    let range = state
        .saved_range
        .map(|(lo, hi)| (lo.min(char_len), hi.min(char_len)));
    let has_sel = range.is_some_and(|(lo, hi)| lo < hi);
    let editable = ui.is_enabled() && buf.is_mutable();
    let can_cut = editable && has_sel && !password_masked;
    let can_copy = has_sel && !password_masked;
    let can_paste = editable && crate::clipboard::has_text();
    let can_select_all = char_len > 0;

    let screen = ctx.screen_rect().shrink(6.0);
    let est_w = 168.0;
    let est_h = 134.0;
    let draw_pos = egui::pos2(
        state.pos.x.clamp(screen.left(), (screen.right() - est_w).max(screen.left())),
        state.pos.y.clamp(screen.top(), (screen.bottom() - est_h).max(screen.top())),
    );

    #[derive(Clone, Copy)]
    enum TextCtxAction {
        Cut,
        Copy,
        Paste,
        SelectAll,
    }

    let mut action: Option<TextCtxAction> = None;
    let tr = crate::i18n::pick;
    let area_id = egui::Id::new("ui_kit_text_edit_ctx_area").with(response.id);
    let need_sizing_discard = egui::AreaState::load(&ctx, area_id).is_none();
    let area = egui::Area::new(area_id)
        .order(egui::Order::Tooltip)
        .movable(false)
        .fade_in(false)
        .fixed_pos(draw_pos)
        .default_size(Vec2::new(est_w, est_h))
        .constrain(true)
        .interactable(true)
        .show(&ctx, |ui| {
            popup_frame(ui.style()).show(ui, |ui| {
                ui.set_width(156.0);
                ui.spacing_mut().item_spacing.y = 2.0;
                if text_ctx_menu_row(ui, tr("剪切", "Cut"), "Ctrl+X", can_cut).clicked() && can_cut {
                    action = Some(TextCtxAction::Cut);
                }
                if text_ctx_menu_row(ui, tr("复制", "Copy"), "Ctrl+C", can_copy).clicked()
                    && can_copy
                {
                    action = Some(TextCtxAction::Copy);
                }
                if text_ctx_menu_row(ui, tr("粘贴", "Paste"), "Ctrl+V", can_paste).clicked()
                    && can_paste
                {
                    action = Some(TextCtxAction::Paste);
                }
                let pal = crate::theme::palette();
                let (sep_r, _) =
                    ui.allocate_exact_size(Vec2::new(ui.available_width(), 5.0), Sense::hover());
                ui.painter().hline(
                    (sep_r.left() + 6.0)..=(sep_r.right() - 6.0),
                    sep_r.center().y,
                    Stroke::new(1.0_f32, pal.chrome_separator()),
                );
                if text_ctx_menu_row(ui, tr("全选", "Select All"), "Ctrl+A", can_select_all)
                    .clicked()
                    && can_select_all
                {
                    action = Some(TextCtxAction::SelectAll);
                }
            });
        });
    if need_sizing_discard {
        ctx.request_discard("text_ctx_menu_sizing");
    }

    let mut should_close = action.is_some();
    if !should_close && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
        response.request_focus();
        should_close = true;
    }
    if !should_close && state.opened_pass != pass {
        let clicked_outside = ctx.input(|i| {
            i.pointer.any_pressed()
                && i.pointer
                    .interact_pos()
                    .or_else(|| i.pointer.hover_pos())
                    .is_some_and(|p| !area.response.rect.contains(p))
        });
        if clicked_outside {
            should_close = true;
        }
    }

    if let Some(act) = action {
        match act {
            TextCtxAction::Cut => {
                if let Some((lo, hi)) = range
                    && lo < hi
                {
                    let selected = buf.char_range(lo..hi).to_owned();
                    ctx.copy_text(selected);
                    buf.delete_char_range(lo..hi);
                    set_text_edit_cursor(&ctx, response.id, lo, lo);
                    ctx.data_mut(|d| d.insert_temp(sel_cache_key, Some((lo, lo))));
                    response.mark_changed();
                    response.request_focus();
                }
            }
            TextCtxAction::Copy => {
                if let Some((lo, hi)) = range
                    && lo < hi
                {
                    let selected = buf.char_range(lo..hi).to_owned();
                    ctx.copy_text(selected);
                    response.request_focus();
                }
            }
            TextCtxAction::Paste => {
                if let Some(raw_clip) = crate::clipboard::read_text() {
                    let sanitized = sanitize_text_edit_paste(&raw_clip, multiline);
                    if !sanitized.is_empty() {
                        let insert_at = match range {
                            Some((lo, hi)) => {
                                if lo < hi {
                                    buf.delete_char_range(lo..hi);
                                }
                                lo
                            }
                            None => char_len,
                        };
                        let inserted = buf.insert_text(&sanitized, insert_at);
                        let next_pos = insert_at + inserted;
                        set_text_edit_cursor(&ctx, response.id, next_pos, next_pos);
                        ctx.data_mut(|d| d.insert_temp(sel_cache_key, Some((next_pos, next_pos))));
                        response.mark_changed();
                        response.request_focus();
                    }
                }
            }
            TextCtxAction::SelectAll => {
                set_text_edit_cursor(&ctx, response.id, char_len, 0);
                ctx.data_mut(|d| d.insert_temp(sel_cache_key, Some((0usize, char_len))));
                response.request_focus();
            }
        }
    }

    if should_close {
        ctx.data_mut(|d| d.insert_temp(key, None::<TextCtxMenuState>));
        ctx.request_repaint();
    } else if response.has_focus() {
        // egui 在下一帧绘制输入框前已处理 Tab/Esc 焦点导航，须提前锁定。
        // 关闭菜单后由 TextEdit 的默认焦点过滤器接管。
        ctx.memory_mut(|m| m.set_focus_lock_filter(response.id, egui::EventFilter {
            tab: true, escape: true, horizontal_arrows: true, vertical_arrows: true,
        }));
    }
}

/// 供 `ui_kit` 输入框统一复用的中文 IME 组字状态缓存（按 widget `Id` 隔离）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct TextEditImeState {
    composing: bool,
    busy_pass: Option<u64>,
}

/// 检查指定输入框在本帧是否处于中文 IME 组字/上屏保护态（用于阻止 Enter 误提交）。
pub fn text_edit_ime_busy(ctx: &egui::Context, id: egui::Id) -> bool {
    let pass = ctx.cumulative_pass_nr();
    ctx.data(|d| {
        d.get_temp::<TextEditImeState>(id.with("ui_kit_text_edit_ime"))
            .is_some_and(|st| st.composing || st.busy_pass == Some(pass))
    })
}

/// 重置指定输入框缓存的中文 IME 组字态（退出单元格/编辑栏编辑或切格时调用，
/// 防止组字中途点击失焦导致 `composing = true` 残留并误吞下一次单击输入的 `Enter`）。
pub fn reset_text_edit_ime_state(ctx: &egui::Context, id: egui::Id) {
    let key = id.with("ui_kit_text_edit_ime");
    ctx.data_mut(|d| {
        d.remove::<TextEditImeState>(key);
    });
}

/// 统一的 Windows IME 组字状态机与冲突控制键护栏（供空闲网格、格内/编辑栏编辑器及 `ui_kit` 输入框共用）：
/// 1. 识别 `winit 0.30` + `egui-winit 0.31` 在 Windows `WM_KEYDOWN(VK_PROCESSKEY)` 紧跟 `WM_CHAR`
///    时从同一按键合成的「导航/控制键 + 可打印文本」相邻事件对，剥离伪控制键并保留文本；
/// 2. 跟踪 `ImeEvent::Enabled` / `Preedit` / `Commit` / `Disabled` 状态转换；仅在之前处于组字态、
///    或本帧确实存在 `Enabled` / 非空 `Preedit` / `Commit` 时拦截 `Enter`/`Tab`/`Escape`/`Backspace`/方向键与重复键，
///    避免跨帧迟到的孤立 `ImeEvent::Disabled` 误吞后续正常的 `Enter`；
/// 3. 若系统输入法静默退出导致 `composing` 卡住，后续普通 `Event::Text`（且无 IME 组字事件）自动解锁。
pub(crate) fn guard_ime_events(composing: &mut bool, events: &mut Vec<egui::Event>) -> bool {
    let was_composing = *composing;
    let mut saw_enabled = false;
    let mut saw_preedit = false;
    let mut saw_commit = false;
    let mut saw_plain_text = false;
    let mut saw_shortcut_key = false;
    let mut ime_event_this_frame = false;

    for ev in events.iter() {
        match ev {
            egui::Event::Ime(ime_ev) => match ime_ev {
                egui::ImeEvent::Enabled => {
                    saw_enabled = true;
                    *composing = true;
                    ime_event_this_frame = true;
                }
                egui::ImeEvent::Preedit(s) => {
                    if !s.is_empty() {
                        saw_preedit = true;
                        *composing = true;
                        ime_event_this_frame = true;
                    } else {
                        if *composing || was_composing {
                            ime_event_this_frame = true;
                        }
                        *composing = false;
                    }
                }
                egui::ImeEvent::Commit(_) => {
                    saw_commit = true;
                    ime_event_this_frame = true;
                    *composing = false;
                }
                egui::ImeEvent::Disabled => {
                    if *composing || was_composing {
                        ime_event_this_frame = true;
                    }
                    *composing = false;
                }
            },
            egui::Event::Text(text)
                if !text.is_empty() && !text.chars().next().unwrap().is_control() =>
            {
                saw_plain_text = true;
            }
            egui::Event::Key {
                pressed: true,
                modifiers,
                ..
            } if modifiers.command || modifiers.ctrl || modifiers.alt => {
                saw_shortcut_key = true;
            }
            egui::Event::WindowFocused(false) | egui::Event::Paste(_) => {
                *composing = false;
            }
            _ => {}
        }
    }

    // 剥离 Windows `VK_PROCESSKEY` + `WM_CHAR` 合成的伪控制键：正常导航/控制键按下后绝不会在无其他
    // 按键事件介入的情况下紧跟可打印 `Event::Text`；仅检查 `physical_key == Some(key)` 避免误伤合成测试事件。
    let mut stripped_paired_key = false;
    if saw_plain_text && events.len() >= 2 {
        let mut drop_mask = vec![false; events.len()];
        for idx in 0..events.len() - 1 {
            let is_paired_nav = matches!(
                events[idx],
                egui::Event::Key {
                    key: k @ (egui::Key::Enter
                        | egui::Key::Escape
                        | egui::Key::Tab
                        | egui::Key::Backspace
                        | egui::Key::ArrowUp
                        | egui::Key::ArrowDown
                        | egui::Key::ArrowLeft
                        | egui::Key::ArrowRight),
                    physical_key: Some(pk),
                    pressed: true,
                    modifiers,
                    ..
                } if pk == k && !modifiers.command && !modifiers.ctrl && !modifiers.alt
            );
            let next_is_printable_text = matches!(
                &events[idx + 1],
                egui::Event::Text(t) if !t.is_empty() && !t.chars().next().unwrap().is_control()
            );
            if is_paired_nav && next_is_printable_text {
                drop_mask[idx] = true;
                stripped_paired_key = true;
            }
        }
        if stripped_paired_key {
            let mut cursor = 0usize;
            events.retain(|_| {
                let keep = !drop_mask[cursor];
                cursor += 1;
                keep
            });
        }
    }

    // 若系统输入法在焦点/布局切换期间静默退出组字，后续普通 `Event::Text` 或带 Ctrl/Cmd/Alt
    // 修饰的组合快捷键（如 Ctrl+Shift+↑ 选区跳转）自动解锁卡死的 `composing`。
    if (saw_plain_text || saw_shortcut_key)
        && !saw_preedit
        && !saw_enabled
        && !saw_commit
        && *composing
    {
        *composing = false;
        return stripped_paired_key;
    }

    let active = was_composing || *composing || ime_event_this_frame;
    if active {
        events.retain(|event| {
            let is_shortcut = matches!(
                event,
                egui::Event::Key { modifiers, .. }
                    if modifiers.command || modifiers.ctrl || modifiers.alt
            );
            if is_shortcut {
                return true;
            }
            !matches!(
                event,
                egui::Event::Key {
                    key: egui::Key::Enter
                        | egui::Key::Escape
                        | egui::Key::Tab
                        | egui::Key::Backspace
                        | egui::Key::ArrowUp
                        | egui::Key::ArrowDown
                        | egui::Key::ArrowLeft
                        | egui::Key::ArrowRight,
                    ..
                } | egui::Event::Key { repeat: true, .. }
            )
        });
    }
    active || stripped_paired_key
}

/// 在渲染 `TextEdit` 前执行统一的中文 IME 组字/上屏保护：
/// - 规避 egui 0.31 首帧获焦且同帧收到 `Enabled + Preedit` 丢字；
/// - 跟踪 `Enabled`/`Preedit`/`Commit`/`Disabled` 并在普通 `Event::Text` 到达或重新获焦时自动解锁卡死的组字态；
/// - 组字期或上屏同帧剥离 `Enter` 及候选框导航控制键，防止单行框失焦误提交或多行框误插换行。
fn guard_text_edit_ime(ui: &mut egui::Ui, id: egui::Id) -> bool {
    let ctx = ui.ctx();
    let key = id.with("ui_kit_text_edit_ime");
    let pass = ctx.cumulative_pass_nr();
    let prev_state = ctx.data(|d| d.get_temp::<TextEditImeState>(key).unwrap_or_default());
    // egui drops focus for Escape before rendering. Only reclaim that exact
    // input when composition was underway (or arrived with this Escape).
    // Never redirect a click or an explicit transfer to a different field.
    if ctx.memory(|m| m.focused().is_none() && m.had_focus_last_frame(id))
        && ctx.input(|i| i.focused && !i.pointer.any_pressed() && i.key_pressed(egui::Key::Escape))
        && (prev_state.composing || ime_event_in_frame(ctx))
    {
        ctx.memory_mut(|m| m.request_focus(id));
    }
    let mut state = prev_state;
    if !ctx.memory(|m| m.has_focus(id)) {
        if state.composing {
            state.composing = false;
            ctx.data_mut(|d| d.insert_temp(key, state));
        }
        return false;
    }
    // 菜单期间不得让单行框失焦、让多行框换行或触发外层默认按钮。
    if text_edit_context_menu_open(ctx, id) {
        ui.input_mut(|i| {
            i.events.retain(|ev| !matches!(ev, egui::Event::Key {
                key: egui::Key::Enter | egui::Key::Tab, pressed: true, ..
            }));
        });
    }
    if !ctx.memory(|m| m.had_focus_last_frame(id)) {
        // 新一轮获焦会话（例如上一格在组字中途点击失焦后切到新格并首次聚焦 `grid_edit`）
        // 绝不继承已卸载会话残留的 `composing = true`。
        state.composing = false;
        ui.input_mut(|input| {
            let has_preedit = input.events.iter().any(|e| {
                matches!(e, egui::Event::Ime(egui::ImeEvent::Preedit(t)) if !t.is_empty())
            });
            if has_preedit {
                input
                    .events
                    .retain(|e| !matches!(e, egui::Event::Ime(egui::ImeEvent::Enabled)));
            }
        });
    }
    let ime_busy = ui.input_mut(|i| guard_ime_events(&mut state.composing, &mut i.events));
    if ime_busy {
        state.busy_pass = Some(pass);
    }
    if state != prev_state {
        ctx.data_mut(|d| d.insert_temp(key, state));
    }
    ime_busy
}

pub(crate) fn ime_event_in_frame(ctx: &egui::Context) -> bool {
    ctx.input(|i| {
        i.events.iter().any(|ev| {
            matches!(
                ev,
                egui::Event::Ime(egui::ImeEvent::Commit(_))
            ) || matches!(
                ev,
                egui::Event::Ime(egui::ImeEvent::Preedit(s)) if !s.is_empty()
            )
        })
    })
}

fn can_submit_text(ui: &egui::Ui, response: &Response) -> bool {
    response.enabled()
        && (response.has_focus() || response.lost_focus())
        && !text_edit_ime_busy(ui.ctx(), response.id)
        && !any_text_edit_context_menu_open(ui.ctx())
}

/// Consume Enter exactly once. IME commits and context menus own their keystrokes.
pub fn text_edit_enter_submitted(ui: &mut egui::Ui, response: &Response) -> bool {
    can_submit_text(ui, response)
        && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter))
}

/// Search fields additionally support Shift+Enter. Return whether to go backwards.
pub(crate) fn search_enter_backwards(ui: &mut egui::Ui, response: &Response) -> Option<bool> {
    if !can_submit_text(ui, response) || ui.memory(|m| m.any_popup_open()) {
        return None;
    }
    ui.input_mut(|i| {
        if i.consume_key(egui::Modifiers::SHIFT, egui::Key::Enter) {
            Some(true)
        } else if i.consume_key(egui::Modifiers::NONE, egui::Key::Enter) {
            Some(i.modifiers.shift)
        } else {
            None
        }
    })
}

/// Shared input for fixed geometry and custom text layouts (grid, ribbon and formula bar).
/// Keep focus, IME and the clipboard menu bound to the same id, even inside a sized child.
pub(crate) struct EditField {
    id: egui::Id,
    multiline: bool,
    masked: bool,
    size: Option<Vec2>,
}

impl EditField {
    pub(crate) fn new(id: egui::Id) -> Self {
        Self { id, multiline: false, masked: false, size: None }
    }

    /// Let a control act on release after the focused field has received any
    /// pending text. Scope the exception to this field, viewport and pass.
    pub(crate) fn keep_focus_on_press(ctx: &egui::Context, id: egui::Id) {
        if ctx.memory(|m| m.has_focus(id)) {
            let key = id.with(("keep_focus_on_press", ctx.viewport_id()));
            let pass = ctx.cumulative_pass_nr();
            ctx.data_mut(|d| d.insert_temp(key, pass));
        }
    }

    pub(crate) fn multiline(mut self, multiline: bool) -> Self {
        self.multiline = multiline;
        self
    }

    pub(crate) fn masked(mut self, masked: bool) -> Self {
        self.masked = masked;
        self
    }

    pub(crate) fn sized(mut self, size: Vec2) -> Self {
        self.size = Some(size);
        self
    }

    pub(crate) fn show(
        self,
        ui: &mut egui::Ui,
        buf: &mut impl egui::TextBuffer,
        configure: impl for<'a> FnOnce(egui::TextEdit<'a>) -> egui::TextEdit<'a>,
    ) -> Response {
        self.output(ui, buf, None, configure).response
    }

    pub(crate) fn output(
        self,
        ui: &mut egui::Ui,
        buf: &mut impl egui::TextBuffer,
        layouter: Option<&mut dyn FnMut(&egui::Ui, &str, f32) -> Arc<egui::Galley>>,
        configure: impl for<'a> FnOnce(egui::TextEdit<'a>) -> egui::TextEdit<'a>,
    ) -> egui::text_edit::TextEditOutput {
        guard_text_edit_ime(ui, self.id);
        let paste_guard = ScopedPasteSanitizer::enter(ui.ctx(), self.multiline);
        let draw = |ui: &mut egui::Ui| {
            let edit = if self.multiline {
                egui::TextEdit::multiline(buf)
            } else {
                egui::TextEdit::singleline(buf)
            };
            let mut edit = configure(edit).id(self.id).password(self.masked);
            if let Some(layout) = layouter {
                edit = edit.layouter(layout);
            }
            // egui 0.31 surrenders focus in interact(), before reading text/IME.
            // Keep the outside press away from this TextEdit only. The context
            // menu and all later controls receive the original pointer.
            let pointer = if ui.input(|i| i.pointer.any_pressed()) && ui.memory(|m| m.has_focus(self.id)) {
                let key = self.id.with(("keep_focus_on_press", ui.ctx().viewport_id()));
                let pass = ui.ctx().cumulative_pass_nr();
                (ui.ctx().data_mut(|d| d.remove_temp::<u64>(key)) == Some(pass))
                    .then(|| ui.input_mut(|i| std::mem::take(&mut i.pointer)))
            } else {
                None
            };
            let output = edit.show(ui);
            if let Some(pointer) = pointer {
                ui.input_mut(|i| i.pointer = pointer);
            }
            output
        };
        let mut output = if let Some(size) = self.size {
            let layout = egui::Layout::centered_and_justified(ui.layout().main_dir());
            ui.allocate_ui_with_layout(size, layout, draw).inner
        } else {
            draw(ui)
        };
        drop(paste_guard);
        text_edit_context_menu(ui, &mut output.response, buf, self.multiline, self.masked);
        output
    }
}


/// 统一单行输入框（自带 Fluent 右键剪切/复制/粘贴/全选菜单 + 中文 IME 组字守卫）。
///
/// 可通过 `configure` 按需配置 `.desired_width(...)`、`.hint_text(...)`、`.font(...)`、`.frame(...)` 等属性。
pub fn singleline_edit<T: egui::TextBuffer>(
    ui: &mut egui::Ui,
    buf: &mut T,
    configure: impl for<'a> FnOnce(egui::TextEdit<'a>) -> egui::TextEdit<'a>,
) -> Response {
    singleline_edit_with_id(ui, ui.next_auto_id(), buf, configure)
}

/// 固定焦点 ID 的统一单行输入框（按实际 `edit_id` 安装中文 IME 组字守卫与 Fluent 右键菜单）。
pub fn singleline_edit_with_id<T: egui::TextBuffer>(
    ui: &mut egui::Ui,
    edit_id: egui::Id,
    buf: &mut T,
    configure: impl for<'a> FnOnce(egui::TextEdit<'a>) -> egui::TextEdit<'a>,
) -> Response {
    EditField::new(edit_id).show(ui, buf, configure)
}

/// 便捷单行输入框：指定宽度与占位提示（自带右键编辑菜单 + 中文 IME 守卫）。
pub fn singleline_input<T: egui::TextBuffer>(
    ui: &mut egui::Ui,
    buf: &mut T,
    desired_width: f32,
    hint: impl Into<egui::WidgetText>,
) -> Response {
    let hint = hint.into();
    singleline_edit(ui, buf, move |te| {
        te.desired_width(desired_width).hint_text(hint)
    })
}

/// 统一多行输入框（自带 Fluent 右键剪切/复制/粘贴/全选菜单 + 中文 IME 组字守卫）。
#[allow(dead_code)]
pub fn multiline_edit<T: egui::TextBuffer>(
    ui: &mut egui::Ui,
    buf: &mut T,
    configure: impl for<'a> FnOnce(egui::TextEdit<'a>) -> egui::TextEdit<'a>,
) -> Response {
    multiline_edit_with_id(ui, ui.next_auto_id(), buf, configure)
}

/// 固定焦点 ID 的多行输入框。菜单打开时，按键优先交给菜单，
/// 避免编辑器处理换行或将 Enter 传给外层的提交命令。
pub fn multiline_edit_with_id<T: egui::TextBuffer>(
    ui: &mut egui::Ui,
    edit_id: egui::Id,
    buf: &mut T,
    configure: impl for<'a> FnOnce(egui::TextEdit<'a>) -> egui::TextEdit<'a>,
) -> Response {
    multiline_edit_with_id_output(ui, edit_id, buf, configure).response
}

/// 固定焦点 ID 的多行输入框，返回完整 [`egui::text_edit::TextEditOutput`]（含 `galley` 与 `galley_pos`），
/// 供调用方复用排版结果执行查找高亮或滚动定位，避免重复克隆文本和重算布局。
pub fn multiline_edit_with_id_output<T: egui::TextBuffer>(
    ui: &mut egui::Ui,
    edit_id: egui::Id,
    buf: &mut T,
    configure: impl for<'a> FnOnce(egui::TextEdit<'a>) -> egui::TextEdit<'a>,
) -> egui::text_edit::TextEditOutput {
    EditField::new(edit_id).multiline(true).output(ui, buf, None, configure)
}

/// 固定焦点 ID 且支持自定义缓存 `layouter` 的多行输入框，返回完整 [`egui::text_edit::TextEditOutput`]，
/// 用于长批注等高频打字场景在未变更帧复用缓存 `Arc<Galley>`，跳过重复克隆文本与 `LayoutJob` 哈希。
pub fn multiline_edit_with_id_layouter_output<T: egui::TextBuffer>(
    ui: &mut egui::Ui,
    edit_id: egui::Id,
    buf: &mut T,
    layouter: &mut dyn FnMut(&egui::Ui, &str, f32) -> std::sync::Arc<egui::Galley>,
    configure: impl for<'a> FnOnce(egui::TextEdit<'a>) -> egui::TextEdit<'a>,
) -> egui::text_edit::TextEditOutput {
    EditField::new(edit_id).multiline(true).output(ui, buf, Some(layouter), configure)
}

/// 便捷多行输入框：指定宽度、行数与占位提示（自带右键编辑菜单 + 中文 IME 守卫）。
#[allow(dead_code)]
pub fn multiline_input<T: egui::TextBuffer>(
    ui: &mut egui::Ui,
    buf: &mut T,
    desired_width: f32,
    desired_rows: usize,
    hint: impl Into<egui::WidgetText>,
) -> Response {
    let hint = hint.into();
    multiline_edit(ui, buf, move |te| {
        te.desired_width(desired_width)
            .desired_rows(desired_rows)
            .hint_text(hint)
    })
}

/// 统一 Fluent 密码输入框（与 `text_input` 外观完全一致，内置明文/密文切换眼睛按钮）。
pub fn password_input(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash,
    buf: &mut String,
    hint: &str,
) -> Response {
    let pal = crate::theme::palette();
    let vis_id = ui.make_persistent_id(id_salt).with("pw_vis");
    let mut visible = ui.ctx().data(|d| d.get_temp::<bool>(vis_id).unwrap_or(false));
    let response = framed_text_input(
        ui, None, buf, hint, Vec2::new(f32::INFINITY, 34.0), Some(visible),
    );
    let eye_rect = Rect::from_center_size(
        egui::pos2(response.rect.right() - 16.0, response.rect.center().y),
        Vec2::splat(22.0),
    );
    let eye_resp = ui.interact(eye_rect, vis_id.with("btn"), Sense::click());
    if eye_resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        ui.painter().rect_filled(eye_rect, 4.0, pal.hover);
    }
    ui_icons::draw_mono(
        ui.painter(),
        eye_rect.shrink(4.0),
        if visible { Icon::Eye } else { Icon::EyeOff },
        if eye_resp.hovered() { pal.text } else { pal.text_weak },
    );
    if eye_resp
        .on_hover_text(if visible {
            crate::i18n::pick("隐藏密码", "Hide password")
        } else {
            crate::i18n::pick("显示密码", "Show password")
        })
        .clicked()
    {
        visible = !visible;
        ui.ctx().data_mut(|d| d.insert_temp(vis_id, visible));
    }
    response
}

/// 统一矢量缩放加减按钮（水平/垂直居中线画 `+`/`−`，绝不因字形基线偏位）。
pub fn zoom_step_btn(ui: &mut egui::Ui, plus: bool, enabled: bool, label: &str) -> Response {
    let pal = crate::theme::palette();
    let (rect, resp) = ui.allocate_exact_size(
        Vec2::new(20.0, 18.0),
        if enabled { Sense::click() } else { Sense::hover() },
    );
    if enabled && resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let hov_t = anim_hover(ui.ctx(), resp.id.with("zstep"), enabled && resp.hovered());
    let bg = if enabled && resp.is_pointer_button_down_on() {
        pal.pressed
    } else {
        lerp_color(Color32::TRANSPARENT, pal.hover_on_page, hov_t)
    };
    if bg != Color32::TRANSPARENT {
        ui.painter().rect_filled(rect, 4.0, bg);
    }
    let c = rect.center();
    let col = if enabled {
        lerp_color(pal.text_weak, pal.text, hov_t)
    } else {
        disabled_color(pal)
    };
    let st = Stroke::new(1.25_f32, col);
    ui.painter().line_segment([egui::pos2(c.x - 4.0, c.y), egui::pos2(c.x + 4.0, c.y)], st);
    if plus {
        ui.painter().line_segment([egui::pos2(c.x, c.y - 4.0), egui::pos2(c.x, c.y + 4.0)], st);
    }
    focus_ring(ui, &resp, rect, 4.0);
    a11y_name(&resp, label, enabled, None);
    resp.on_hover_text(label)
}

/// 检测当前上下文是否启用了 AccessKit（未启用无障碍树时跳过 `a11y_*` 字符串分配与闭包构造）。
#[inline]
pub fn is_accesskit_active(ctx: &egui::Context) -> bool {
    ctx.accesskit_node_builder(egui::accesskit_root_id(), |_| ()).is_some()
}

/// 同 `a11y_name`，但可访问矩形单独给（拆分按钮的主体不能把箭头区也算进去）
#[allow(dead_code)]
pub fn a11y_name_rect(
    resp: &egui::Response,
    label: &str,
    enabled: bool,
    rect: egui::Rect,
    ctx: &egui::Context,
) {
    a11y_name_rect_toggled(resp, label, enabled, rect, ctx, None);
}

/// 同 `a11y_name_rect`，支持同时向辅助功能暴露开关态（如大号拆分筛选按钮）。
pub fn a11y_name_rect_toggled(
    resp: &egui::Response,
    label: &str,
    enabled: bool,
    rect: egui::Rect,
    ctx: &egui::Context,
    toggled: Option<bool>,
) {
    if !is_accesskit_active(ctx) {
        return;
    }
    a11y_name(resp, label, enabled, toggled);
    // rect 是 egui 的逻辑点：accesskit 树由 egui 统一乘 pixels_per_point，
    // 这里再乘一次就会在 150%/200% 下把可访问矩形放大 ppp 倍（QA-05.2 只测 100% 时看不见）。
    let b = egui::accesskit::Rect {
        x0: rect.min.x as f64,
        y0: rect.min.y as f64,
        x1: rect.max.x as f64,
        y1: rect.max.y as f64,
    };
    let _ = ctx.accesskit_node_builder(resp.id, |node| {
        node.set_bounds(b);
    });
}

/// UI-24.2：给自绘控件指定可访问角色（Tab 页、菜单项等）
pub fn a11y_role(
    resp: &egui::Response,
    label: &str,
    role: egui::accesskit::Role,
    selected: Option<bool>,
) {
    if !is_accesskit_active(&resp.ctx) {
        return;
    }
    let text = label.to_string();
    let text2 = text.clone();
    resp.widget_info(move || {
        egui::WidgetInfo::labeled(egui::WidgetType::SelectableLabel, true, text2.clone())
    });
    let _ = resp.ctx.accesskit_node_builder(resp.id, |node| {
        node.set_role(role);
        node.set_label(text);
        if let Some(v) = selected {
            node.set_selected(v);
        }
    });
}

/// UI-29.3：空/错误/警告/信息四种状态的颜色，来自 Fluent 的状态色而不是随手取的灰。
pub fn state_color(kind: StateKind) -> Color32 {
    let pal = crate::theme::palette();
    match kind {
        StateKind::Empty => pal.text_weak,
        StateKind::Error => pal.err_fg,
        StateKind::Warn => pal.warn_fg,
        StateKind::Info => pal.accent,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StateKind {
    Empty,
    Error,
    Warn,
    Info,
}

/// 空/错误状态的统一版式：图标 + 标题 + 说明，垂直居中。
/// 为什么统一：此前「查找全部 0 处」「加载问题」各写一套 label，字号/颜色/留白都不同。
pub fn state_view(
    ui: &mut egui::Ui,
    kind: StateKind,
    icon: crate::ui_icons::Icon,
    title: &str,
    detail: &str,
) -> egui::Response {
    state_view_inner(ui, kind, icon, title, detail, None).0
}

/// 带可选主操作按钮的统一空/状态视图：点击按钮时返回 `true`。
pub fn state_view_with_action(
    ui: &mut egui::Ui,
    kind: StateKind,
    icon: crate::ui_icons::Icon,
    title: &str,
    detail: &str,
    action_label: Option<&str>,
) -> bool {
    state_view_inner(ui, kind, icon, title, detail, action_label).1
}

fn state_view_inner(
    ui: &mut egui::Ui,
    kind: StateKind,
    icon: crate::ui_icons::Icon,
    title: &str,
    detail: &str,
    action_label: Option<&str>,
) -> (egui::Response, bool) {
    let pal = crate::theme::palette();
    let color = state_color(kind);
    let empty = kind == StateKind::Empty;
    let mut clicked = false;
    let resp = ui
        .vertical_centered(|ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            let visible_h = ui.clip_rect().height().min(ui.available_height());
            if visible_h < 108.0 {
                let heading = ui.label(
                    RichText::new(title)
                        .font(medium_in(ui.ctx(), crate::tokens::text::BODY))
                        .color(if empty { pal.text } else { color }),
                );
                if visible_h >= 48.0 && !detail.is_empty() {
                    ui.add_space(crate::tokens::space::XS);
                    ui.add(
                        egui::Label::new(
                            RichText::new(detail)
                                .size(crate::tokens::text::SMALL)
                                .color(pal.text_weak),
                        )
                        .wrap(),
                    );
                }
                if let Some(btn_label) = action_label {
                    ui.add_space(crate::tokens::space::M);
                    if primary_button(ui, btn_label).clicked() {
                        clicked = true;
                    }
                }
                return if detail.is_empty() { heading } else { heading.on_hover_text(detail) };
            }
            ui.add_space(crate::tokens::space::XL);
            let (rect, resp) = ui.allocate_exact_size(
                Vec2::splat(crate::tokens::icon::XL),
                Sense::hover(),
            );
            crate::ui_icons::draw_mono(ui.painter(), rect, icon, if empty { pal.accent } else { color });
            ui.add_space(crate::tokens::space::L);
            ui.label(
                RichText::new(title)
                    .font(medium_in(ui.ctx(), crate::tokens::text::TITLE))
                    .color(if empty { pal.text } else { color }),
            );
            if !detail.is_empty() {
                ui.add_space(crate::tokens::space::XS);
                ui.add(
                    egui::Label::new(
                        RichText::new(detail)
                            .size(crate::tokens::text::BODY)
                            .color(pal.text_weak),
                    )
                    .wrap(),
                );
            }
            if let Some(btn_label) = action_label {
                ui.add_space(crate::tokens::space::M);
                if primary_button(ui, btn_label).clicked() {
                    clicked = true;
                }
            }
            ui.add_space(crate::tokens::space::XL);
            resp
        })
        .inner;
    (resp, clicked)
}

/// Banners and transient notifications use the same symbols, including in high contrast.
pub fn state_banner(
    ui: &mut egui::Ui,
    kind: StateKind,
    title: &str,
    detail: &str,
) -> egui::Response {
    let pal = crate::theme::palette();
    let color = state_color(kind);
    let (bg, border) = match kind {
        StateKind::Empty => (pal.card_bg, pal.card_border),
        StateKind::Error => (pal.err_bg, pal.err_border()),
        StateKind::Warn => (pal.warn_bg, pal.warn_border()),
        StateKind::Info => (pal.info_bg, pal.info_border()),
    };
    let symbol = match kind {
        StateKind::Error => Some(ToastLevel::Error),
        StateKind::Warn => Some(ToastLevel::Warn),
        StateKind::Info => Some(ToastLevel::Info),
        StateKind::Empty => None,
    };
    let resp = egui::Frame::NONE
        .fill(bg)
        .stroke(Stroke::new(1.0_f32, border))
        .corner_radius(6.0)
        .inner_margin(egui::Margin {
            left: if symbol.is_some() { 32 } else { 12 },
            right: 10,
            top: 8,
            bottom: 8,
        })
        .show(ui, |ui| {
            ui.set_width(ui.available_width().max(1.0));
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.add(
                    egui::Label::new(
                        RichText::new(title)
                            .font(medium_in(ui.ctx(), crate::tokens::text::BODY))
                            .color(color),
                    )
                    .wrap(),
                );
                if !detail.is_empty() {
                    ui.add(
                        egui::Label::new(
                            RichText::new(detail)
                                .size(crate::tokens::text::SMALL)
                                .color(pal.text_weak),
                        )
                        .wrap(),
                    );
                }
            });
        })
        .response;
    let bar = Rect::from_min_max(
        egui::pos2(resp.rect.left() + 1.0, resp.rect.top() + 5.0),
        egui::pos2(resp.rect.left() + 4.0, resp.rect.bottom() - 5.0),
    );
    ui.painter().rect_filled(bar, 1.5, color);
    if let Some(level) = symbol {
        let center = egui::pos2(resp.rect.left() + 16.0, resp.rect.top() + 17.0);
        feedback_icon(ui.painter(), center, level, color, pal.on_accent());
    }
    resp
}

/// UI-29.3：加载遮罩。默认保留顶部标题栏（38px）可操作（允许切换标签页、最小化/关闭窗口），
/// 支持真实百分比进度条与“取消”按钮（点击取消或按 Esc 返回 `true`）。
pub fn loading_overlay(ctx: &egui::Context, title: &str, detail: &str, progress: Option<f32>) {
    let _ = loading_overlay_cancellable(ctx, title, detail, progress, false);
}

/// Test both before adopting a task and when drawing its cancel button.
pub(crate) fn loading_escape_available(ctx: &egui::Context) -> bool {
    !ctx.wants_keyboard_input()
        && !ctx.memory(|m| m.any_popup_open())
        && !is_dialog_blocking(ctx)
        && !companion_owns_keyboard(ctx)
        && !any_text_edit_context_menu_open(ctx)
}

pub fn loading_overlay_cancellable(
    ctx: &egui::Context,
    title: &str,
    detail: &str,
    progress: Option<f32>,
    cancellable: bool,
) -> bool {
    let pal = crate::theme::palette();
    let screen = ctx.screen_rect();
    let title_h = 38.0_f32;
    let body = egui::Rect::from_min_max(
        egui::pos2(screen.min.x, (screen.min.y + title_h).min(screen.max.y)),
        screen.max,
    );
    let mut cancelled = false;
    if cancellable && loading_escape_available(ctx)
        && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
    {
        cancelled = true;
    }
    let progress = progress.filter(|n| n.is_finite()).map(|n| n.clamp(0.0, 1.0));
    let card_w = 348.0_f32.min((body.width() - 24.0).max(220.0));
    let card_h = match (progress.is_some(), cancellable) {
        (true, true) => 176.0,
        (true, false) => 136.0,
        (false, true) => 154.0,
        (false, false) => 116.0,
    };
    let card = egui::Rect::from_center_size(body.center(), Vec2::new(card_w, card_h));
    // 直接绘入高优先级 Tooltip 层，确保首帧即刻可见不闪空。必须与下面承接遮罩拦截和取消按钮的
    // Area 用同一个图层：另开图层会排到 Area 之后绘制，把取消按钮盖住。
    let layer = egui::Id::new("loading_overlay_block");
    let p = ctx.layer_painter(egui::LayerId::new(
        egui::Order::Tooltip,
        layer,
    ));
    p.rect_filled(body, 0.0, pal.dialog_scrim);
    let card_shape = egui::Frame::NONE
        .fill(pal.dialog_bg)
        .stroke(Stroke::new(crate::tokens::stroke::HAIR, pal.card_border))
        .corner_radius(CARD_R)
        .shadow(card_shadow(pal, 20, 6));
    p.add(card_shape.shadow.as_shape(card, CARD_R as f32));
    p.rect_filled(card, CARD_R as f32, pal.dialog_bg);
    p.rect_stroke(
        card,
        CARD_R as f32,
        Stroke::new(crate::tokens::stroke::HAIR, pal.card_border),
        egui::StrokeKind::Inside,
    );
    let animate = progress.is_none() && motion_duration(1.0) > 0.0;
    let c = egui::pos2(card.center().x, card.min.y + 30.0);
    if let Some(fraction) = progress {
        p.text(c, Align2::CENTER_CENTER, format!("{:.0}%", fraction * 100.0),
            medium_in(ctx, crate::tokens::text::DISPLAY), pal.accent);
    } else {
        let t = if animate { ctx.input(|i| i.time) as f32 } else { 0.0 };
        for i in 0..8 {
            let ang = t * 3.0 + i as f32 * std::f32::consts::TAU / 8.0;
            let opacity = 0.25 + 0.75 * (i as f32 / 8.0 + t * 1.5).fract();
            let dir = egui::vec2(ang.cos(), ang.sin());
            p.circle_filled(c + dir * 11.0, 2.0, pal.accent.gamma_multiply(opacity));
        }
    }
    let max_text_w = (card.width() - 32.0).max(80.0);
    let mut tjob = egui::text::LayoutJob::simple_singleline(
        title.to_owned(),
        medium_in(ctx, crate::tokens::text::TITLE),
        pal.text,
    );
    tjob.wrap = egui::text::TextWrapping::truncate_at_width(max_text_w);
    let tg = p.layout_job(tjob);
    let tpos = Align2::CENTER_CENTER
        .anchor_size(egui::pos2(card.center().x, card.min.y + 58.0), tg.size())
        .min;
    p.galley(tpos, tg, pal.text);
    if !detail.is_empty() {
        let mut djob = egui::text::LayoutJob::simple_singleline(
            detail.to_owned(),
            FontId::proportional(crate::tokens::text::SMALL),
            pal.text_weak,
        );
        djob.wrap = egui::text::TextWrapping::truncate_at_width(max_text_w);
        let dg = p.layout_job(djob);
        let dpos = Align2::CENTER_CENTER
            .anchor_size(egui::pos2(card.center().x, card.min.y + 78.0), dg.size())
            .min;
        p.galley(dpos, dg, pal.text_weak);
    }
    if let Some(pct) = progress {
        let bar_y = if cancellable { card.max.y - 70.0 } else { card.max.y - 30.0 };
        let bar = egui::Rect::from_min_size(
            egui::pos2(card.min.x + 24.0, bar_y),
            Vec2::new(card.width() - 48.0, 5.0),
        );
        p.rect_filled(bar, 2.5, pal.hover);
        let fill = egui::Rect::from_min_size(bar.min, Vec2::new(bar.width() * pct, bar.height()));
        p.rect_filled(fill, 2.5, pal.accent);
    }
    let _ = egui::Area::new(layer)
        .order(egui::Order::Tooltip)
        .fixed_pos(body.min)
        .default_size(body.size())
        .fade_in(false)
        .show(ctx, |ui| {
            let _ = ui.allocate_exact_size(body.size(), drag_only_sense());
            if cancellable {
                let btn_row = egui::Rect::from_min_max(
                    egui::pos2(card.left() + 16.0, card.bottom() - 44.0),
                    egui::pos2(card.right() - 16.0, card.bottom() - 12.0),
                );
                let mut child = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(btn_row)
                        .layout(egui::Layout::top_down(egui::Align::Center)),
                );
                child.vertical_centered(|ui| {
                    if secondary_button(ui, crate::i18n::pick("取消 (Esc)", "Cancel (Esc)"))
                        .clicked()
                    {
                        cancelled = true;
                    }
                });
            }
        });
    if animate {
        ctx.request_repaint_after(std::time::Duration::from_millis(33));
    }
    cancelled
}

/// 只拖动、不参与 Tab 焦点的 Sense（标题栏、缩放手柄、模态遮挡层都该用它）
pub fn drag_only_sense() -> egui::Sense {
    egui::Sense::from_bits_truncate(
        egui::Sense::click_and_drag().bits() & !egui::Sense::FOCUSABLE.bits(),
    )
}

/// UI-24.2：给自绘控件补可访问名字/角色/状态。
/// 自绘控件（pill、功能区大按钮）在 UIA 里默认只是个空图元，Narrator 读不到名字。
pub fn a11y_name(resp: &egui::Response, label: &str, enabled: bool, toggled: Option<bool>) {
    if !is_accesskit_active(&resp.ctx) {
        return;
    }
    let text = label.to_string();
    let text2 = text.clone();
    resp.widget_info(move || egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, text2.clone()));
    let _ = resp.ctx.accesskit_node_builder(resp.id, |node| {
        node.set_role(egui::accesskit::Role::Button);
        node.set_label(text);
        if !enabled {
            node.set_disabled();
        }
        if let Some(t) = toggled {
            node.set_toggled(if t {
                egui::accesskit::Toggled::True
            } else {
                egui::accesskit::Toggled::False
            });
        }
    });
}

/// Default dialog action in the current accent color.
pub struct BtnResp {
    pub clicked: bool,
}
impl BtnResp {
    pub fn clicked(&self) -> bool {
        self.clicked
    }
}

/// A hold may open a warning, but it cannot acknowledge that warning.
pub(crate) fn fresh_dialog_enter(ui: &egui::Ui) -> bool {
    ui.input(|i| i.events.iter().any(|event| matches!(event,
        egui::Event::Key { key: egui::Key::Enter, pressed: true, repeat: false, .. }
    )))
}

pub fn primary_button(ui: &mut egui::Ui, label: &str) -> BtnResp {
    let enabled = ui.is_enabled();
    let resp = actions::primary_action(ui, label);
    let in_modal = CURRENT_DLG_MODAL.with(|c| c.get());
    let enter = enabled
        && in_modal
        && !ime_event_in_frame(ui.ctx())
        && fresh_dialog_enter(ui)
        && !any_text_edit_context_menu_open(ui.ctx())
        && ui.ctx().memory(|m| m.focused().is_none())
        && !ui.ctx().memory(|m| m.any_popup_open());
    // A focused egui button also receives synthetic clicks from the
    // keyboard. Leave real pointer clicks usable during a key repeat.
    let repeated = in_modal && resp.clicked() && !resp.clicked_by(egui::PointerButton::Primary)
        && ui.input(|i| i.events.iter().any(|event| matches!(event,
            egui::Event::Key {
                key: egui::Key::Enter | egui::Key::Space, pressed: true, repeat: true, ..
            }
        )));
    BtnResp {
        clicked: (resp.clicked() && !repeated) || enter,
    }
}

fn button_focus_ring(ui: &egui::Ui, resp: &Response) {
    if resp.has_focus() {
        ui.painter().rect_stroke(
            resp.rect.expand(1.5),
            7.5,
            Stroke::new(crate::tokens::stroke::FOCUS, crate::theme::palette().accent),
            egui::StrokeKind::Outside,
        );
    }
}

/// 单行输入框的留白、点击范围和可访问范围共用同一矩形。
pub fn text_input(ui: &mut egui::Ui, buf: &mut String, hint: &str) -> Response {
    text_input_sized(ui, None, buf, hint, Vec2::new(f32::INFINITY, 34.0))
}

pub(crate) fn compact_text_input(
    ui: &mut egui::Ui,
    id: Option<egui::Id>,
    buf: &mut String,
    hint: &str,
) -> Response {
    text_input_sized(ui, id, buf, hint, Vec2::new(f32::INFINITY, 26.0))
}

pub(crate) fn text_input_sized(
    ui: &mut egui::Ui,
    id: Option<egui::Id>,
    buf: &mut String,
    hint: &str,
    size: Vec2,
) -> Response {
    framed_text_input(ui, id, buf, hint, size, None)
}

fn framed_text_input(
    ui: &mut egui::Ui,
    id: Option<egui::Id>,
    buf: &mut String,
    hint: &str,
    size: Vec2,
    password_visible: Option<bool>,
) -> Response {
    let pal = crate::theme::palette();
    let compact = size.y < 32.0;
    let margin = if password_visible.is_some() {
        egui::Margin { left: 10, right: 32, top: 4, bottom: 4 }
    } else if compact {
        egui::Margin::symmetric(8, 3)
    } else {
        egui::Margin::symmetric(10, 4)
    };
    let shape = ui.painter().add(egui::Shape::Noop);
    let edit_id = id.unwrap_or_else(|| ui.next_auto_id());
    let field = EditField::new(edit_id).masked(password_visible == Some(false));
    let mut response = field.show(ui, buf, |edit| {
        edit.frame(false)
            .margin(margin)
            .min_size(Vec2::new(0.0, size.y))
            .desired_width(size.x)
            .vertical_align(egui::Align::Center)
            .font(FontId::proportional(T_BODY))
            .text_color(pal.text)
            .hint_text(RichText::new(hint).size(T_BODY).color(pal.text_weak))
    });
    // egui 0.31 在框体上处理鼠标，但返回的 rect 扣除了 TextEdit 的 margin。
    response.rect += margin;
    let focused = response.has_focus();
    let hov_t = anim_hover(ui.ctx(), response.id.with("ti_hov"), response.hovered() && !focused);
    let border = if focused {
        Stroke::new(crate::tokens::stroke::FOCUS, pal.accent)
    } else {
        Stroke::new(1.0_f32, lerp_color(pal.card_border, pal.text_muted, hov_t))
    };
    ui.painter().set(shape, egui::epaint::RectShape::new(
        response.rect,
        4.0,
        if focused { pal.grid_bg } else if compact { pal.surface_subtle() } else { pal.card_bg },
        border,
        egui::StrokeKind::Inside,
    ));
    response
}

/// 紧凑文字按钮（组里放"插入行"这种短命令）
pub fn pill(ui: &mut egui::Ui, label: &str, tip: &str) -> Response {
    let enabled = ui.is_enabled();
    let pal = crate::theme::palette();
    let font = FontId::proportional(crate::tokens::text::BODY);
    // egui 已在禁用的父 Ui 上降低透明度，避免文字二次变淡。
    let galley = ui.painter().layout_no_wrap(label.to_owned(), font, pal.text);
    let size = Vec2::new(
        galley.size().x + crate::tokens::space::XL,
        crate::tokens::size::BTN_H,
    );
    let (rect, resp) = ui.allocate_exact_size(size, if enabled { Sense::click() } else { Sense::hover() });
    let bg = anim_state_bg(
        ui.ctx(),
        resp.id,
        enabled,
        false,
        resp.hovered(),
        resp.is_pointer_button_down_on(),
        pal.theme.is_dark(),
    );
    if bg != Color32::TRANSPARENT {
        ui.painter().rect_filled(rect, 3.0, bg);
    }
    let pos = Align2::CENTER_CENTER
        .anchor_size(rect.center(), galley.size())
        .min;
    ui.painter().galley(pos, galley, pal.text);
    focus_ring(ui, &resp, rect, 3.0);
    a11y_name(&resp, label, enabled, None);
    if !tip.is_empty() && tip != label {
        let _ = ui.ctx().accesskit_node_builder(resp.id, |node| node.set_description(tip));
    }
    if crate::debug_flags::ui_log_2() {
        eprintln!("[ui]   pill {} w={:.1} x={:.1}", label, rect.width(), rect.min.x);
    }
    if !tip.is_empty() && (resp.hovered() || resp.contains_pointer()) {
        resp.on_hover_text(tip)
    } else {
        resp
    }
}

/// 侧边栏和浮层使用相同的关闭图标、指针状态和键盘焦点。
pub fn close_icon_button(ui: &mut egui::Ui, tip: &str) -> Response {
    close_icon_button_sized(ui, Vec2::splat(24.0), tip)
}

pub(crate) fn close_icon_button_sized(ui: &mut egui::Ui, size: Vec2, tip: &str) -> Response {
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    paint_close_button(ui, rect, resp, tip)
}

/// 在已分配的卡片中按稳定 ID 布置移除按钮，列表重新排版时不串用相邻卡片的点击状态。
pub(crate) fn close_icon_button_at(ui: &egui::Ui, rect: Rect, id: egui::Id, tip: &str) -> Response {
    let resp = ui.interact(rect, id, Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand);
    paint_close_button(ui, rect, resp, tip)
}

fn paint_close_button(ui: &egui::Ui, rect: Rect, resp: Response, tip: &str) -> Response {
    let pal = crate::theme::palette();
    let hov_t = anim_hover(ui.ctx(), resp.id.with("close_hov"), resp.hovered());
    let bg = if resp.is_pointer_button_down_on() {
        pal.pressed
    } else {
        lerp_color(Color32::TRANSPARENT, pal.hover, hov_t)
    };
    if bg != Color32::TRANSPARENT {
        ui.painter().rect_filled(rect, 4.0, bg);
    }
    focus_ring(ui, &resp, rect, 4.0);
    let col = if resp.has_focus() {
        pal.text
    } else {
        lerp_color(pal.text_weak, pal.text, hov_t)
    };
    let icon_size = (rect.width().min(rect.height()) - 4.0).clamp(10.0, 20.0);
    ui_icons::draw_mono(ui.painter(), Rect::from_center_size(rect.center(), Vec2::splat(icon_size)), Icon::Close, col);
    a11y_name(
        &resp,
        if tip.is_empty() {
            crate::i18n::pick("关闭", "Close")
        } else {
            tip
        },
        resp.enabled(),
        None,
    );
    if !tip.is_empty() {
        resp.on_hover_text(tip)
    } else {
        resp
    }
}

/// 先排版再分配标签区：用相同的字形计算滚动边界和绘制省略号。
pub fn sheet_tab_label(ui: &egui::Ui, name: &str, active: bool, max_width: f32) -> Arc<egui::Galley> {
    let font = if active {
        medium_in(ui.ctx(), crate::tokens::text::BODY)
    } else {
        FontId::proportional(crate::tokens::text::BODY)
    };
    let mut job = egui::text::LayoutJob::simple_singleline(name.to_owned(), font, Color32::PLACEHOLDER);
    job.wrap = egui::text::TextWrapping::truncate_at_width((max_width - crate::tokens::size::SHEET_TAB_PAD).max(1.0));
    ui.painter().layout_job(job)
}

/// 绘制工作表标签视觉外观（复用于常态标签、平滑让位动画和拖拽悬浮胶囊）。
pub fn paint_sheet_tab_face(
    painter: &egui::Painter,
    rect: Rect,
    galley: Arc<egui::Galley>,
    active: bool,
    grouped: bool,
    hov_t: f32,
    lift_t: f32,
    color: Option<[u8; 3]>,
) {
    let pal = crate::theme::palette();
    let is_hc = pal.theme == crate::theme::AppTheme::HighContrast;
    let lift_t = lift_t.clamp(0.0, 1.0);
    let draw_rect = rect.translate(Vec2::new(0.0, -1.5 * lift_t));
    let chip = if active && lift_t < 0.01 {
        Rect::from_min_max(
            egui::pos2(draw_rect.left() + 1.0, draw_rect.top()),
            egui::pos2(draw_rect.right() - 1.0, draw_rect.bottom() - 2.0),
        )
    } else {
        draw_rect.shrink2(Vec2::new(1.0, 3.0))
    };
    let chip_r = if active && lift_t < 0.01 {
        egui::CornerRadius { nw: 0, ne: 0, sw: 6, se: 6 }
    } else {
        egui::CornerRadius::same(5)
    };
    let custom_rgb = color.map(|[r, g, b]| Color32::from_rgb(r, g, b));
    let (base_fill, base_text) = if active {
        active_tab_colors(pal)
    } else if grouped {
        (pal.accent_tint, pal.accent_hover)
    } else if let Some(tc) = custom_rgb.filter(|_| !is_hc) {
        let idle_tint = lerp_color(
            pal.title_bg,
            tc,
            if pal.theme.is_dark() { 0.16 } else { 0.11 },
        );
        (
            lerp_color(idle_tint, pal.hover_on_page, hov_t * 0.65),
            lerp_color(pal.text_weak, pal.text, 0.35 + hov_t * 0.45),
        )
    } else {
        (
            lerp_color(Color32::TRANSPARENT, pal.hover_on_page, hov_t),
            lerp_color(pal.text_weak, pal.text, hov_t * 0.6),
        )
    };
    let (fill, text_color) = if lift_t > 0.01 {
        let lifted_surface = if active || grouped {
            base_fill
        } else {
            pal.card_bg
        };
        (
            lerp_color(base_fill, lifted_surface, lift_t),
            lerp_color(base_text, if active { base_text } else { pal.text }, lift_t * 0.8),
        )
    } else {
        (base_fill, base_text)
    };

    if lift_t > 0.01 {
        let shadow = surface_shadow(
            pal,
            (9.0 * lift_t).round().max(2.0) as u8,
            (2.0 * lift_t).round() as i8,
            lift_t,
        );
        if shadow != egui::epaint::Shadow::NONE {
            painter.add(shadow.as_shape(chip, 5.0));
        }
    }

    if fill != Color32::TRANSPARENT {
        painter.rect_filled(chip, chip_r, fill);
    }
    let luma = |c: Color32| 0.299 * f32::from(c.r()) + 0.587 * f32::from(c.g()) + 0.114 * f32::from(c.b());
    let surface_ref = if fill == Color32::TRANSPARENT { pal.title_bg } else { fill };
    if active && lift_t < 0.01 && !is_hc {
        // 左右与底部细框（顶部与网格无缝衔接）+ 底部主题绿/自定义表色指示条
        painter.line_segment(
            [chip.left_top(), egui::pos2(chip.left(), chip.bottom() - 4.0)],
            Stroke::new(1.0_f32, pal.card_border),
        );
        painter.line_segment(
            [chip.right_top(), egui::pos2(chip.right(), chip.bottom() - 4.0)],
            Stroke::new(1.0_f32, pal.card_border),
        );
        let accent_bar_col = custom_rgb.unwrap_or(pal.accent);
        let bar = Rect::from_min_max(
            egui::pos2(chip.left() + 6.0, chip.bottom() - 2.5),
            egui::pos2(chip.right() - 6.0, chip.bottom()),
        );
        let bar_stroke = if custom_rgb.is_some() && (luma(accent_bar_col) - luma(surface_ref)).abs() < 36.0 {
            Stroke::new(0.75_f32, pal.text_weak.gamma_multiply(0.65))
        } else {
            Stroke::NONE
        };
        painter.rect(bar, 1.25, accent_bar_col, bar_stroke, egui::StrokeKind::Inside);
    } else if let Some(tc) = custom_rgb.filter(|_| lift_t < 0.01) {
        // Excel 风格：用底部色条替代前导彩色小圆点，避免多标签成排状态灯感
        let bar_h = if active { 2.5 } else { 2.0 };
        let bar = Rect::from_min_max(
            egui::pos2(chip.left() + 6.0, chip.bottom() - bar_h),
            egui::pos2(chip.right() - 6.0, chip.bottom()),
        );
        let bar_stroke = if is_hc {
            Stroke::new(0.75_f32, if active { text_color } else { pal.text_weak })
        } else if (luma(tc) - luma(surface_ref)).abs() < 36.0 {
            Stroke::new(0.75_f32, pal.text_weak.gamma_multiply(0.65))
        } else {
            Stroke::NONE
        };
        painter.rect(bar, 1.0, tc, bar_stroke, egui::StrokeKind::Inside);
    }
    if lift_t > 0.05 {
        let border_col = lerp_color(pal.card_border, pal.accent, 0.35);
        let stroke_col = lerp_color(Color32::TRANSPARENT, border_col, lift_t * 0.9);
        if stroke_col != Color32::TRANSPARENT {
            painter.rect_stroke(chip, 5.0, Stroke::new(1.0_f32, stroke_col), egui::StrokeKind::Inside);
        }
    }

    let center_y = draw_rect.center().y;
    let text_pos = Align2::CENTER_CENTER
        .anchor_size(egui::pos2(draw_rect.center().x, center_y), galley.size())
        .min;
    painter.galley_with_override_text_color(text_pos, galley, text_color);
}

/// 在 Ctrl+拖拽复制工作表时，为悬浮标签胶囊右上角绘制紧凑的圆形 `+` 复制徽标。
pub fn paint_sheet_tab_copy_badge(painter: &egui::Painter, pill_rect: Rect) {
    let pal = crate::theme::palette();
    let center = egui::pos2(pill_rect.right() - 4.0, pill_rect.top() + 5.5);
    let radius = 6.5_f32;
    painter.circle(
        center,
        radius,
        pal.accent,
        Stroke::new(1.25_f32, pal.card_bg),
    );
    let arm = 3.0_f32;
    let stroke = Stroke::new(1.5_f32, pal.on_accent());
    painter.line_segment(
        [egui::pos2(center.x - arm, center.y), egui::pos2(center.x + arm, center.y)],
        stroke,
    );
    painter.line_segment(
        [egui::pos2(center.x, center.y - arm), egui::pos2(center.x, center.y + arm)],
        stroke,
    );
}

/// 绘制工作表标签拖拽落点指示条；复制模式下在顶部附加 WPS/Excel 风格向下三角落点箭头。
pub fn paint_sheet_tab_drop_indicator(
    painter: &egui::Painter,
    x: f32,
    strip_rect: Rect,
    is_copy: bool,
) {
    let pal = crate::theme::palette();
    let ind = Rect::from_min_max(
        egui::pos2(x - 1.25, strip_rect.top() + 5.0),
        egui::pos2(x + 1.25, strip_rect.bottom() - 5.0),
    );
    painter.rect_filled(ind, 1.25, pal.accent);
    if is_copy {
        let tip_y = strip_rect.top() + 5.5;
        let top_y = (strip_rect.top() + 0.5).min(tip_y - 4.0);
        painter.add(egui::Shape::convex_polygon(
            vec![
                egui::pos2(x - 4.5, top_y),
                egui::pos2(x + 4.5, top_y),
                egui::pos2(x, tip_y),
            ],
            pal.accent,
            Stroke::NONE,
        ));
    }
}

/// 分配工作表标签交互槽位并支持水平让位偏移动画（`visual_dx`）与拖拽隐身（`ghost_source`）。
pub fn sheet_tab_animated(
    ui: &mut egui::Ui,
    name: &str,
    galley: Arc<egui::Galley>,
    active: bool,
    grouped: bool,
    color: Option<[u8; 3]>,
    visual_dx: f32,
    ghost_source: bool,
    suppress_hover: bool,
) -> Response {
    let size = Vec2::new(galley.size().x + crate::tokens::size::SHEET_TAB_PAD, crate::tokens::size::SHEET_TAB_H);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click_and_drag());
    a11y_role(&resp, name, egui::accesskit::Role::Tab, Some(active || grouped));
    let hov_t = anim_hover(
        ui.ctx(),
        resp.id.with("sheet_hov"),
        !suppress_hover && !active && !grouped && resp.hovered(),
    );
    let elided = galley.elided;
    if !ghost_source {
        let shifted = rect.translate(Vec2::new(visual_dx, 0.0));
        paint_sheet_tab_face(ui.painter(), shifted, galley, active, grouped, hov_t, 0.0, color);
        tab_focus_ring(ui, &resp, shifted.shrink2(Vec2::new(1.0, 3.0)), 5.0, active);
    }
    if elided && !suppress_hover {
        resp.on_hover_text(name)
    } else {
        resp
    }
}

#[allow(dead_code)]
pub fn sheet_tab(
    ui: &mut egui::Ui,
    name: &str,
    galley: Arc<egui::Galley>,
    active: bool,
    grouped: bool,
    color: Option<[u8; 3]>,
) -> Response {
    sheet_tab_animated(ui, name, galley, active, grouped, color, 0.0, false, false)
}

/// 统一样式的对话框窗口：自绘标题栏（左对齐标题 + 关闭按钮 + 可拖动），
/// 白底、1px 边框、圆角、投影；不再使用 egui 自带标题栏。
/// 本帧是否画过 ui_kit 模态对话框。命令层用它判断「模态对话框是否占着键盘」，
/// 不用逐个枚举 50 个对话框字段——只要对话框还开着，`Dlg::show` 每帧都会打标。
const DIALOG_SHOWN: &str = "ui_kit_dialog_shown";
const DIALOG_BLOCKING_PASS: &str = "ui_kit_dialog_blocking_pass";

fn dialog_blocking_pass_mark() -> egui::Id {
    egui::Id::new(DIALOG_BLOCKING_PASS)
}

const DIALOG_BLOCKING: &str = "ui_kit_dialog_blocking";

fn dialog_mark() -> egui::Id {
    egui::Id::new(DIALOG_SHOWN)
}

fn dialog_blocking_mark() -> egui::Id {
    egui::Id::new(DIALOG_BLOCKING)
}

/// 读一次即清：对话框关掉后标记不会残留到下一帧。
pub fn take_dialog_shown(ctx: &egui::Context) -> bool {
    ctx.data_mut(|d| d.remove_temp::<bool>(dialog_mark()).unwrap_or(false))
}

const FLOATING_RECTS: &str = "ui_kit_floating_rects";
const SIDE_PANEL_SHOWN: &str = "ui_kit_side_panel_shown";

fn floating_rects_mark() -> egui::Id {
    egui::Id::new(FLOATING_RECTS)
}

fn side_panel_mark() -> egui::Id {
    egui::Id::new(SIDE_PANEL_SHOWN)
}

/// 每帧起始清空一次；本帧任意 `block_background == true` 的 `Dlg::show` 执行后置 `true`，
/// 供后续 `CentralPanel`（`handle_keys` / `draw_grid_pane`）非破坏性读取，避免漏加 `dialog_modal` 布尔位导致穿透。
pub fn reset_dialog_blocking(ctx: &egui::Context) {
    ctx.data_mut(|d| {
        d.remove_temp::<bool>(dialog_blocking_mark());
        d.remove::<(u64, egui::Id, egui::LayerId)>(dialog_blocking_pass_mark());
        d.remove_temp::<Vec<egui::Rect>>(floating_rects_mark());
        d.remove_temp::<bool>(side_panel_mark());
        d.remove_temp::<bool>(companion_keyboard_mark());
    });
}

fn companion_keyboard_mark() -> egui::Id {
    egui::Id::new("ui_kit_companion_keyboard")
}

/// 本帧是否有「伴随窗口」（`Dlg::beside_grid`）处于激活状态。此时表格仍可滚动和点选，
/// 但按键归窗口所有；点回表格后窗口失活，按键随即交还表格。
pub fn companion_owns_keyboard(ctx: &egui::Context) -> bool {
    ctx.data(|d| d.get_temp::<bool>(companion_keyboard_mark()).unwrap_or(false))
}

/// 伴随窗口当前是否激活。刚打开的窗口视为激活；窗口自管快捷键的调用方须先问这里，
/// 否则用户点回表格后按 Delete、方向键仍会改到窗口里的内容。
pub fn companion_active(ctx: &egui::Context, salt: impl std::hash::Hash) -> bool {
    let id = egui::Id::new(("dlgwin_id", salt));
    let pass = ctx.cumulative_pass_nr();
    ctx.data(|d| {
        let continuing = d
            .get_temp::<u64>(id.with("shown"))
            .is_some_and(|last| pass.saturating_sub(last) <= 1);
        !continuing || d.get_temp::<bool>(id.with("active")).unwrap_or(true)
    })
}

pub fn is_dialog_blocking(ctx: &egui::Context) -> bool {
    ctx.data(|d| d.get_temp::<bool>(dialog_blocking_mark()).unwrap_or(false))
}

/// 本帧是否已绘制任意 `ui_kit::Dlg`（模态或非模态浮窗，不含停靠式左右侧边栏；非破坏性读取）。
pub fn any_dialog_or_floating_window_open(ctx: &egui::Context) -> bool {
    ctx.data(|d| {
        d.get_temp::<bool>(dialog_blocking_mark()).unwrap_or(false)
            || d.get_temp::<Vec<egui::Rect>>(floating_rects_mark())
                .is_some_and(|rects| !rects.is_empty())
    })
}

/// 本帧是否已绘制任意 `ui_kit::Dlg`（模态或非模态浮窗）或 `SidePanelCard` 侧边栏（非破坏性读取）。
pub fn any_overlay_or_side_panel_open(ctx: &egui::Context) -> bool {
    any_dialog_or_floating_window_open(ctx)
        || ctx.data(|d| d.get_temp::<bool>(side_panel_mark()).unwrap_or(false))
}

/// 判断屏幕坐标是否落在任意非模态浮动工具窗口（查找替换、监视窗口、协作面板等）内部，防止点击穿透到表格。
pub fn pointer_over_floating_window(ctx: &egui::Context, pos: egui::Pos2) -> bool {
    ctx.data(|d| {
        d.get_temp::<Vec<egui::Rect>>(floating_rects_mark())
            .is_some_and(|rects| rects.iter().any(|r| r.contains(pos)))
            // 带按钮的通知在帧末绘制，这里读到的是上一帧的位置。
            || d.get_temp::<Option<Rect>>(egui::Id::new(TOAST_ACTION_RECT))
                .flatten()
                .is_some_and(|r| r.contains(pos))
    })
}

pub struct Dlg {
    title: String,
    id_salt: Option<egui::Id>,
    width: f32,
    min_width: f32,
    max_width: Option<f32>,
    height: f32,
    max_height: Option<f32>,
    open: Option<*mut bool>,
    resizable: bool,
    anchor: Option<(egui::Align2, [f32; 2])>,
    default_pos: Option<egui::Pos2>,
    fill_override: Option<Color32>,
    stroke_override: Option<(f32, Color32)>,
    fade_in: bool,
    scrollable: bool,
    /// 插入函数向导「拾取」期间要临时放行背景点击，否则模态层会把拖选吃掉
    block_background: bool,
    /// 不锁表格、靠边打开，并按最后一次点击位置决定键盘归属，见 `beside_grid`。
    companion: bool,
    dismissible: bool,
}

/// 伴随窗口首次打开时距屏幕顶部与右侧的留白。
const COMPANION_TOP: f32 = 188.0;
const COMPANION_RIGHT: f32 = 28.0;

/// 靠右停放、让开功能区与编辑栏的窗口左上角位置。
pub(crate) fn beside_grid_pos(ctx: &egui::Context, width: f32) -> egui::Pos2 {
    let screen = ctx.screen_rect();
    egui::pos2(
        screen.right() - dialog_width(width, screen) - COMPANION_RIGHT,
        screen.top() + COMPANION_TOP,
    )
}

/// UI-13.3：窗口宽度不超过可用屏幕（左右各留 8px），避免小窗口下对话框被裁掉。
pub fn dialog_width(width: f32, screen: egui::Rect) -> f32 {
    width.clamp(200.0, (screen.width() - 16.0).max(200.0))
}

/// 在当前滚动区结束前跟随键盘焦点。外层弹窗无法替内层列表滚动。
pub(crate) fn scroll_to_focused_control(ui: &egui::Ui) {
    if let Some(fr) = ui.memory(|m| m.focused())
        .and_then(|fid| ui.ctx().read_response(fid))
    {
        if fr.gained_focus()
            && fr.layer_id == ui.layer_id()
            && ui.min_rect().intersects(fr.rect)
            && !ui.clip_rect().contains_rect(fr.rect)
        {
            ui.scroll_to_rect(fr.rect, Some(egui::Align::Center));
        }
    }
}

pub fn window(_ctx: &egui::Context, title: impl Into<String>, width: f32) -> Dlg {
    Dlg {
        title: title.into(),
        id_salt: None,
        width,
        min_width: 220.0,
        max_width: None,
        height: 0.0,
        max_height: None,
        open: None,
        resizable: false,
        anchor: None,
        default_pos: None,
        fill_override: None,
        stroke_override: None,
        fade_in: true,
        scrollable: true,
        block_background: true,
        companion: false,
        dismissible: true,
    }
}

impl Dlg {
    pub fn id_salt(mut self, salt: impl std::hash::Hash) -> Self {
        self.id_salt = Some(egui::Id::new(("dlgwin_id", salt)));
        self
    }
    pub fn open(mut self, open: &mut bool) -> Self {
        self.open = Some(open as *mut bool);
        self
    }
    pub fn default_width(mut self, w: f32) -> Self {
        self.width = w;
        self
    }
    pub fn min_width(mut self, w: f32) -> Self {
        self.min_width = w.max(200.0);
        self
    }
    pub fn max_width(mut self, w: f32) -> Self {
        self.max_width = Some(w.max(200.0));
        self
    }
    pub fn max_height(mut self, h: f32) -> Self {
        self.max_height = Some(h.max(120.0));
        self
    }
    pub fn default_pos(mut self, pos: egui::Pos2) -> Self {
        self.default_pos = Some(pos);
        self
    }
    pub fn fill_override(mut self, fill: Color32) -> Self {
        self.fill_override = Some(fill);
        self
    }
    pub fn stroke_override(mut self, width: f32, color: Color32) -> Self {
        self.stroke_override = Some((width, color));
        self
    }
    /// 禁用 120ms 淡入动画（用于批注编辑器等需要首帧即时键入且零级联重绘的轻量浮窗）。
    pub fn fade_in(mut self, v: bool) -> Self {
        self.fade_in = v;
        self
    }
    /// 关闭外层默认 `ScrollArea` 包装（用于内部已自管理独立虚拟化/非动画滚动区的浮窗，如批注编辑器）。
    pub fn scrollable(mut self, v: bool) -> Self {
        self.scrollable = v;
        self
    }
    pub fn default_size(mut self, s: [f32; 2]) -> Self {
        self.width = s[0];
        self.height = s[1];
        self
    }
    pub fn collapsible(self, _v: bool) -> Self {
        self
    }
    pub fn resizable(mut self, v: bool) -> Self {
        self.resizable = v;
        self
    }
    pub fn anchor(mut self, a: egui::Align2, offset: [f32; 2]) -> Self {
        self.anchor = Some((a, offset));
        self
    }
    /// 仅允许通过内容区显式操作完成的对话框，隐藏关闭按钮并忽略 Esc。
    pub fn dismissible(mut self, v: bool) -> Self {
        self.dismissible = v;
        self
    }
    /// 拾取区域时放行背景点击（对话框仍置顶，只是不再吞掉表格拖选）
    pub fn block_background(mut self, v: bool) -> Self {
        self.block_background = v;
        self
    }
    /// 需要对照数据使用的窗口：默认停在右上方，不压暗也不锁住表格，用户可以边看边滚动、点选。
    /// 点哪边，按键就归哪边；窗口激活时 Esc / Enter 的行为与模态对话框一致。
    pub fn beside_grid(mut self) -> Self {
        self.block_background = false;
        self.companion = true;
        self
    }
    pub fn frame(self, _f: egui::Frame) -> Self {
        self
    }

    pub fn show<R>(
        self,
        ctx: &egui::Context,
        add: impl FnOnce(&mut egui::Ui) -> R,
    ) -> Option<egui::InnerResponse<R>> {
        let mut add = Some(add);
        let mut inner = None;
        let response = self.show_dyn(ctx, &mut |ui| {
            if let Some(add) = add.take() {
                inner = Some(add(ui));
            }
        })?;
        Some(egui::InnerResponse::new(inner.expect("dialog body runs whenever the dialog is shown"), response))
    }

    /// 只补足小幅溢出，保留数据表与长文本的滚动区域。手动尺寸由调用方优先处理。
    fn fit_opening_size(&self, ui: &egui::Ui, width: f32, limit: f32, content: Vec2) -> Vec2 {
        let mut fitted = Vec2::new(self.width, self.height);
        let size = content.ceil();
        if self.height > 0.0 && size.y > self.height && size.y <= (self.height + 96.0).min(limit) {
            fitted.y = size.y;
        }

        // 纵向滚动条要到下一帧才占宽，避免刚好放下的一行因此又出现横向滚动条。
        let visible_h = if fitted.y > 0.0 { fitted.y.min(limit) } else { limit };
        let scrollbar = if size.y > visible_h { ui.spacing().scroll.allocated_width() } else { 0.0 };
        let needed = size.x + scrollbar + 2.0 * f32::from(crate::tokens::dialog::INSET);
        let available = ui.ctx().screen_rect().width() - 16.0;
        let max_w = self.max_width.unwrap_or(available).min(available);
        if needed > width && needed - width <= (width / 3.0).min(160.0) && needed <= max_w {
            fitted.x = needed;
        }
        fitted
    }

    /// `show` 的非泛型内核，全程序只编译一份；窗口、焦点与关闭逻辑写在这里，不要写进泛型外壳。
    /// 返回 `Some` 时 `add` 恰好执行过一次；对话框未打开时返回 `None` 且不执行。
    fn show_dyn(self, ctx: &egui::Context, add: &mut dyn FnMut(&mut egui::Ui)) -> Option<Response> {
        if let Some(p) = self.open {
            if unsafe { !*p } {
                return None;
            }
        }
        let id = self
            .id_salt
            .unwrap_or_else(|| egui::Id::new(("dlgwin", &self.title)));
        // UI-24.1：记住打开前的焦点，关闭时还回去
        let pass = ctx.cumulative_pass_nr();
        let opening = ctx.data_mut(|d| {
            let last = d.get_temp::<u64>(id.with("shown"));
            d.insert_temp(id.with("shown"), pass);
            last.is_none_or(|last| pass.saturating_sub(last) > 1)
        });
        let now = ctx.input(|i| i.time);
        if opening {
            let before = ctx.memory(|m| m.focused());
            ctx.data_mut(|d| {
                d.insert_temp(id.with("born"), now);
                d.insert_temp(id.with("focus_before"), before);
            });
        }
        let companion_active = self.companion && {
            let area_layer = egui::LayerId::new(egui::Order::Foreground, id.with("area"));
            let mut active = opening
                || ctx.data(|d| d.get_temp::<bool>(id.with("active")).unwrap_or(true));
            if !opening
                && ctx.input(|i| i.pointer.any_pressed())
                && let Some(pos) = ctx.input(|i| i.pointer.interact_pos())
            {
                // 窗口自己的下拉列表会伸出窗口外，点它仍算在窗口内操作。
                let hit = ctx.layer_id_at(pos);
                active = hit == Some(area_layer)
                    || (active
                        && ctx.memory(|m| m.any_popup_open())
                        && hit.is_some_and(|l| l.order > egui::Order::Middle));
            }
            ctx.data_mut(|d| {
                d.insert_temp(id.with("active"), active);
                if active {
                    d.insert_temp(companion_keyboard_mark(), true);
                }
            });
            active
        };
        // UI-24.2：对话框在可访问树里要有 Dialog 角色和标题
        let title = self.title.clone();
        let _ = ctx.accesskit_node_builder(id.with("a11y"), |node| {
            node.set_role(egui::accesskit::Role::Dialog);
            node.set_label(title);
        });
        let prev_blocking_area = if self.block_background {
            ctx.data(|d| {
                d.get_temp::<(u64, egui::Id, egui::LayerId)>(dialog_blocking_pass_mark())
                    .filter(|(p, prev_id, _)| *p == pass && *prev_id != id)
                    .map(|(_, _, prev_area)| prev_area)
            })
        } else {
            None
        };
        let stacked_modal = prev_blocking_area.is_some();
        let expected_area_layer = egui::LayerId::new(egui::Order::Foreground, id.with("area"));
        ctx.data_mut(|d| {
            d.insert_temp(dialog_mark(), true);
            if self.block_background {
                d.insert_temp(dialog_blocking_mark(), true);
                d.insert_temp(dialog_blocking_pass_mark(), (pass, id, expected_area_layer));
            }
        });
        let screen = ctx.screen_rect();
        let measured = ctx.memory(|m| m.area_rect(id.with("area")));
        // Only a drag gives the dialog a preferred size. A temporary viewport
        // constraint (small window, high DPI) must not replace its default.
        let default_size = Vec2::new(self.width, self.height);
        let manual = ctx.data(|d| d.get_temp::<Vec2>(id.with("preferred_size")));
        // 首次打开或可用空间改变时只测一次。重开沿用已测尺寸，表单编辑和长列表不反复撑大窗口。
        let fit_id = id.with("opening_fit");
        let fit = ctx.data(|d| d.get_temp::<(Rect, Vec2, Vec2)>(fit_id))
            .filter(|(viewport, base, _)| *viewport == screen && *base == default_size);
        let preferred = manual.or_else(|| fit.map(|(_, _, size)| size)).unwrap_or(default_size);
        let measure_fit = self.scrollable && manual.is_none() && fit.is_none();
        let mut fitted = default_size;
        let min_w = self.min_width.min((screen.width() - 16.0).max(200.0));
        let mut w = dialog_width(preferred.x.max(min_w), screen);
        if let Some(max_w) = self.max_width {
            w = w.min(max_w.max(min_w));
        }
        let mut h = preferred.y;
        let mut resized = false;
        let saved_pos = ctx
            .data(|d| d.get_temp::<(Rect, egui::Pos2)>(id.with("pos")))
            .filter(|(previous, _)| *previous == screen)
            .map(|(_, pos)| pos);
        let mut moved = false;
        let mut pos = saved_pos.unwrap_or_else(|| {
            if let Some(p) = self.default_pos {
                return p;
            }
            let (a, off) = self
                .anchor
                .unwrap_or((egui::Align2::CENTER_CENTER, [0.0, 0.0]));
            let est_h = measured.map_or_else(
                || if h > 0.0 { h + 80.0 } else { 420.0 },
                |r| r.height(),
            ).min(screen.height() - 8.0);
            if self.companion && self.anchor.is_none() {
                // 让开功能区与编辑栏，靠右停放，左侧数据保持可见；矮屏则上移以免底部按钮出界。
                let dock = beside_grid_pos(ctx, w);
                return egui::pos2(dock.x, dock.y.min(screen.bottom() - est_h - 8.0));
            }
            let p = a.align_size_within_rect(
                egui::vec2(w, est_h),
                screen,
            );
            p.min + egui::vec2(off[0], off[1])
        });
        pos.x = pos.x.clamp(screen.left() + 4.0, (screen.right() - w - 4.0).max(screen.left() + 4.0));
        pos.y = pos.y.clamp(screen.top() + 4.0, (screen.bottom() - 40.0).max(screen.top() + 4.0));
        let mut closed = false;
        let born = ctx.data(|d| d.get_temp::<f64>(id.with("born"))).unwrap_or(now);
        ctx.data_mut(|d| {
            d.insert_temp(egui::Id::new("dlg_born"), born);
        });
        let pal = crate::theme::palette();
        let enter = if self.fade_in { anim_enter(ctx, id) } else { 1.0 };
        // 模态遮挡：半透明深灰蓝遮罩压暗底层密集网格线，让弹窗干净浮出，并吞掉背景点击；
        // 当子模态弹窗叠在父模态弹窗（如打印预览 → 页面设置）上方时，遮罩与子弹窗统一置于 Foreground 顶层，
        // 并在子弹窗绘制完毕后按「遮罩 → 子弹窗」顺序一起置顶，确保本帧内子弹窗控件交互不被遮罩抢占，
        // 同时点击父弹窗外缘绝不抬升父弹窗（下拉框与右键菜单仍在 Tooltip 层之上）。
        let mut stacked_scrim_layer: Option<egui::LayerId> = None;
        if self.block_background {
            let base_scrim = lerp_color(Color32::TRANSPARENT, pal.dialog_scrim, enter);
            let scrim = if stacked_modal && base_scrim.a() > 0 {
                Color32::from_rgba_premultiplied(
                    (f32::from(base_scrim.r()) * 0.65).round() as u8,
                    (f32::from(base_scrim.g()) * 0.65).round() as u8,
                    (f32::from(base_scrim.b()) * 0.65).round() as u8,
                    (f32::from(base_scrim.a()) * 0.65).round() as u8,
                )
            } else {
                base_scrim
            };
            let scrim_order = if stacked_modal {
                egui::Order::Foreground
            } else {
                egui::Order::Middle
            };
            let scrim_out = egui::Area::new(id.with("block"))
                .order(scrim_order)
                .fixed_pos(screen.min)
                .fade_in(false)
                .show(ctx, |ui| {
                    let r = egui::Rect::from_min_size(screen.min, screen.size());
                    if scrim != Color32::TRANSPARENT {
                        ui.painter().rect_filled(r, 0.0, scrim);
                    }
                    // 遮挡层只吞点击，不参与 Tab 焦点（否则 Tab 会卡在它上面，进不到对话框里）
                    let resp = ui.interact(r, id.with("blocki"), drag_only_sense());
                    let _ = resp;
                });
            if stacked_modal {
                stacked_scrim_layer = Some(scrim_out.response.layer_id);
            }
        }
        let max_area_h = (screen.height() - 24.0).max(420.0);
        let area_h = if h > 0.0 {
            h + 80.0
        } else {
            let fit_from_pos = (screen.bottom() - pos.y - 8.0).clamp(240.0, max_area_h);
            self.max_height
                .map_or(fit_from_pos, |mh| fit_from_pos.min(mh.max(240.0)))
        };
        let slide_y = (1.0 - enter) * 3.0;
        let ppp = ctx.pixels_per_point().max(1.0);
        let raw_y = (pos.y + slide_y).min((screen.bottom() - 40.0).max(screen.top() + 4.0));
        let draw_pos = egui::pos2(
            (pos.x * ppp).round() / ppp,
            if enter >= 0.999 {
                (raw_y * ppp).round() / ppp
            } else {
                raw_y
            },
        );
        let out = egui::Area::new(id.with("area"))
            .order(egui::Order::Foreground)
            .fixed_pos(draw_pos)
            .default_size([w, area_h])
            .fade_in(false)
            .show(ctx, |ui| {
                let dlg_alpha = if enter >= 0.999 {
                    1.0
                } else {
                    (0.35 + 0.65 * enter).clamp(0.0, 1.0)
                };
                if dlg_alpha < 0.999 {
                    ui.multiply_opacity(dlg_alpha);
                }
                let high_contrast = pal.theme == crate::theme::AppTheme::HighContrast;
                let hairline = 1.0 / ctx.pixels_per_point();
                let radius = SURFACE_RADIUS_DIALOG;
                let frame_fill = self.fill_override.unwrap_or(pal.dialog_bg);
                let frame_stroke = self.stroke_override.map_or_else(
                    || Stroke::new(if high_contrast { 1.0 } else { hairline }, pal.card_border),
                    |(sw, sc)| Stroke::new(sw, sc),
                );
                let frame = egui::Frame::window(&ctx.style())
                    .fill(frame_fill)
                    .stroke(frame_stroke)
                    .corner_radius(radius)
                    .shadow(dialog_shadow_scaled(pal, dlg_alpha))
                    .inner_margin(egui::Margin::same(0));
                let fr = frame
                    .show(ui, |ui| {
                        ui.set_width(w);
                        use crate::tokens::{dialog, space, text};
                        let inset = f32::from(dialog::INSET);
                        let (trect, tresp) = ui.allocate_exact_size(
                            egui::vec2(w, dialog::TITLE_H),
                            drag_only_sense(),
                        );
                        let title_fill = self.fill_override.map_or(pal.ribbon_bg, |bg| {
                            if high_contrast {
                                pal.ribbon_bg
                            } else {
                                lerp_color(bg, pal.ribbon_bg, 0.28)
                            }
                        });
                        ui.painter().rect_filled(
                            trect,
                            egui::CornerRadius { nw: radius - 1, ne: radius - 1, sw: 0, se: 0 },
                            title_fill,
                        );
                        ui.painter().line_segment(
                            [
                                egui::pos2(trect.left() + 1.0, trect.bottom() - 0.5),
                                egui::pos2(trect.right() - 1.0, trect.bottom() - 0.5),
                            ],
                            Stroke::new(1.0 / ctx.pixels_per_point(), pal.chrome_separator()),
                        );
                        let mut title = egui::text::LayoutJob::simple_singleline(
                            self.title.to_string(), medium_in(ctx, text::H2), pal.text,
                        );
                        title.wrap = egui::text::TextWrapping::truncate_at_width((w - inset - 50.0).max(1.0));
                        let title = ui.painter().layout_job(title);
                        let title_pos = egui::pos2(trect.left() + inset, trect.center().y - title.size().y * 0.5);
                        if title.elided {
                            ui.interact(Rect::from_min_size(title_pos, title.size()), id.with("title"), Sense::hover())
                                .on_hover_text(self.title.to_string());
                        }
                        ui.painter().galley(title_pos, title, pal.text);
                        // 内嵌圆角关闭按钮（替代老式铺满顶栏右角的红块）
                        if self.dismissible {
                            let crect = egui::Rect::from_center_size(
                                egui::pos2(trect.right() - 24.0, trect.center().y),
                                egui::vec2(28.0, 28.0),
                            );
                            let cresp = ui.interact(
                                crect,
                                id.with("close"),
                                egui::Sense::click(),
                            );
                            let cresp = paint_close_button(
                                ui,
                                crect,
                                cresp,
                                crate::i18n::pick("关闭", "Close"),
                            );
                            if cresp.clicked() {
                                closed = true;
                            }
                        }
                        if tresp.dragged() {
                            moved = true;
                            pos += tresp.drag_delta();
                        }
                        let body = egui::Frame::NONE.inner_margin(egui::Margin::symmetric(dialog::INSET, 16));
                        let _modal_guard = ModalDlgGuard(
                            CURRENT_DLG_MODAL
                                .with(|c| c.replace(self.block_background || companion_active)),
                        );
                        body
                            .show(ui, |ui| {
                                let content_width = (w - inset * 2.0).max(1.0);
                                ui.set_width(content_width);
                                ui.set_max_width(content_width);
                                ui.spacing_mut().interact_size.y = dialog::FIELD_H;
                                ui.spacing_mut().item_spacing = Vec2::splat(space::L);
                                // 复选框仅 14pt 宽；沿用全局 6pt 圆角会看起来像单选框。
                                let radius = egui::CornerRadius::same(crate::tokens::radius::MD as u8);
                                let widgets = &mut ui.visuals_mut().widgets;
                                widgets.inactive.corner_radius = radius;
                                widgets.hovered.corner_radius = radius;
                                widgets.active.corner_radius = radius;
                                widgets.open.corner_radius = radius;
                                // 标题与外边距留在视口内，未指定高度的对话框也可滚至底部。
                                let top_inset = ui.cursor().top() - trect.top();
                                let mut limit = (screen.height() - top_inset - 18.0 - 10.0).max(1.0);
                                if let Some(max_h) = self.max_height {
                                    limit = limit.min((max_h - top_inset).max(120.0));
                                }
                                let body_height = if h > 0.0 { h.min(limit) } else { limit };
                                ui.set_max_height(body_height);
                                if self.scrollable {
                                    let size = scroll_dialog_body(ui, body_height, add);
                                    if measure_fit {
                                        fitted = self.fit_opening_size(ui, w, limit, size);
                                    }
                                } else {
                                    add(ui);
                                }
                            });
                        if self.resizable {
                            let bottom = ui.min_rect().bottom();
                            let gr = egui::Rect::from_min_size(
                                egui::pos2(trect.right() - 12.0, bottom - 12.0),
                                egui::vec2(12.0, 12.0),
                            );
                            let g = ui.interact(gr, id.with("grip"), drag_only_sense())
                                .on_hover_cursor(egui::CursorIcon::ResizeNwSe);
                            let gc = if g.hovered() || g.dragged() {
                                pal.text_weak
                            } else {
                                pal.card_border
                            };
                            for (dx, dy) in [(3.5, 3.5), (7.5, 3.5), (3.5, 7.5)] {
                                ui.painter().circle_filled(
                                    egui::pos2(gr.right() - dx, gr.bottom() - dy),
                                    1.0,
                                    gc,
                                );
                            }
                            if g.dragged() {
                                resized = true;
                                let d = g.drag_delta();
                                w = (w + d.x).max(min_w);
                                let cur_h = if h > 0.0 { h } else { bottom - trect.bottom() };
                                h = (cur_h + d.y).max(120.0);
                            }
                        }
                    });
                paint_dark_top_specular(ui.painter(), fr.response.rect, f32::from(radius), pal, dlg_alpha);
                // UI-24.1：模态对话框把 Tab/Shift+Tab 锁在本层内；
                // 非模态浮动工具窗（查找替换、监视窗口、协作面板等）绝不设 modal_layer，允许自由编辑主表格。
                let layer = ui.layer_id();
                let focus_in_self = ui
                    .memory(|m| m.focused())
                    .and_then(|fid| ui.ctx().read_response(fid))
                    .is_some_and(|r| r.layer_id == layer);
                let any_popup_open = ctx.memory(|m| m.any_popup_open());
                let above_modal = ctx.memory(|m| m.is_above_modal_layer(layer));
                let esc_close = self.dismissible
                    && !any_popup_open
                    && above_modal
                    && ctx.input(|i| i.key_pressed(egui::Key::Escape))
                    && (self.block_background || companion_active || focus_in_self);
                let caller_closed = self.open.is_some_and(|p| unsafe { !*p });
                let closing = closed || caller_closed || esc_close;
                if self.block_background {
                    ui.memory_mut(|m| {
                        if closing {
                            m.set_modal_layer(egui::LayerId::background());
                        } else {
                            m.set_modal_layer(layer);
                        }
                    });
                }
                esc_close
            });
        let esc_close = out.inner;
        let caller_closed = self.open.is_some_and(|p| unsafe { !*p });
        let closing = closed || caller_closed || esc_close;
        if let Some(scrim_layer) = stacked_scrim_layer {
            let area_layer = out.response.layer_id;
            debug_assert_eq!(area_layer, expected_area_layer);
            // egui's `Areas::end_pass` uses a stable sort on `wants_to_be_on_top`, so calling
            // `move_to_top(scrim)` + `move_to_top(area)` leaves `scrim` permanently above `area`
            // whenever `area` already existed in `Order::Foreground` from an earlier standalone open.
            // Pin `area` as a sublayer of `scrim` so `end_pass` always splices `[scrim, area]` on top.
            ctx.move_to_top(scrim_layer);
            ctx.set_sublayer(scrim_layer, area_layer);
            if !closing {
                let misordered = ctx.memory(|m| {
                    let mut prev_pos: Option<usize> = None;
                    let mut scrim_pos: Option<usize> = None;
                    let mut area_pos: Option<usize> = None;
                    for (idx, l) in m.layer_ids().enumerate() {
                        if Some(l) == prev_blocking_area {
                            prev_pos = Some(idx);
                        }
                        if l == scrim_layer {
                            scrim_pos = Some(idx);
                        }
                        if l == area_layer {
                            area_pos = Some(idx);
                        }
                    }
                    let ordered = scrim_pos.is_some_and(|sp| {
                        area_pos.is_some_and(|ap| ap > sp)
                            && prev_blocking_area.is_none_or(|prev| {
                                m.areas().visible_last_frame(&prev)
                                    && prev_pos.is_some_and(|pp| sp > pp)
                            })
                    });
                    !ordered
                });
                if misordered {
                    ctx.request_discard("stacked_modal_z_order");
                }
            }
        }
        if !self.block_background {
            let rect = out.response.rect;
            ctx.data_mut(|d| {
                let mut rects = d
                    .get_temp::<Vec<egui::Rect>>(floating_rects_mark())
                    .unwrap_or_default();
                rects.push(rect);
                d.insert_temp(floating_rects_mark(), rects);
            });
        }
        if closing {
            if let Some(p) = self.open {
                unsafe { *p = false; }
            }
            // 关闭对话框的那一帧吞掉 Enter/Esc 并临时屏蔽背景网格键盘，防止关闭按键穿透到表格推进选区。
            ctx.input_mut(|i| {
                i.consume_key(egui::Modifiers::NONE, egui::Key::Enter);
                i.consume_key(egui::Modifiers::NONE, egui::Key::Escape);
            });
            ctx.data_mut(|d| d.insert_temp(dialog_blocking_mark(), true));
            let opener = ctx.data_mut(|d| {
                d.remove::<u64>(id.with("shown"));
                d.remove_temp::<Option<egui::Id>>(id.with("focus_before")).flatten()
            });
            let focused = ctx.memory(|m| m.focused());
            let layer = out.response.layer_id;
            let owns_focus = focused.and_then(|f| ctx.read_response(f)).is_some_and(|r| r.layer_id == layer);
            if focused.is_none() || owns_focus || focused == opener {
                // A menu item can disappear as soon as it opens the dialog. Restoring
                // its ID would leave AccessKit pointing outside the current tree.
                let restore = opener.filter(|id| ctx.viewport(|v| {
                    v.this_pass.widgets.get(*id).is_some_and(|w| w.enabled && w.sense.is_focusable() && w.layer_id != layer)
                        && v.this_pass.accesskit_state.as_ref().is_none_or(|s| s.nodes.contains_key(id))
                }));
                if let Some(id) = restore {
                    ctx.memory_mut(|m| m.request_focus(id));
                } else if let Some(id) = focused {
                    ctx.memory_mut(|m| m.surrender_focus(id));
                }
            }
        }
        let fitting = measure_fit && fitted != default_size;
        let stable = measured.is_some_and(|r| (r.size() - out.response.rect.size()).abs().max_elem() < 1.0);
        ctx.data_mut(|d| {
            if measure_fit {
                d.insert_temp(fit_id, (screen, default_size, fitted));
            }
            // 切换屏幕时 Area 仍保存旧高度，等真实尺寸稳定再记住锚点。手动拖动立即生效。
            if moved || resized || (saved_pos.is_none() && stable && !fitting) {
                d.insert_temp(id.with("pos"), (screen, pos));
            }
            if resized {
                d.insert_temp(id.with("preferred_size"), Vec2::new(w, h));
            }
        });
        if fitting {
            ctx.request_repaint();
        }
        Some(out.response)
    }
}

/// 对话框刚打开时把焦点给第一个输入框
pub fn autofocus(ui: &mut egui::Ui, resp: &Response) {
    let now = ui.input(|i| i.time);
    let born = ui
        .ctx()
        .data(|d| d.get_temp::<f64>(egui::Id::new("dlg_born")))
        .unwrap_or(-10.0);
    if now - born < 0.6 && ui.ctx().memory(|m| m.focused().is_none()) {
        resp.request_focus();
    }
}

/// 数字与同排字段对齐，过长的值显示省略号，完整值可悬停查看；点击数值区或聚焦键入数字可直接编辑。
pub fn spin(ui: &mut egui::Ui, v: &mut f64, min: f64, max: f64, step: f64, width: f32) -> bool {
    spin_number(ui, v, min, max, step, width, false)
}

/// Small workbook tolerances may differ below 1e-9. Allow the input to
/// round-trip the stored value, including when the editor simply lost focus.
pub(crate) fn spin_exact(
    ui: &mut egui::Ui,
    v: &mut f64,
    min: f64,
    max: f64,
    step: f64,
    width: f32,
) -> bool {
    spin_number(ui, v, min, max, step, width, true)
}

fn spin_number(
    ui: &mut egui::Ui,
    v: &mut f64,
    min: f64,
    max: f64,
    step: f64,
    width: f32,
    exact: bool,
) -> bool {
    let format_value = |n: f64| {
        if exact {
            n.to_string()
        } else {
            egui::emath::format_with_decimals_in_range(n, 0..=6)
        }
    };
    let parsed_value = |text: &str, current: f64| {
        let parsed = text.trim().parse::<f64>().ok()?;
        if exact && (!parsed.is_finite() || parsed == current) {
            return None;
        }
        Some(parsed.clamp(min, max))
    };
    use egui::accesskit::Action;
    let pal = crate::theme::palette();
    let height = ui.spacing().interact_size.y.max(26.0);
    let (rect, mut resp) = ui.allocate_exact_size(Vec2::new(width, height), Sense::click());
    let step_w = 20.0;
    let arrow_left = rect.right() - step_w;
    let a = Rect::from_min_max(egui::pos2(arrow_left, rect.top()), egui::pos2(rect.right(), rect.center().y));
    let b = Rect::from_min_max(a.left_bottom(), rect.right_bottom());
    let edit_state_id = resp.id.with("spin_edit");
    let edit_widget_id = resp.id.with("spin_edit_input");
    let mut edit_buf = ui.ctx().data(|d| d.get_temp::<String>(edit_state_id));
    let resp_focused = resp.has_focus();
    let focused = resp_focused || (edit_buf.is_some() && ui.memory(|m| m.has_focus(edit_widget_id)));
    if edit_buf.is_none() {
        ui.memory_mut(|m| m.set_focus_lock_filter(resp.id, egui::EventFilter {
            vertical_arrows: true,
            ..Default::default()
        }));
    }
    let mut ticks = ui.input_mut(|i| {
        let mut ticks = i.num_accesskit_action_requests(resp.id, Action::Increment) as i32
            - i.num_accesskit_action_requests(resp.id, Action::Decrement) as i32;
        if resp_focused && edit_buf.is_none() {
            ticks += i.count_and_consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp) as i32
                - i.count_and_consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown) as i32;
        }
        ticks
    });
    let mut start_edit_with: Option<String> = None;
    if resp.enabled() && resp.clicked_by(egui::PointerButton::Primary) {
        if let Some(pos) = resp.interact_pointer_pos() {
            if pos.x >= arrow_left {
                ticks += if pos.y < rect.center().y { 1 } else { -1 };
                // 点击步进箭头前先提交正在编辑的数值
                if let Some(buf) = edit_buf.take() {
                    if let Some(clamped) = parsed_value(&buf, *v) {
                        if clamped != *v {
                            *v = clamped;
                            resp.mark_changed();
                        }
                    }
                    ui.ctx().data_mut(|d| d.remove_temp::<String>(edit_state_id));
                }
            } else if edit_buf.is_none() {
                start_edit_with = Some(format_value(*v));
            }
        }
    }
    if resp.enabled() && resp.has_focus() && edit_buf.is_none() && start_edit_with.is_none() {
        // Focus the field on numeric input. EditField will read the original
        // events below, including this first digit and any following keys.
        if ui.input(|i| i.events.iter().any(|ev| {
            matches!(ev, egui::Event::Text(s) if !s.is_empty()
                && s.chars().all(|c| c.is_ascii_digit() || matches!(c, '.' | '-' | '+')))
        })) {
            start_edit_with = Some(String::new());
        }
    }
    if let Some(init) = start_edit_with {
        edit_buf = Some(init);
        ui.ctx().data_mut(|d| d.insert_temp(edit_state_id, edit_buf.clone().unwrap()));
        ui.memory_mut(|m| m.request_focus(edit_widget_id));
    }
    if resp.enabled() && ticks != 0 {
        let value = (*v + ticks as f64 * step).clamp(min, max);
        if value != *v {
            *v = value;
            resp.mark_changed();
        }
    }
    resp.widget_info(|| egui::WidgetInfo::drag_value(resp.enabled(), *v));
    let _ = ui.ctx().accesskit_node_builder(resp.id, |node| {
        node.set_min_numeric_value(min);
        node.set_max_numeric_value(max);
        node.set_numeric_value_step(step);
        if resp.enabled() && *v < max { node.add_action(Action::Increment); }
        if resp.enabled() && *v > min { node.add_action(Action::Decrement); }
    });
    let spin_hov = anim_hover(ui.ctx(), resp.id.with("spin_hov"), resp.hovered() && !focused);
    let border_col = if focused {
        pal.accent
    } else {
        lerp_color(pal.card_border, pal.text_muted, spin_hov)
    };
    ui.painter().rect(
        rect,
        4.0,
        pal.grid_bg,
        Stroke::new(if focused { crate::tokens::stroke::FOCUS } else { 1.0 }, border_col),
        egui::StrokeKind::Inside,
    );
    let value_rect = Rect::from_min_max(rect.min, egui::pos2(arrow_left, rect.bottom()))
        .shrink2(Vec2::new(4.0, 0.0));
    let txt = format_value(*v);
    let mut elided = false;
    if let Some(mut buf) = edit_buf {
        let te_resp = ui.allocate_new_ui(
            egui::UiBuilder::new()
                .max_rect(value_rect)
                .layout(egui::Layout::centered_and_justified(egui::Direction::TopDown)),
            |ui| singleline_edit_with_id(ui, edit_widget_id, &mut buf, |edit| {
                edit.frame(false)
                    .horizontal_align(egui::Align::Max)
                    .vertical_align(egui::Align::Center)
                    .font(FontId::proportional(T_BODY))
                    .text_color(pal.text)
            }),
        ).inner;
        let enter_hit = text_edit_enter_submitted(ui, &te_resp);
        let ctx_menu_open = text_edit_context_menu_open(ui.ctx(), te_resp.id);
        let esc_hit =
            !ctx_menu_open && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
        if esc_hit {
            ui.ctx().data_mut(|d| d.remove_temp::<String>(edit_state_id));
            ui.memory_mut(|m| m.request_focus(resp.id));
        } else if enter_hit || (te_resp.lost_focus() && !ctx_menu_open) {
            if let Some(clamped) = parsed_value(&buf, *v) {
                let changed = if exact {
                    clamped != *v
                } else {
                    (clamped - *v).abs() > 1e-9
                };
                if changed {
                    *v = clamped;
                    resp.mark_changed();
                }
            }
            ui.ctx().data_mut(|d| d.remove_temp::<String>(edit_state_id));
            if enter_hit {
                ui.memory_mut(|m| m.request_focus(resp.id));
            }
        } else {
            ui.ctx().data_mut(|d| d.insert_temp(edit_state_id, buf));
        }
    } else {
        let mut job = egui::text::LayoutJob::simple_singleline(txt.clone(), FontId::proportional(T_BODY), pal.text);
        job.wrap = egui::text::TextWrapping::truncate_at_width(value_rect.width().max(1.0));
        let galley = ui.painter().layout_job(job);
        elided = galley.elided;
        let pos = Align2::RIGHT_CENTER.anchor_size(value_rect.right_center(), galley.size()).min;
        ui.painter_at(value_rect).galley(pos, galley, pal.text);
    }
    ui.painter().line_segment(
        [
            egui::pos2(rect.right() - step_w, rect.top() + 3.0),
            egui::pos2(rect.right() - step_w, rect.bottom() - 3.0),
        ],
        Stroke::new(1.0_f32, pal.card_border),
    );
    let pointer = resp.hover_pos();
    for (r, up, enabled) in [(a, true, *v < max), (b, false, *v > min)] {
        let hv = enabled && pointer.is_some_and(|pos| r.contains(pos));
        let step_hov = anim_hover(ui.ctx(), resp.id.with(("spin_step", up)), hv);
        let fill = if hv && resp.is_pointer_button_down_on() {
            pal.pressed
        } else {
            lerp_color(Color32::TRANSPARENT, pal.hover, step_hov)
        };
        if fill != Color32::TRANSPARENT {
            ui.painter().rect_filled(r.shrink(1.0), 3.0, fill);
        }
        let c = r.center();
        let st = Stroke::new(
            1.3_f32,
            if !enabled {
                disabled_color(pal)
            } else {
                lerp_color(pal.text_weak, pal.text, step_hov)
            },
        );
        let dy = if up { 1.5 } else { -1.5 };
        ui.painter().add(egui::Shape::line(vec![
            c + Vec2::new(-3.0, dy), c + Vec2::new(0.0, -dy), c + Vec2::new(3.0, dy),
        ], st));
    }
    ui.painter().line_segment(
        [egui::pos2(a.left() + 2.0, a.bottom()), egui::pos2(a.right() - 2.0, a.bottom())],
        Stroke::new(1.0_f32, pal.card_border),
    );
    let changed = resp.changed();
    if elided {
        resp.on_hover_text(txt);
    }
    changed
}

/// 对话框分段式标签页：与功能区页签一致的凹陷轨道 + 抬升当前卡片与底部主题强调条。
pub fn dialog_tabs(ui: &mut egui::Ui, sel: &mut u8, tabs: &[&str]) {
    if tabs.is_empty() {
        return;
    }
    let pal = crate::theme::palette();
    let is_hc = pal.theme == crate::theme::AppTheme::HighContrast;
    // 当前页共用一个稳定的 Tab 焦点，方向键换页时焦点仍在页签条内。
    // 必须在分配任何容器或控件前计算，确保与调用方及键盘测试的 auto_id 一致。
    let active_id = ui.next_auto_id().with("active_dialog_tab");
    if ui.memory(|m| m.has_focus(active_id)) {
        ui.memory_mut(|m| m.set_focus_lock_filter(active_id, egui::EventFilter {
            horizontal_arrows: true,
            ..Default::default()
        }));
        let n = tabs.len();
        *sel = ui.input_mut(|i| {
            let idx = usize::from(*sel).min(n - 1);
            if i.consume_key(egui::Modifiers::NONE, egui::Key::Home) {
                0
            } else if i.consume_key(egui::Modifiers::NONE, egui::Key::End) {
                n - 1
            } else if i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowLeft) {
                (idx + n - 1) % n
            } else if i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowRight) {
                (idx + 1) % n
            } else {
                idx
            }
        }) as u8;
    }

    let avail_w = ui.available_width();
    let pad_outer = 3.0_f32;
    let gap = 3.0_f32;
    let tab_h = 28.0_f32;
    // 预留外框左右各 1pt 描边，避免 Frame 总宽超出 avail_w 撑宽弹窗。
    let inner_w = (avail_w - pad_outer * 2.0 - 2.0).max(120.0);
    let n = tabs.len();
    let total_gaps = gap * (n.saturating_sub(1) as f32);
    let budget = (inner_w - total_gaps - 1.0).max(0.0);

    // 统一按 Medium 字重预量宽度，切换当前页时各标签宽度保持零抖动。
    let mut text_ws = Vec::with_capacity(n);
    let mut galleys = Vec::with_capacity(n);
    for (i, t) in tabs.iter().enumerate() {
        let on = *sel as usize == i;
        let med_galley = ui.painter().layout_no_wrap(
            (*t).to_owned(),
            medium_in(ui.ctx(), T_BODY),
            Color32::PLACEHOLDER,
        );
        text_ws.push(med_galley.size().x.ceil());
        let galley = if on {
            med_galley
        } else {
            ui.painter().layout_no_wrap(
                (*t).to_owned(),
                FontId::proportional(T_BODY),
                Color32::PLACEHOLDER,
            )
        };
        galleys.push(galley);
    }

    let nat: Vec<f32> = text_ws.iter().map(|w| w + 18.0).collect();
    let sum_nat: f32 = nat.iter().sum();
    let sum_text: f32 = text_ws.iter().sum();
    let mut widths = Vec::with_capacity(n);
    if sum_nat <= budget {
        let extra = (budget - sum_nat) / n as f32;
        let mut used = 0.0_f32;
        for (i, &nw) in nat.iter().enumerate() {
            let w = if i + 1 == n {
                (budget - used).floor().max(text_ws[i] + 10.0)
            } else {
                (nw + extra).floor()
            };
            used += w;
            widths.push(w);
        }
    } else if sum_text + (n as f32) * 8.0 <= budget {
        let pad = ((budget - sum_text) / n as f32).floor().max(8.0);
        for &tw in &text_ws {
            widths.push((tw + pad).floor());
        }
    } else {
        for &nw in &nat {
            widths.push(nw.ceil());
        }
    }

    let mut clicked = None;
    let (sel_fill, sel_ink) = active_tab_colors(pal);
    egui::Frame::NONE
        .fill(pal.page_bg)
        .stroke(Stroke::new(1.0_f32, pal.card_border))
        .corner_radius(7.0)
        .inner_margin(egui::Margin::same(pad_outer as i8))
        .show(ui, |ui| {
            ui.set_width(inner_w);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(gap, gap);
                for (i, (t, galley)) in tabs.iter().zip(galleys.into_iter()).enumerate() {
                    let on = *sel as usize == i;
                    let w = widths[i];
                    let (id, rect) = ui.allocate_space(Vec2::new(w, tab_h));
                    let resp = if on {
                        ui.interact(rect, active_id, Sense::click())
                    } else {
                        ui.interact(rect, id, Sense::click() - Sense::focusable_noninteractive())
                    };
                    if resp.hovered() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    let pos = Align2::CENTER_CENTER
                        .anchor_size(rect.center(), galley.size())
                        .min;
                    let tab_hov = anim_hover(ui.ctx(), id.with(("dlgtab_hov", i)), !on && resp.hovered());
                    if on {
                        let border_col = if is_hc {
                            pal.page_bg
                        } else if pal.theme.is_dark() {
                            pal.accent_border()
                        } else {
                            pal.card_border
                        };
                        ui.painter().rect(
                            rect,
                            5.0,
                            sel_fill,
                            Stroke::new(1.0_f32, border_col),
                            egui::StrokeKind::Inside,
                        );
                        if !is_hc {
                            let bar_w = (galley.size().x * 0.72).clamp(16.0, (rect.width() - 12.0).max(12.0));
                            let bar = Rect::from_center_size(
                                egui::pos2(rect.center().x, rect.bottom() - 1.5),
                                Vec2::new(bar_w, 2.0),
                            );
                            ui.painter().rect_filled(bar, 1.0, pal.accent);
                        }
                        ui.painter().galley_with_override_text_color(pos, galley, sel_ink);
                    } else {
                        let bg = lerp_color(Color32::TRANSPARENT, pal.hover_on_page, tab_hov);
                        if bg != Color32::TRANSPARENT {
                            ui.painter().rect_filled(rect, 5.0, bg);
                        }
                        ui.painter().galley_with_override_text_color(
                            pos,
                            galley,
                            lerp_color(pal.text_weak, pal.text, tab_hov),
                        );
                    }
                    tab_focus_ring(ui, &resp, rect, 5.0, on);
                    a11y_role(&resp, t, egui::accesskit::Role::Tab, Some(on));
                    if resp.clicked() {
                        clicked = Some(i as u8);
                    }
                }
            });
        });

    if let Some(index) = clicked {
        *sel = index;
        ui.memory_mut(|m| m.request_focus(active_id));
        ui.ctx().request_repaint();
    }
    ui.add_space(4.0);
}

/// 左侧分类、右侧内容的设置类对话框骨架：绘制分类列并返回右侧内容区的 `Ui`，高度固定，
/// 切换分类时窗口不跳动。可用宽度不足时退回顶部页签。右侧滚动由调用方用一个 `ScrollArea` 管理，
/// 外层 `Dlg` 须设 `.scrollable(false)`，避免两条滚动条并排。
pub fn dialog_side_tabs(ui: &mut egui::Ui, sel: &mut u8, tabs: &[&str], height: f32) -> egui::Ui {
    const NAV_W: f32 = 132.0;
    const ROW_H: f32 = 32.0;
    const GAP: f32 = 14.0;
    if ui.available_width() < 560.0 || height < tabs.len() as f32 * (ROW_H + 2.0) {
        let top = ui.cursor().top();
        dialog_tabs(ui, sel, tabs);
        let left = (height - (ui.cursor().top() - top)).max(1.0);
        let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), left), Sense::hover());
        return ui.new_child(egui::UiBuilder::new().id_salt("dialog_side_body").max_rect(rect));
    }
    let pal = crate::theme::palette();
    let nav_id = ui.id().with("dialog_side_nav");
    // 与页签条一致：整列只占一个 Tab 焦点，上下键切换分类。
    if ui.memory(|m| m.has_focus(nav_id)) && !tabs.is_empty() {
        ui.memory_mut(|m| {
            m.set_focus_lock_filter(
                nav_id,
                egui::EventFilter { vertical_arrows: true, ..Default::default() },
            );
        });
        let n = tabs.len();
        let idx = usize::from(*sel).min(n - 1);
        *sel = ui.input_mut(|i| {
            if i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp) {
                (idx + n - 1) % n
            } else if i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown) {
                (idx + 1) % n
            } else if i.consume_key(egui::Modifiers::NONE, egui::Key::Home) {
                0
            } else if i.consume_key(egui::Modifiers::NONE, egui::Key::End) {
                n - 1
            } else {
                idx
            }
        }) as u8;
    }
    let (rect, _) =
        ui.allocate_exact_size(Vec2::new(ui.available_width(), height), Sense::hover());
    let mut clicked = None;
    for (i, label) in tabs.iter().enumerate() {
        let on = usize::from(*sel) == i;
        let row = Rect::from_min_size(
            rect.min + Vec2::new(0.0, i as f32 * (ROW_H + 2.0)),
            Vec2::new(NAV_W, ROW_H),
        );
        let resp = if on {
            ui.interact(row, nav_id, Sense::click())
        } else {
            ui.interact(row, nav_id.with(i), Sense::click() - Sense::focusable_noninteractive())
        };
        if resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        paint_dialog_row_bg(ui, row, &resp, on, pal);
        let font = if on { medium_in(ui.ctx(), T_BODY) } else { FontId::proportional(T_BODY) };
        let ink = if on && !pal.theme.is_dark() { pal.accent_hover } else { pal.text };
        ui.painter().with_clip_rect(row.shrink2(Vec2::new(2.0, 0.0))).text(
            egui::pos2(row.left() + 13.0, row.center().y),
            Align2::LEFT_CENTER,
            label,
            font,
            ink,
        );
        tab_focus_ring(ui, &resp, row, 5.0, on);
        a11y_role(&resp, label, egui::accesskit::Role::Tab, Some(on));
        if resp.clicked() {
            clicked = Some(i as u8);
        }
    }
    if let Some(i) = clicked {
        *sel = i;
        ui.memory_mut(|m| m.request_focus(nav_id));
        ui.ctx().request_repaint();
    }
    ui.painter().vline(
        rect.left() + NAV_W + GAP * 0.5,
        rect.y_range(),
        Stroke::new(1.0_f32, pal.card_border),
    );
    let body = Rect::from_min_max(rect.min + Vec2::new(NAV_W + GAP, 0.0), rect.max);
    ui.new_child(egui::UiBuilder::new().id_salt("dialog_side_body").max_rect(body))
}

/// 统一对话框分组卡片容器（Fluent 柔和次表面 + 1px 边框 + 6px 圆角）。
pub fn dialog_card_frame(pal: crate::theme::ThemePalette) -> egui::Frame {
    egui::Frame::NONE
        .fill(pal.surface_subtle())
        .stroke(Stroke::new(1.0_f32, pal.card_border))
        .corner_radius(6.0)
        .inner_margin(egui::Margin::symmetric(12, 10))
}

/// 统一对话框内嵌列表框容器（凹陷 `page_bg` 表面 + 1px 边框 + 6px 圆角）。
pub fn dialog_list_frame(pal: crate::theme::ThemePalette) -> egui::Frame {
    egui::Frame::NONE
        .fill(pal.page_bg)
        .stroke(Stroke::new(1.0_f32, pal.card_border))
        .corner_radius(6.0)
        .inner_margin(egui::Margin::same(4))
}

/// 统一对话框卡片小节标题（Medium 字重，单独绘制 galley 保持精确标签匹配）。
pub fn dialog_section_title(ui: &mut egui::Ui, title: &str) {
    let pal = crate::theme::palette();
    ui.label(
        RichText::new(title)
            .font(medium_in(ui.ctx(), T_BODY))
            .color(pal.text),
    );
}

/// 绘制 Fluent 风格选中项背景与左侧主题强调条。
pub fn paint_dialog_row_bg(
    ui: &egui::Ui,
    rect: Rect,
    resp: &Response,
    selected: bool,
    pal: crate::theme::ThemePalette,
) {
    let is_hc = pal.theme == crate::theme::AppTheme::HighContrast;
    let hov_t = anim_hover(ui.ctx(), resp.id.with("dlg_row_hov"), !selected && resp.hovered());
    if selected {
        let stroke_col = if is_hc { pal.accent } else { pal.accent_border() };
        ui.painter().rect(
            rect,
            5.0,
            pal.accent_tint,
            Stroke::new(1.0_f32, stroke_col),
            egui::StrokeKind::Inside,
        );
        let bar_h = (rect.height() - 10.0).clamp(10.0, 16.0);
        let bar = Rect::from_center_size(
            egui::pos2(rect.left() + 4.5, rect.center().y),
            Vec2::new(3.0, bar_h),
        );
        ui.painter().rect_filled(bar, 1.5, pal.accent);
    } else {
        let bg = lerp_color(Color32::TRANSPARENT, pal.hover_on_page, hov_t);
        if bg != Color32::TRANSPARENT {
            ui.painter().rect_filled(rect, 5.0, bg);
        }
    }
}

/// 单列导航/选项行：整行点击、柔绿高亮 + 左侧主题强调竖条 + Medium 字重。
pub fn dialog_nav_row(ui: &mut egui::Ui, width: f32, height: f32, selected: bool, label: &str) -> Response {
    let pal = crate::theme::palette();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width.max(40.0), height), Sense::click());
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    paint_dialog_row_bg(ui, rect, &resp, selected, pal);
    let font = if selected {
        medium_in(ui.ctx(), T_BODY)
    } else {
        FontId::proportional(T_BODY)
    };
    let ink = if selected && !pal.theme.is_dark() {
        pal.accent_hover
    } else {
        pal.text
    };
    let galley = ui.painter().layout_no_wrap(label.to_owned(), font, Color32::PLACEHOLDER);
    let text_pos = Align2::LEFT_CENTER
        .anchor_size(egui::pos2(rect.left() + 11.0, rect.center().y), galley.size())
        .min;
    ui.painter()
        .with_clip_rect(rect.shrink2(Vec2::new(2.0, 0.0)))
        .galley_with_override_text_color(text_pos, galley, ink);
    focus_ring(ui, &resp, rect, 5.0);
    a11y_name(&resp, label, ui.is_enabled(), Some(selected));
    resp
}

/// 可勾选的单列对话框行：与 `dialog_nav_row` 同高、同字号、同选中样式，左侧绘制统一的勾选标记
/// （`paint_tristate_check`），整行点击由调用方切换勾选。用于「定位条件」等可多选列表。
pub fn dialog_check_row(ui: &mut egui::Ui, width: f32, height: f32, checked: bool, label: &str) -> Response {
    let pal = crate::theme::palette();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width.max(40.0), height), Sense::click());
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    paint_dialog_row_bg(ui, rect, &resp, checked, pal);
    let box_rect = Rect::from_center_size(egui::pos2(rect.left() + 18.0, rect.center().y), Vec2::splat(13.0));
    paint_tristate_check(ui.painter(), box_rect, pal, checked, false);
    let font = if checked {
        medium_in(ui.ctx(), T_BODY)
    } else {
        FontId::proportional(T_BODY)
    };
    let ink = if checked && !pal.theme.is_dark() {
        pal.accent_hover
    } else {
        pal.text
    };
    let galley = ui.painter().layout_no_wrap(label.to_owned(), font, Color32::PLACEHOLDER);
    let text_pos = Align2::LEFT_CENTER
        .anchor_size(egui::pos2(rect.left() + 31.0, rect.center().y), galley.size())
        .min;
    ui.painter()
        .with_clip_rect(rect.shrink2(Vec2::new(2.0, 0.0)))
        .galley_with_override_text_color(text_pos, galley, ink);
    focus_ring(ui, &resp, rect, 5.0);
    a11y_name(&resp, label, ui.is_enabled(), Some(checked));
    resp
}

/// 全宽双栏可选项行：整行统一高亮与点击，左右独立绘制 galley（不重叠省略 + 溢出提示）。
#[allow(clippy::too_many_arguments)]
pub fn dialog_option_row(
    ui: &mut egui::Ui,
    height: f32,
    selected: bool,
    primary: &str,
    primary_col: Color32,
    primary_font: FontId,
    secondary: Option<(&str, Color32, bool)>,
) -> Response {
    let seg = secondary.map(|(txt, col, _)| [(txt, col)]);
    let mono = secondary.is_some_and(|(_, _, m)| m);
    dialog_option_row_segments(
        ui,
        height,
        selected,
        primary,
        primary_col,
        primary_font,
        seg.as_ref().map_or(&[], |s| s.as_slice()),
        mono,
    )
}

/// 全宽双栏可选项行（支持右侧多色分段预览，如涨跌双色百分比 `+12.34% / -12.34%`）。
#[allow(clippy::too_many_arguments)]
pub fn dialog_option_row_segments(
    ui: &mut egui::Ui,
    height: f32,
    selected: bool,
    primary: &str,
    primary_col: Color32,
    primary_font: FontId,
    secondary: &[(&str, Color32)],
    sec_mono: bool,
) -> Response {
    let pal = crate::theme::palette();
    let row_w = ui.available_width().max(60.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(row_w, height), Sense::click());
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    paint_dialog_row_bg(ui, rect, &resp, selected, pal);

    let p_galley = ui
        .painter()
        .layout_no_wrap(primary.to_owned(), primary_font, Color32::PLACEHOLDER);
    let p_w = p_galley.size().x;
    let p_pos = Align2::LEFT_CENTER
        .anchor_size(egui::pos2(rect.left() + 11.0, rect.center().y), p_galley.size())
        .min;
    let p_clip = Rect::from_min_max(
        rect.min,
        egui::pos2((rect.right() - 8.0).max(rect.left() + 12.0), rect.bottom()),
    );
    ui.painter()
        .with_clip_rect(p_clip)
        .galley_with_override_text_color(p_pos, p_galley, primary_col);

    let mut sec_elided = false;
    if !secondary.is_empty() {
        let sec_max_w = (rect.width() - 26.0 - p_w).max(0.0);
        if sec_max_w >= 16.0 && secondary.iter().any(|(t, _)| !t.is_empty()) {
            let sec_font = if sec_mono {
                FontId::monospace(T_SMALL)
            } else {
                FontId::proportional(T_SMALL)
            };
            let mut job = egui::text::LayoutJob::default();
            for &(seg_txt, seg_col) in secondary {
                if !seg_txt.is_empty() {
                    job.append(
                        seg_txt,
                        0.0,
                        egui::TextFormat {
                            font_id: sec_font.clone(),
                            color: seg_col,
                            ..Default::default()
                        },
                    );
                }
            }
            job.wrap = egui::text::TextWrapping::truncate_at_width(sec_max_w);
            let s_galley = ui.painter().layout_job(job);
            sec_elided = s_galley.elided;
            let s_pos = Align2::RIGHT_CENTER
                .anchor_size(egui::pos2(rect.right() - 8.0, rect.center().y), s_galley.size())
                .min;
            let s_clip = Rect::from_min_max(
                egui::pos2((rect.left() + 14.0 + p_w).min(rect.right() - 8.0), rect.top()),
                rect.max,
            );
            let fallback = secondary.first().map_or(pal.text_weak, |&(_, c)| c);
            ui.painter()
                .with_clip_rect(s_clip)
                .galley(s_pos, s_galley, fallback);
        }
    }

    focus_ring(ui, &resp, rect, 5.0);
    a11y_name(&resp, primary, ui.is_enabled(), Some(selected));
    if sec_elided && !secondary.is_empty() {
        let full: String = secondary.iter().map(|(s, _)| *s).collect();
        return resp.on_hover_text(full);
    }
    resp
}

/// Fluent 紧凑芯片/快捷胶囊按钮（替代裸 `small_button` / `selectable_label` / `radio`）。
pub fn dialog_chip(
    ui: &mut egui::Ui,
    active: bool,
    label: &str,
    mono: bool,
    height: f32,
    tip: &str,
) -> Response {
    chip(ui, Some(active), active, label, mono, height, tip, false)
}

/// 带矢量右箭头的快捷跳转芯片（替代 `→` 文字箭头）。
pub fn dialog_chip_chevron(
    ui: &mut egui::Ui,
    active: bool,
    label: &str,
    height: f32,
    tip: &str,
) -> Response {
    chip(ui, None, active, label, false, height, tip, true)
}

/// A single command in a wrapping row. It has no persistent selected state.
pub(crate) fn action_chip(ui: &mut egui::Ui, label: &str, accented: bool) -> Response {
    chip(ui, None, accented, label, false, 21.0, "", false)
}

#[allow(clippy::too_many_arguments)]
fn chip(
    ui: &mut egui::Ui,
    toggled: Option<bool>,
    active: bool,
    label: &str,
    mono: bool,
    height: f32,
    tip: &str,
    trailing_chevron: bool,
) -> Response {
    let pal = crate::theme::palette();
    let enabled = ui.is_enabled();
    let font = if mono {
        FontId::monospace(T_SMALL)
    } else if toggled.is_none() {
        if active { medium_in(ui.ctx(), T_SMALL) } else { FontId::proportional(T_SMALL) }
    } else if active {
        medium_in(ui.ctx(), T_BODY)
    } else {
        FontId::proportional(T_BODY)
    };
    let pad_x = if toggled.is_none() {
        if trailing_chevron { 8.0 } else { 6.0 }
    } else if mono {
        7.0
    } else if height <= 21.5 {
        6.5
    } else {
        9.0
    };
    let chevron_extra = if trailing_chevron { 10.0 } else { 0.0 };
    let max_width = (ui.max_rect().width() - pad_x * 2.0 - chevron_extra).max(16.0);
    let mut job = egui::text::LayoutJob::simple_singleline(label.to_owned(), font, Color32::PLACEHOLDER);
    job.wrap = egui::text::TextWrapping::truncate_at_width(max_width);
    let galley = ui.painter().layout_job(job);
    let elided = galley.elided;
    let w = (galley.size().x + pad_x * 2.0 + chevron_extra).max(if mono {
        26.0
    } else if height <= 21.5 {
        30.0
    } else {
        36.0
    });
    let (rect, resp) = ui.allocate_exact_size(
        Vec2::new(w, height),
        if enabled { Sense::click() } else { Sense::hover() },
    );
    if enabled && resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let hov_t = anim_hover(ui.ctx(), resp.id.with("dlg_chip_hov"), enabled && !active && resp.hovered());
    let bg = if !enabled {
        pal.surface_subtle()
    } else if active {
        pal.accent_tint
    } else if resp.is_pointer_button_down_on() {
        pal.pressed
    } else {
        lerp_color(pal.card_bg, pal.hover, hov_t)
    };
    let border = if !enabled {
        pal.card_border
    } else if active || resp.has_focus() {
        pal.accent
    } else {
        lerp_color(pal.card_border, pal.text_muted, hov_t)
    };
    ui.painter().rect(
        rect,
        4.0,
        bg,
        Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    );
    let ink = if !enabled {
        // egui::Ui::add_enabled_ui(false, ...) 会再乘 0.5 透明度；用更明亮的前景底色避免双重变暗至难以辨认
        match pal.theme.resolve() {
            crate::theme::AppTheme::Dark => pal.text,
            crate::theme::AppTheme::HighContrast => disabled_color(pal),
            _ => pal.text_weak,
        }
    } else if active {
        if pal.theme.is_dark() { pal.text } else { pal.accent }
    } else {
        pal.text
    };
    let text_center = if trailing_chevron {
        egui::pos2(rect.center().x - chevron_extra * 0.5, rect.center().y)
    } else {
        rect.center()
    };
    let pos = Align2::CENTER_CENTER
        .anchor_size(text_center, galley.size())
        .min;
    ui.painter().galley_with_override_text_color(pos, galley, ink);
    if trailing_chevron {
        let chevron_ink = if !enabled {
            ink
        } else {
            lerp_color(pal.text_weak, ink, if active { 1.0 } else { hov_t })
        };
        caret_right(
            ui,
            egui::pos2(rect.right() - pad_x - 2.0, rect.center().y),
            chevron_ink,
        );
    }
    focus_ring(ui, &resp, rect, 4.0);
    a11y_name(&resp, label, enabled, toggled);
    if !tip.is_empty() {
        resp.on_hover_text(tip)
    } else if elided {
        resp.on_hover_text(label)
    } else {
        resp
    }
}

/// 内联分段选择器（用于 2–5 个互斥枚举项：方向、页序、运算、布局、分隔模式等）。
pub fn dialog_segmented_pills<T: Copy + PartialEq>(
    ui: &mut egui::Ui,
    current: Option<T>,
    items: &[(T, &str)],
) -> Option<T> {
    let pal = crate::theme::palette();
    let is_hc = pal.theme == crate::theme::AppTheme::HighContrast;
    let mut picked = None;
    egui::Frame::NONE
        .fill(pal.page_bg)
        .stroke(Stroke::new(1.0_f32, pal.card_border))
        .corner_radius(f32::from(crate::tokens::surface::PILL_R))
        .inner_margin(egui::Margin::same(2))
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(2.0, 2.0);
                for &(val, label) in items {
                    let active = current == Some(val);
                    let font = if active {
                        medium_in(ui.ctx(), T_SMALL)
                    } else {
                        FontId::proportional(T_SMALL)
                    };
                    let galley = ui
                        .painter()
                        .layout_no_wrap(label.to_owned(), font, Color32::PLACEHOLDER);
                    let w = (galley.size().x + 16.0).max(40.0);
                    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 22.0), Sense::click());
                    if resp.hovered() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    let hov_t = anim_hover(ui.ctx(), resp.id.with("dlg_seg_hov"), !active && resp.hovered());
                    if active {
                        let (fill, ink) = if is_hc {
                            active_tab_colors(pal)
                        } else {
                            (pal.card_bg, if pal.theme.is_dark() { pal.text } else { pal.accent })
                        };
                        let border = if is_hc { pal.page_bg } else { pal.accent_border() };
                        ui.painter().rect(
                            rect,
                            4.0,
                            fill,
                            Stroke::new(1.0_f32, border),
                            egui::StrokeKind::Inside,
                        );
                        let pos = Align2::CENTER_CENTER.anchor_size(rect.center(), galley.size()).min;
                        ui.painter().galley_with_override_text_color(pos, galley, ink);
                    } else {
                        let bg = lerp_color(Color32::TRANSPARENT, pal.hover_on_page, hov_t);
                        if bg != Color32::TRANSPARENT {
                            ui.painter().rect_filled(rect, 4.0, bg);
                        }
                        let pos = Align2::CENTER_CENTER.anchor_size(rect.center(), galley.size()).min;
                        ui.painter().galley_with_override_text_color(
                            pos,
                            galley,
                            lerp_color(pal.text_weak, pal.text, hov_t),
                        );
                    }
                    focus_ring(ui, &resp, rect, 4.0);
                    a11y_name(&resp, label, ui.is_enabled(), Some(active));
                    if resp.clicked() {
                        picked = Some(val);
                    }
                }
            });
        });
    picked
}

/// 表单的一行：定宽字段名 + 内容
pub fn field(ui: &mut egui::Ui, label: &str, add: impl FnOnce(&mut egui::Ui)) {
    // 右对齐标签过长会向左挤出表单，例如“表头与行过滤”。沿用短标签的标准列宽。
    let min = if crate::i18n::is_en() { 84.0 } else { 64.0 };
    let galley = ui.painter().layout_no_wrap(
        label.to_owned(),
        FontId::proportional(12.0),
        crate::theme::palette().text_weak,
    );
    let label_w = (galley.size().x.ceil() + 2.0).max(min);
    field_with_label_width(ui, label, label_w, add);
}

pub fn field_with_label_width(
    ui: &mut egui::Ui, label: &str, label_w: f32, add: impl FnOnce(&mut egui::Ui),
) {
    ui.horizontal(|ui| {
        ui.allocate_ui_with_layout(
            egui::Vec2::new(label_w, 22.0),
            egui::Layout::right_to_left(egui::Align::Center),
            |ui| {
                ui.label(RichText::new(label).size(12.0).color(crate::theme::palette().text_weak));
            },
        );
        add(ui);
    });
}

/// 协同协作者高辨识度配色板（深色饱和度调优，确保全部 7 槽位白字名牌 WCAG AA >= 4.5:1）
pub fn peer_color(idx: u8) -> Color32 {
    match idx % 7 {
        0 => Color32::from_rgb(196, 56, 22),
        1 => Color32::from_rgb(11, 122, 112),
        2 => Color32::from_rgb(109, 40, 217),
        3 => Color32::from_rgb(2, 114, 174),
        4 => Color32::from_rgb(185, 18, 58),
        5 => Color32::from_rgb(17, 125, 58),
        _ => Color32::from_rgb(166, 72, 6),
    }
}

/// 统一键帽芯片（用于命令面板、关于/快捷键弹窗等，11pt 等宽字体 + 主题自适应边框与底色）。
pub fn paint_keycap(
    painter: &egui::Painter,
    rect: Rect,
    text: &str,
    pal: crate::theme::ThemePalette,
    selected: bool,
) {
    let is_hc = pal.theme == crate::theme::AppTheme::HighContrast;
    let bg = if selected {
        if is_hc {
            pal.page_bg
        } else if pal.theme.is_dark() {
            pal.hover_on_page
        } else {
            pal.card_bg
        }
    } else {
        pal.surface_subtle()
    };
    let border = if selected {
        pal.accent_border()
    } else {
        pal.card_border
    };
    let ink = if selected {
        if is_hc || !pal.theme.is_dark() { pal.accent } else { pal.text }
    } else {
        pal.text_weak
    };
    let corner_r = f32::from(crate::tokens::surface::CONTROL_R);
    painter.rect(
        rect,
        corner_r,
        bg,
        Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    );
    if !is_hc && rect.width() > 8.0 && rect.height() > 6.0 {
        let ppp = painter.pixels_per_point().max(1.0);
        let px = 1.0 / ppp;
        let inset = (corner_r * 0.65).max(2.0);
        let top_hi = if pal.theme.is_dark() {
            Color32::from_white_alpha(18)
        } else {
            Color32::from_white_alpha(140)
        };
        let bot_lip = if pal.theme.is_dark() {
            Color32::from_black_alpha(72)
        } else {
            lerp_color(border, Color32::BLACK, 0.16)
        };
        painter.hline(
            (rect.left() + inset)..=(rect.right() - inset),
            rect.top() + px * 1.5,
            Stroke::new(px, top_hi),
        );
        painter.hline(
            (rect.left() + inset)..=(rect.right() - inset),
            rect.bottom() - px * 1.5,
            Stroke::new(px, bot_lip),
        );
    }
    painter.text(
        rect.center(),
        Align2::CENTER_CENTER,
        text,
        FontId::monospace(11.0),
        ink,
    );
}

/// 统一颜色色块选择器（Color32 版本）：圆角色块按钮 + 主题化 `popup_frame` 拾色浮层。
/// 替代裸 `egui::Ui::color_edit_button_srgb` / `color_edit_button_srgba`。
pub fn color_swatch_picker_color32(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash,
    color: &mut Color32,
    allow_alpha: bool,
    tip: &str,
) -> bool {
    color_swatch_picker_with_popup(ui, id_salt, color, allow_alpha, tip).0
}

/// A palette containing the swatch needs the child popup bounds for outside-click handling.
pub(crate) fn color_swatch_picker_with_popup(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash,
    color: &mut Color32,
    allow_alpha: bool,
    tip: &str,
) -> (bool, Option<Rect>) {
    let mut popup_rect = None;
    let pal = crate::theme::palette();
    let is_hc = pal.theme == crate::theme::AppTheme::HighContrast;
    let popup_id = ui.make_persistent_id(("ui_kit_color_swatch_picker", id_salt));
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(28.0, 22.0), Sense::click());
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let open = ui.memory(|m| m.is_popup_open(popup_id));
    let hov_t = anim_hover(ui.ctx(), resp.id.with("csw_hov"), !open && resp.hovered());
    let border = if open || resp.has_focus() {
        pal.accent
    } else if is_hc {
        pal.card_border
    } else {
        lerp_color(pal.card_border, pal.text_weak, hov_t)
    };
    let r = f32::from(crate::tokens::surface::CONTROL_R);
    ui.painter().rect(
        rect,
        r,
        pal.card_bg,
        Stroke::new(if is_hc { 1.5_f32 } else { 1.0_f32 }, border),
        egui::StrokeKind::Inside,
    );
    let inner = rect.shrink(3.0);
    let c32 = *color;
    let inner_stroke = if crate::theme::contrast_ratio(
        Color32::from_rgb(c32.r(), c32.g(), c32.b()),
        pal.card_bg,
    ) < 1.35
    {
        Stroke::new(1.0_f32, pal.card_border)
    } else {
        Stroke::NONE
    };
    ui.painter().rect(
        inner,
        (r - 2.0).max(2.0),
        c32,
        inner_stroke,
        egui::StrokeKind::Inside,
    );
    focus_ring(ui, &resp, rect, r);
    let a11y_label = if tip.is_empty() {
        crate::i18n::pick("选择颜色", "Pick color")
    } else {
        tip
    };
    a11y_name(&resp, a11y_label, ui.is_enabled(), Some(open));
    if resp.clicked() {
        ui.memory_mut(|m| m.toggle_popup(popup_id));
    }
    if !tip.is_empty() {
        resp.clone().on_hover_text(tip);
    }
    let mut changed = false;
    if ui.memory(|m| m.is_popup_open(popup_id)) {
        let screen = ui.ctx().screen_rect();
        let pop_w = 248.0_f32;
        let pop_h = 250.0_f32;
        let px = rect
            .left()
            .clamp(screen.left() + 8.0, (screen.right() - pop_w - 8.0).max(screen.left() + 8.0));
        let py = if rect.bottom() + 4.0 + pop_h <= screen.bottom() - 8.0 {
            rect.bottom() + 4.0
        } else {
            (rect.top() - pop_h - 4.0).max(screen.top() + 8.0)
        };
        let area_resp = egui::Area::new(popup_id.with("area"))
            .order(egui::Order::Tooltip)
            .fixed_pos(egui::pos2(px, py))
            .show(ui.ctx(), |ui| {
                popup_frame(ui.style())
                    .inner_margin(egui::Margin::same(10))
                    .show(ui, |ui| {
                        ui.set_width(pop_w - 20.0);
                        let alpha = if allow_alpha {
                            egui::color_picker::Alpha::OnlyBlend
                        } else {
                            egui::color_picker::Alpha::Opaque
                        };
                        if egui::color_picker::color_picker_color32(ui, color, alpha) {
                            changed = true;
                        }
                    });
            });
        popup_rect = Some(area_resp.response.rect);
        let esc = ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
        let clicked_outside = ui.input(|i| i.pointer.any_pressed())
            && ui.input(|i| {
                i.pointer
                    .interact_pos()
                    .is_some_and(|p| !rect.contains(p) && !area_resp.response.rect.contains(p))
            });
        if esc || clicked_outside {
            ui.memory_mut(|m| m.close_popup());
        }
    }
    (changed, popup_rect)
}

/// 统一 RGB 颜色色块选择器：圆角色块按钮 + 主题化 `popup_frame` 拾色浮层。
pub fn color_swatch_picker(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash,
    rgb: &mut [u8; 3],
    tip: &str,
) -> bool {
    let mut c32 = Color32::from_rgb(rgb[0], rgb[1], rgb[2]);
    let changed = color_swatch_picker_color32(ui, id_salt, &mut c32, false, tip);
    if changed {
        *rgb = [c32.r(), c32.g(), c32.b()];
    }
    changed
}

/// 统一内嵌式 RGB 自由拾色面板（HSV 色相条 + 饱和度/明度方阵 + RGB/Hex 输入），
/// 供浮层内展开使用，避免二次嵌套 `Area` 弹窗触发外层点击收起冲突。
pub fn inline_color_picker_rgb(ui: &mut egui::Ui, rgb: &mut [u8; 3]) -> bool {
    let mut c32 = Color32::from_rgb(rgb[0], rgb[1], rgb[2]);
    let changed = egui::color_picker::color_picker_color32(
        ui,
        &mut c32,
        egui::color_picker::Alpha::Opaque,
    );
    if changed {
        *rgb = [c32.r(), c32.g(), c32.b()];
    }
    changed
}

/// 纯矢量绘制清晰小挂锁图标（杜绝内嵌字体子集缺失 U+1F512 导致方框乱码）
pub fn draw_padlock(painter: &egui::Painter, rect: Rect, col: Color32) {
    let s = rect.width().min(rect.height());
    if s < 6.0 {
        return;
    }
    let cx = rect.center().x;
    let top = rect.center().y - s * 0.44;
    let body = Rect::from_center_size(
        egui::pos2(cx, top + s * 0.62),
        Vec2::new(s * 0.72, s * 0.50),
    );
    let sw = (s * 0.12).max(1.15);
    // 锁梁半圆弧 + 双竖腿
    let r_shackle = s * 0.21;
    let shackle_cy = body.top() - s * 0.12;
    painter.line_segment(
        [
            egui::pos2(cx - r_shackle, body.top() + 0.5),
            egui::pos2(cx - r_shackle, shackle_cy),
        ],
        Stroke::new(sw, col),
    );
    painter.line_segment(
        [
            egui::pos2(cx + r_shackle, body.top() + 0.5),
            egui::pos2(cx + r_shackle, shackle_cy),
        ],
        Stroke::new(sw, col),
    );
    let segs = 8;
    for k in 0..segs {
        let a0 = std::f32::consts::PI * (1.0 + k as f32 / segs as f32);
        let a1 = std::f32::consts::PI * (1.0 + (k + 1) as f32 / segs as f32);
        painter.line_segment(
            [
                egui::pos2(cx + r_shackle * a0.cos(), shackle_cy + r_shackle * a0.sin()),
                egui::pos2(cx + r_shackle * a1.cos(), shackle_cy + r_shackle * a1.sin()),
            ],
            Stroke::new(sw, col),
        );
    }
    // 锁体圆角实心块（或描边）
    painter.rect(
        body,
        (s * 0.12).max(1.5),
        col.gamma_multiply(0.22),
        Stroke::new(sw, col),
        egui::StrokeKind::Inside,
    );
    painter.circle_filled(body.center(), (s * 0.08).max(0.9), col);
}

// ---------------------------------------------------------------------------
// 统一右侧边栏容器（内置防子控件撑宽回弹锁 + 统一外框与边距）
// ---------------------------------------------------------------------------

/// 右侧可调宽侧边栏标准容器：
/// - 统一 `.resizable(true)` / `.show_separator_line(false)` / `.width_range(...)`；
/// - 严格锁定外层与内层最大宽度不超过当前拖拽宽度，杜绝子控件反推导致拖窄时自动回弹变宽；
/// - 支持默认「圆角悬浮卡片」与「贴边全高面板」（`.flush(...)`）两种视觉预设。
pub struct SidePanelCard {
    id: egui::Id,
    side: egui::panel::Side,
    default_width: f32,
    width_range: std::ops::RangeInclusive<f32>,
    framed_card: bool,
    flush_border: bool,
    inner_margin: egui::Margin,
    fill_override: Option<Color32>,
    lock_height: bool,
}

pub fn side_panel_card(
    id: impl std::hash::Hash,
    default_width: f32,
    width_range: std::ops::RangeInclusive<f32>,
) -> SidePanelCard {
    SidePanelCard {
        id: egui::Id::new(id),
        side: egui::panel::Side::Right,
        default_width,
        width_range,
        framed_card: true,
        flush_border: false,
        inner_margin: egui::Margin::same(10),
        fill_override: None,
        lock_height: false,
    }
}

/// 左侧悬浮卡片侧边栏（与右侧 `side_panel_card` 同构：带防撑宽回弹锁、圆角外框与画布留白）。
pub fn left_side_panel_card(
    id: impl std::hash::Hash,
    default_width: f32,
    width_range: std::ops::RangeInclusive<f32>,
) -> SidePanelCard {
    SidePanelCard {
        side: egui::panel::Side::Left,
        inner_margin: egui::Margin::ZERO,
        lock_height: true,
        ..side_panel_card(id, default_width, width_range)
    }
}

/// 主题感知弥散阴影底层构造器（高对比主题或透明度归零时自动关闭，按比例缩放阴影透明度以同步淡入淡出）。
pub fn surface_shadow(
    pal: crate::theme::ThemePalette,
    blur: u8,
    y_offset: i8,
    alpha_scale: f32,
) -> egui::epaint::Shadow {
    if pal.theme == crate::theme::AppTheme::HighContrast || !alpha_scale.is_finite() || alpha_scale <= 0.001 {
        return egui::epaint::Shadow::NONE;
    }
    let base = pal.shadow_color();
    let scaled = if (alpha_scale - 1.0).abs() <= 0.001 {
        base
    } else {
        base.gamma_multiply(alpha_scale.clamp(0.0, 1.0))
    };
    if scaled.a() == 0 {
        return egui::epaint::Shadow::NONE;
    }
    egui::epaint::Shadow {
        offset: [0, y_offset],
        blur,
        spread: 0,
        color: scaled,
    }
}

/// 主题感知柔和卡片阴影（高对比主题自动关闭）。
pub fn card_shadow(
    pal: crate::theme::ThemePalette,
    blur: u8,
    y_offset: i8,
) -> egui::epaint::Shadow {
    surface_shadow(pal, blur, y_offset, 1.0)
}

/// 标准悬浮卡片/侧边栏柔和弥散阴影（统一读取 `tokens::elevation::CARD`）。
#[allow(dead_code)]
pub fn card_shadow_elevated(pal: crate::theme::ThemePalette) -> egui::epaint::Shadow {
    let (blur, y) = crate::tokens::elevation::CARD;
    card_shadow(pal, blur, y)
}

/// 下拉菜单与浮层气泡弥散阴影（统一读取 `tokens::elevation::POPUP`）。
pub fn popup_shadow(pal: crate::theme::ThemePalette) -> egui::epaint::Shadow {
    if pal.theme == crate::theme::AppTheme::HighContrast {
        return egui::epaint::Shadow::NONE;
    }
    let (blur, y) = crate::tokens::elevation::POPUP;
    let alpha = if pal.theme.is_dark() { 80 } else { 26 };
    egui::epaint::Shadow {
        offset: [0, y],
        blur,
        spread: 0,
        color: Color32::from_black_alpha(alpha),
    }
}

/// 模态与非模态对话框弥散阴影（支持淡入透明缩放，高对比自动关闭）。
pub fn dialog_shadow_scaled(pal: crate::theme::ThemePalette, alpha_scale: f32) -> egui::epaint::Shadow {
    if pal.theme == crate::theme::AppTheme::HighContrast || !alpha_scale.is_finite() || alpha_scale <= 0.001 {
        return egui::epaint::Shadow::NONE;
    }
    let (blur, y) = crate::tokens::elevation::DIALOG;
    let base_alpha = if pal.theme.is_dark() { 76.0 } else { 32.0 };
    let alpha = (base_alpha * alpha_scale.clamp(0.0, 1.0)).round().clamp(0.0, 255.0) as u8;
    if alpha == 0 {
        return egui::epaint::Shadow::NONE;
    }
    egui::epaint::Shadow {
        offset: [0, y],
        blur,
        spread: 0,
        color: Color32::from_black_alpha(alpha),
    }
}

/// 对话框默认满不透明弥散阴影。
#[allow(dead_code)]
pub fn dialog_shadow(pal: crate::theme::ThemePalette) -> egui::epaint::Shadow {
    dialog_shadow_scaled(pal, 1.0)
}

/// 悬浮通知胶囊弥散阴影（支持 cubic-out 淡入/淡出同步缩放，高对比自动关闭）。
pub fn toast_shadow(pal: crate::theme::ThemePalette, alpha_scale: f32) -> egui::epaint::Shadow {
    if pal.theme == crate::theme::AppTheme::HighContrast || !alpha_scale.is_finite() || alpha_scale <= 0.001 {
        return egui::epaint::Shadow::NONE;
    }
    let (blur, y) = crate::tokens::elevation::TOAST;
    let base_alpha = if pal.theme.is_dark() { 72.0 } else { 24.0 };
    let alpha = (base_alpha * alpha_scale.clamp(0.0, 1.0)).round().clamp(0.0, 255.0) as u8;
    if alpha == 0 {
        return egui::epaint::Shadow::NONE;
    }
    egui::epaint::Shadow {
        offset: [0, y],
        blur,
        spread: 0,
        color: Color32::from_black_alpha(alpha),
    }
}

/// 悬浮通知气泡语义等级（供 `draw_floating_toast` 使用）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToastLevel {
    Info,
    Success,
    Warn,
    Error,
}

fn feedback_icon(
    painter: &egui::Painter, icon_c: egui::Pos2, level: ToastLevel, accent: Color32, tick: Color32,
) {
    match level {
        ToastLevel::Success => {
            painter.circle_filled(icon_c, 6.0, accent);
            paint_check(painter, icon_c, 6.5, tick);
        }
        ToastLevel::Info => {
            painter.circle_stroke(icon_c, 5.5, Stroke::new(1.3_f32, accent));
            painter.circle_filled(icon_c - Vec2::new(0.0, 2.2), 0.9, accent);
            painter.line_segment(
                [icon_c + Vec2::new(0.0, -0.3), icon_c + Vec2::new(0.0, 2.8)],
                Stroke::new(1.35_f32, accent),
            );
        }
        ToastLevel::Warn => {
            let st = Stroke::new(1.3_f32, accent);
            let top_p = icon_c + Vec2::new(0.0, -5.2);
            let bl = icon_c + Vec2::new(-5.4, 4.4);
            let br = icon_c + Vec2::new(5.4, 4.4);
            painter.add(egui::Shape::line(vec![top_p, br, bl, top_p], st));
            painter.line_segment(
                [icon_c + Vec2::new(0.0, -2.0), icon_c + Vec2::new(0.0, 1.1)],
                st,
            );
            painter.circle_filled(icon_c + Vec2::new(0.0, 2.9), 0.85, accent);
        }
        ToastLevel::Error => {
            painter.circle_stroke(icon_c, 5.5, Stroke::new(1.3_f32, accent));
            let st = Stroke::new(1.3_f32, accent);
            painter.line_segment(
                [icon_c + Vec2::new(-2.2, -2.2), icon_c + Vec2::new(2.2, 2.2)],
                st,
            );
            painter.line_segment(
                [icon_c + Vec2::new(2.2, -2.2), icon_c + Vec2::new(-2.2, 2.2)],
                st,
            );
        }
    }
}

/// 悬浮胶囊通知组件：语义边框 + 弥散阴影 + cubic-out 淡入/上滑与退场动画（高对比度与 `SC_SHOT` 下零动画瞬达）。
///
/// 返回 `true` 表示当前仍处于可见期；超过 `duration` 或消息为空时返回 `false` 供调用方清理状态。
#[allow(dead_code)]
pub fn draw_floating_toast(
    ctx: &egui::Context,
    id: egui::Id,
    message: &str,
    level: ToastLevel,
    elapsed: f32,
    duration: f32,
) -> bool {
    draw_floating_toast_with_action(ctx, id, message, level, elapsed, duration, None).0
}

const TOAST_ACTION_RECT: &str = "ui_kit_toast_action_rect";

pub(crate) fn clear_toast_action_hit(ctx: &egui::Context) {
    ctx.data_mut(|d| d.remove_temp::<Option<Rect>>(egui::Id::new(TOAST_ACTION_RECT)));
}

/// 带可选操作按钮的悬浮通知，返回（是否仍可见，按钮是否被点击）。长文案最多折三行。
pub(crate) fn draw_floating_toast_with_action(
    ctx: &egui::Context,
    id: egui::Id,
    message: &str,
    level: ToastLevel,
    elapsed: f32,
    duration: f32,
    action: Option<&str>,
) -> (bool, bool) {
    let hit_id = egui::Id::new(TOAST_ACTION_RECT);
    ctx.data_mut(|d| d.insert_temp::<Option<Rect>>(hit_id, None));
    let msg = message.trim();
    if msg.is_empty() || !elapsed.is_finite() || !duration.is_finite() || duration <= 0.0 || elapsed < 0.0 || elapsed >= duration {
        return (false, false);
    }
    let pal = crate::theme::palette();
    let is_hc = pal.theme == crate::theme::AppTheme::HighContrast;
    let instant = motion_duration(1.0) <= 0.0;
    let enter_secs = 0.16_f32.min(duration * 0.25);
    let exit_secs = 0.24_f32.min(duration * 0.30);

    let (alpha, slide_y, animating) = if instant {
        (1.0_f32, 0.0_f32, false)
    } else if enter_secs > 0.0 && elapsed < enter_secs {
        let p = egui::emath::easing::cubic_out((elapsed / enter_secs).clamp(0.0, 1.0));
        (p, (1.0 - p) * 10.0, true)
    } else if exit_secs > 0.0 && elapsed > duration - exit_secs {
        let rem = ((duration - elapsed) / exit_secs).clamp(0.0, 1.0);
        let p = egui::emath::easing::cubic_out(rem);
        (p, (1.0 - p) * 6.0, true)
    } else {
        (1.0_f32, 0.0_f32, false)
    };

    if animating {
        ctx.request_repaint();
    } else if !crate::debug_flags::shot() {
        let wake = if instant {
            (duration - elapsed).max(0.016)
        } else {
            (duration - exit_secs - elapsed).max(0.016)
        };
        ctx.request_repaint_after(std::time::Duration::from_secs_f32(wake));
    }

    let (base_bg, base_border, base_accent) = match level {
        ToastLevel::Info => (pal.dialog_bg, pal.info_border(), pal.info_fg),
        ToastLevel::Success => (pal.dialog_bg, pal.accent_border(), pal.accent),
        ToastLevel::Warn => (
            if is_hc { pal.dialog_bg } else { pal.warn_bg },
            pal.warn_border(),
            pal.warn_fg,
        ),
        ToastLevel::Error => (
            if is_hc { pal.dialog_bg } else { pal.err_bg },
            pal.err_border(),
            pal.err_fg,
        ),
    };
    let bg = lerp_color(Color32::TRANSPARENT, base_bg, alpha);
    let border = lerp_color(Color32::TRANSPARENT, base_border, alpha);
    let accent = lerp_color(Color32::TRANSPARENT, base_accent, alpha);
    let text_col = lerp_color(Color32::TRANSPARENT, pal.text, alpha);

    let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Tooltip, id));
    let screen = ctx.screen_rect();
    let max_pill_w = (screen.width() - 32.0).clamp(160.0, 520.0);
    let icon_w = 14.0_f32;
    let icon_gap = 7.0_f32;
    let pad_l = 12.0_f32;
    let pad_r = 14.0_f32;
    let action_w = action.map_or(0.0, |label| {
        painter
            .layout_no_wrap(label.to_owned(), medium_in(ctx, T_BODY), text_col)
            .size()
            .x
            + 24.0
    });
    let action_space = if action.is_some() { action_w + 10.0 } else { 0.0 };
    let max_text_w = (max_pill_w - pad_l - icon_w - icon_gap - pad_r - action_space).max(60.0);

    let mut job = egui::text::LayoutJob::simple_singleline(
        msg.to_owned(),
        medium_in(ctx, T_BODY),
        text_col,
    );
    job.wrap = egui::text::TextWrapping {
        max_width: max_text_w,
        max_rows: 3,
        break_anywhere: false,
        ..Default::default()
    };
    let galley = painter.layout_job(job);

    let pill_w = (pad_l + icon_w + icon_gap + galley.size().x + pad_r + action_space)
        .clamp(112.0, max_pill_w);
    let pill_h = (galley.size().y + 14.0).max(if action.is_some() { 38.0 } else { 32.0 });
    let corner_r = (pill_h * 0.5).min(crate::tokens::surface::TOAST_R as f32);
    let base_bottom = (screen.bottom() - 62.0).max(screen.top() + pill_h + 8.0);
    let cx = screen.center().x;
    let top = (base_bottom - pill_h + slide_y).clamp(
        screen.top() + 8.0,
        (screen.bottom() - pill_h - 4.0).max(screen.top() + 8.0),
    );
    let left = (cx - pill_w * 0.5).clamp(
        screen.left() + 8.0,
        (screen.right() - pill_w - 8.0).max(screen.left() + 8.0),
    );
    let rect = Rect::from_min_size(egui::pos2(left, top), Vec2::new(pill_w, pill_h));

    let shadow = toast_shadow(pal, alpha);
    if shadow != egui::epaint::Shadow::NONE {
        painter.add(shadow.as_shape(rect, corner_r));
    }
    painter.rect_filled(rect, corner_r, bg);
    painter.rect_stroke(
        rect,
        corner_r,
        Stroke::new(if is_hc { crate::tokens::stroke::FOCUS } else { 1.0_f32 }, border),
        egui::StrokeKind::Inside,
    );
    paint_dark_top_specular(&painter, rect, corner_r, pal, alpha);

    let icon_c = egui::pos2(rect.left() + pad_l + icon_w * 0.5, rect.center().y);
    let tick = lerp_color(Color32::TRANSPARENT, pal.on_accent(), alpha);
    feedback_icon(&painter, icon_c, level, accent, tick);

    let text_pos = Align2::LEFT_CENTER
        .anchor_size(
            egui::pos2(rect.left() + pad_l + icon_w + icon_gap, rect.center().y),
            galley.size(),
        )
        .min;
    painter.galley(text_pos, galley, text_col);
    let clicked = action.is_some_and(|label| {
        let button = Rect::from_center_size(
            egui::pos2(rect.right() - 10.0 - action_w * 0.5, rect.center().y),
            Vec2::new(action_w, 26.0),
        );
        // 与通知底板同属一个图层，按钮画在底板之上。
        egui::Area::new(id)
            .order(egui::Order::Tooltip)
            .fixed_pos(button.min)
            .fade_in(false)
            .show(ctx, |ui| {
                ui.multiply_opacity(alpha);
                compact_button_sized(ui, label, button.size()).clicked()
            })
            .inner
    });
    if action.is_some() {
        ctx.data_mut(|d| d.insert_temp(hit_id, Some(rect)));
    }
    (true, clicked)
}

thread_local! {
    static IN_STACKED_SIDEBAR: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

struct StackedSidebarGuard(bool);
impl Drop for StackedSidebarGuard {
    fn drop(&mut self) {
        IN_STACKED_SIDEBAR.with(|c| c.set(self.0));
    }
}

/// 悬浮卡片侧边栏通用 42px 顶部卡片帽（纯白顶帽 + 圆角图标徽章 + 标题 + 可选计数胶囊 + 右侧动作区）。
/// 窄屏与 AI 助手共享堆叠切换栏时自动收紧为 34px 平顶次级工具条，消除 75px 双标题堆叠感。
#[allow(clippy::too_many_arguments)]
pub fn side_panel_header(
    ui: &mut egui::Ui,
    icon: crate::ui_icons::Icon,
    badge_bg: Color32,
    badge_border: Color32,
    badge_fg: Color32,
    title: &str,
    pill_badge: Option<(&str, Color32, Color32, Color32)>,
    add_right: impl FnOnce(&mut egui::Ui),
) -> Rect {
    let pal = crate::theme::palette();
    let stacked = IN_STACKED_SIDEBAR.with(|c| c.get());
    let w = ui.available_width().max(80.0);
    let hdr_h = if stacked { 34.0 } else { 42.0 };
    let (hdr_rect, _) = ui.allocate_exact_size(Vec2::new(w, hdr_h), Sense::hover());
    let top_r = if stacked { 0 } else { CARD_R.saturating_sub(1) };
    ui.painter().rect_filled(
        hdr_rect,
        egui::CornerRadius {
            nw: top_r,
            ne: top_r,
            sw: 0,
            se: 0,
        },
        pal.card_bg,
    );
    ui.painter().line_segment(
        [
            egui::pos2(hdr_rect.left(), hdr_rect.bottom()),
            egui::pos2(hdr_rect.right(), hdr_rect.bottom()),
        ],
        Stroke::new(1.0_f32, pal.chrome_separator()),
    );
    let hdr_inner = hdr_rect.shrink2(Vec2::new(12.0, if stacked { 4.0 } else { 6.0 }));
    let mut right_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(hdr_inner)
            .layout(egui::Layout::right_to_left(egui::Align::Center)),
    );
    right_ui.spacing_mut().item_spacing.x = 4.0;
    add_right(&mut right_ui);
    let right_used = right_ui.min_rect().width();
    let left_limit = if right_used > 0.5 {
        (right_ui.min_rect().left() - 6.0).max(hdr_inner.left() + 48.0)
    } else {
        hdr_inner.right()
    };
    let left_rect = Rect::from_min_max(hdr_inner.min, egui::pos2(left_limit, hdr_inner.bottom()));
    let mut hdr_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(left_rect)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    hdr_ui.spacing_mut().item_spacing.x = 7.0;

    let badge_sz = if stacked { 22.0 } else { 26.0 };
    let (badge_r, _) = hdr_ui.allocate_exact_size(Vec2::splat(badge_sz), Sense::hover());
    hdr_ui.painter().rect(
        badge_r,
        f32::from(crate::tokens::surface::PILL_R),
        badge_bg,
        Stroke::new(1.0_f32, badge_border),
        egui::StrokeKind::Inside,
    );
    crate::ui_icons::draw_excel(
        hdr_ui.painter(),
        badge_r.shrink(if stacked { 4.5 } else { 5.5 }),
        icon,
        badge_fg,
        true,
    );

    let badge = pill_badge.map(|(label, bg, border, fg)| {
        StatusBadge::new(&hdr_ui, label, bg, border, fg, false)
    });
    let pill_w = badge.as_ref().map_or(0.0, StatusBadge::width);
    let show_pill = badge.is_some() && hdr_ui.available_width() > pill_w + 56.0;
    let max_title_w = (hdr_ui.available_width() - if show_pill { pill_w + 7.0 } else { 0.0 }).max(32.0);
    let title_font = medium_in(ui.ctx(), if stacked { 13.0 } else { 14.0 });
    let mut job = egui::text::LayoutJob::simple_singleline(title.to_owned(), title_font, pal.text);
    job.wrap = egui::text::TextWrapping::truncate_at_width(max_title_w);
    let title_g = hdr_ui.painter().layout_job(job);
    let title_elided = title_g.elided;
    let title_w = title_g.size().x.min(max_title_w);
    let (tr, tresp) = hdr_ui.allocate_exact_size(Vec2::new(title_w, 24.0), Sense::hover());
    let tpos = Align2::LEFT_CENTER
        .anchor_size(egui::pos2(tr.left(), tr.center().y), title_g.size())
        .min;
    hdr_ui
        .painter_at(tr.intersect(hdr_ui.clip_rect()))
        .galley(tpos, title_g, pal.text);
    if title_elided {
        tresp.on_hover_text(title);
    }

    if let Some(badge) = badge.filter(|_| show_pill) {
        badge.show(&mut hdr_ui);
    }
    hdr_rect
}

/// Make the header and body occupy disjoint hit regions, even during a panel resize.
pub(crate) fn side_panel_body(ui: &mut egui::Ui, panel: Rect, header: Rect) -> Option<egui::Ui> {
    let bounds = Rect::from_min_max(egui::pos2(panel.left(), header.bottom() + 1.0), panel.max);
    if bounds.width() <= 20.0 || bounds.height() <= 20.0 {
        return None;
    }
    let mut body = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(bounds)
            .layout(egui::Layout::top_down(egui::Align::Min)),
    );
    body.set_clip_rect(bounds.intersect(ui.clip_rect()));
    Some(body)
}

impl SidePanelCard {
    /// Header and scrollable body manage their own padding.
    pub(crate) fn with_header(self) -> Self {
        self.inner_margin(egui::Margin::ZERO)
            .fill(crate::theme::palette().surface_subtle())
            .lock_height(true)
    }

    /// 切换为贴边全高样式（不包裹外层 `page_bg` 留白与圆角卡片，如紧凑工具栏）。
    #[allow(dead_code)]
    pub fn flush(mut self, inner_margin: egui::Margin) -> Self {
        self.framed_card = false;
        self.inner_margin = inner_margin;
        self
    }

    /// 贴边模式下是否绘制 1px 描边。
    #[allow(dead_code)]
    pub fn flush_border(mut self, v: bool) -> Self {
        self.flush_border = v;
        self
    }

    /// 卡片模式下自定义内边距（默认 `Margin::same(10)`）。
    pub fn inner_margin(mut self, margin: egui::Margin) -> Self {
        self.inner_margin = margin;
        self
    }

    /// 覆写背景填充色（默认使用 `palette().card_bg`）。
    pub fn fill(mut self, color: Color32) -> Self {
        self.fill_override = Some(color);
        self
    }

    /// 同时锁定最小/最大高度等于当前侧边栏高度（适合内部自行管理滚动区的全高面板）。
    pub fn lock_height(mut self, v: bool) -> Self {
        self.lock_height = v;
        self
    }

    /// 显示侧边栏并把 `(ui, locked_inner_width)` 传入内容闭包。
    pub fn show<R>(
        self,
        ctx: &egui::Context,
        add: impl FnOnce(&mut egui::Ui, f32) -> R,
    ) -> egui::InnerResponse<R> {
        let layout = workspace_panels::current(ctx);
        let side = if layout.shared() { egui::panel::Side::Right } else { self.side };
        ctx.data_mut(|d| d.insert_temp(side_panel_mark(), true));
        let pal = crate::theme::palette();
        let bg = self.fill_override.unwrap_or(pal.card_bg);
        let min_inner = (*self.width_range.start() - 40.0).max(120.0);

        // 边距、接缝悬停热区与微握把始终跟随实际停靠边 `side`（窄屏堆叠至右侧时自动切到左侧内沿）。
        let left = side == egui::panel::Side::Left;
        let outer_margin = egui::Margin {
            left: if left { 8 } else { 6 },
            right: if left { 6 } else { 8 },
            top: 6,
            bottom: 6,
        };
        let outer_frame = if self.framed_card {
            egui::Frame::NONE
                .fill(pal.page_bg)
                .inner_margin(outer_margin)
        } else {
            let mut f = egui::Frame::NONE
                .fill(bg)
                .inner_margin(self.inner_margin);
            if self.flush_border {
                f = f.stroke(Stroke::new(1.0_f32, pal.card_border));
            }
            f
        };

        let screen_w = ctx.screen_rect().width().max(320.0);
        let min_w = *self.width_range.start();
        let viewport_cap = layout.width_limit().unwrap_or(screen_w * 0.45).max(min_w);
        let max_w = (*self.width_range.end())
            .min(viewport_cap)
            .max(min_w);
        let default_w = self.default_width.clamp(min_w, max_w);
        let clamped_range = min_w..=max_w;

        let enter = anim_enter(ctx, self.id.with("panel_enter"));
        let panel_alpha = if enter >= 0.999 {
            1.0
        } else {
            (0.35 + 0.65 * enter).clamp(0.0, 1.0)
        };
        let slide_x = if enter >= 0.999 {
            0.0
        } else {
            (1.0 - enter)
                * match side {
                    egui::panel::Side::Right => 10.0,
                    egui::panel::Side::Left => -10.0,
                }
        };

        egui::SidePanel::new(side, self.id)
            .resizable(true)
            .show_separator_line(false)
            .default_width(default_w)
            .width_range(clamped_range)
            .frame(outer_frame)
            .show(ctx, |ui| {
                // 严格限制面板外层内容宽度不超过当前拖拽宽度，防止子控件反推造成拖窄回弹。
                let panel_max_w = ui.available_width();
                ui.set_max_width(panel_max_w);
                let panel_clip = ui.clip_rect();
                if self.framed_card {
                    let hairline = if pal.theme == crate::theme::AppTheme::HighContrast {
                        1.0
                    } else {
                        (1.0 / ctx.pixels_per_point()).min(1.0)
                    };
                    let outer_r = ui.max_rect();
                    let top_y = outer_r.top() - outer_margin.top as f32 + hairline * 0.5;
                    let full_x = (outer_r.left() - outer_margin.left as f32)
                        ..=(outer_r.right() + outer_margin.right as f32);
                    ui.painter().hline(
                        full_x,
                        top_y,
                        Stroke::new(hairline, pal.chrome_separator()),
                    );
                    let mut card = egui::Frame::NONE
                        .fill(bg)
                        .stroke(Stroke::new(1.0_f32, pal.card_border))
                        .corner_radius(CARD_R)
                        .inner_margin(self.inner_margin);
                    if pal.theme != crate::theme::AppTheme::HighContrast {
                        let (blur, y) = crate::tokens::elevation::CARD;
                        card = card.shadow(surface_shadow(pal, blur, y, panel_alpha));
                    }
                    let paint_card = |host_ui: &mut egui::Ui| {
                        let card_resp = card.show(host_ui, |ui| {
                            // Frame::begin 已扣除 inner_margin + stroke，通过隔离 child Ui + clip_rect
                            // 彻底阻断内部任何宽控件（如 ui.horizontal 长标签）把 SidePanel min_rect 反推撑宽。
                            let mut avail = ui.available_rect_before_wrap();
                            workspace_panels::switcher(ui, layout, &mut avail);
                            let _stacked_guard = StackedSidebarGuard(
                                IN_STACKED_SIDEBAR.with(|c| c.replace(layout.shared())),
                            );
                            let inner_w = avail.width().max(min_inner);
                            let locked_h = avail.height().max(1.0);
                            let locked_rect =
                                egui::Rect::from_min_size(avail.min, Vec2::new(inner_w, locked_h));
                            ui.advance_cursor_after_rect(locked_rect);
                            let mut child = ui.new_child(
                                egui::UiBuilder::new()
                                    .max_rect(locked_rect)
                                    .layout(egui::Layout::top_down(egui::Align::Min)),
                            );
                            // Hover strokes can extend into the card padding. Keep the
                            // layout locked and never paint beyond the card or parent.
                            let clip = locked_rect
                                .expand(ui.visuals().clip_rect_margin.max(0.0))
                                .intersect(locked_rect + self.inner_margin)
                                .intersect(ui.clip_rect());
                            child.set_clip_rect(clip);
                            child.set_min_width(inner_w);
                            child.set_max_width(inner_w);
                            child.spacing_mut().scroll.floating = false;
                            child.spacing_mut().scroll.bar_width = 6.0;
                            child.spacing_mut().scroll.bar_inner_margin = 3.0;
                            child.spacing_mut().scroll.bar_outer_margin = 1.0;
                            if self.lock_height {
                                child.set_min_height(locked_h);
                                child.set_max_height(locked_h);
                            }
                            add(&mut child, inner_w)
                        });
                        if self.inner_margin == egui::Margin::ZERO {
                            host_ui.painter().rect_stroke(
                                card_resp.response.rect,
                                CARD_R,
                                Stroke::new(1.0_f32, pal.card_border),
                                egui::StrokeKind::Inside,
                            );
                        }
                        paint_dark_top_specular(
                            host_ui.painter(),
                            card_resp.response.rect,
                            f32::from(CARD_R),
                            pal,
                            panel_alpha,
                        );
                        // 侧栏与主画布 6px 接缝处的居中微握把（不抢占 SidePanel 原生拖拽命中区）
                        let seam_x = if left {
                            card_resp.response.rect.right() + 3.0
                        } else {
                            card_resp.response.rect.left() - 3.0
                        };
                        let seam_zone = Rect::from_min_max(
                            egui::pos2(seam_x - 5.0, card_resp.response.rect.top() + 12.0),
                            egui::pos2(seam_x + 5.0, card_resp.response.rect.bottom() - 12.0),
                        );
                        let seam_hot = host_ui.ctx().input(|i| {
                            let pt = i.pointer.hover_pos().or_else(|| i.pointer.interact_pos());
                            pt.is_some_and(|p| seam_zone.contains(p))
                        });
                        let seam_t = anim_hover(
                            host_ui.ctx(),
                            self.id.with("resize_grip_hov"),
                            seam_hot,
                        );
                        let grip_h = egui::lerp(24.0_f32..=38.0_f32, seam_t);
                        let grip_w = egui::lerp(2.0_f32..=3.0_f32, seam_t);
                        let grip_col = if pal.theme == crate::theme::AppTheme::HighContrast {
                            if seam_hot { pal.accent } else { pal.card_border }
                        } else {
                            let rest = pal.card_border.gamma_multiply(0.55);
                            lerp_color(rest, pal.accent, seam_t)
                        };
                        if card_resp.response.rect.height() >= 80.0 {
                            let grip_rect = Rect::from_center_size(
                                egui::pos2(seam_x, card_resp.response.rect.center().y),
                                Vec2::new(grip_w, grip_h),
                            );
                            host_ui
                                .painter()
                                .with_clip_rect(panel_clip.expand(8.0))
                                .rect_filled(grip_rect, grip_w * 0.5, grip_col);
                        }
                        card_resp.inner
                    };
                    // 入场结束时也保留同一层级，避免控件 ID 改变，丢失刚恢复的
                    // 文本焦点或在动画期间按下、动画结束后松开的点击。
                    let slot = ui.available_rect_before_wrap();
                    ui.advance_cursor_after_rect(slot);
                    let mut card_ui = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(slot.translate(Vec2::new(slide_x, 0.0)))
                            .layout(egui::Layout::top_down(egui::Align::Min)),
                    );
                    card_ui.set_clip_rect(panel_clip);
                    card_ui.multiply_opacity(panel_alpha);
                    paint_card(&mut card_ui)
                } else {
                    let mut avail = ui.available_rect_before_wrap();
                    workspace_panels::switcher(ui, layout, &mut avail);
                    let inner_w = avail.width().max(min_inner);
                    let locked_h = avail.height().max(1.0);
                    let locked_rect =
                        egui::Rect::from_min_size(avail.min, Vec2::new(inner_w, locked_h));
                    ui.advance_cursor_after_rect(locked_rect);
                    let child_rect = if slide_x.abs() > 0.01 {
                        locked_rect.translate(Vec2::new(slide_x, 0.0))
                    } else {
                        locked_rect
                    };
                    let mut child = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(child_rect)
                            .layout(egui::Layout::top_down(egui::Align::Min)),
                    );
                    child.set_clip_rect(locked_rect.intersect(panel_clip));
                    if panel_alpha < 0.999 {
                        child.multiply_opacity(panel_alpha);
                    }
                    child.set_min_width(inner_w);
                    child.set_max_width(inner_w);
                    child.spacing_mut().scroll.floating = false;
                    child.spacing_mut().scroll.bar_width = 6.0;
                    child.spacing_mut().scroll.bar_inner_margin = 3.0;
                    child.spacing_mut().scroll.bar_outer_margin = 1.0;
                    if self.lock_height {
                        child.set_min_height(locked_h);
                        child.set_max_height(locked_h);
                    }
                    add(&mut child, inner_w)
                }
            })
    }
}

// ---------------------------------------------------------------------------
// 统一滚动列表框与标准筛选勾选列表（普通自动筛选 + 透视筛选 + 字段设置共用）
// ---------------------------------------------------------------------------

/// 为弹出列表/侧边栏滚动区套用与主网格胶囊滚动条同源的柔和纤细样式（非浮动、不遮挡右侧操作按钮）。
pub fn style_list_scrollbar(ui: &mut egui::Ui) {
    let pal = crate::theme::palette();
    ui.spacing_mut().scroll.floating = false;
    ui.spacing_mut().scroll.foreground_color = false;
    ui.spacing_mut().scroll.bar_width = 6.0;
    ui.spacing_mut().scroll.bar_inner_margin = 3.0;
    ui.spacing_mut().scroll.bar_outer_margin = 1.0;
    let (thumb_idle, thumb_hover, thumb_active) = match pal.theme.resolve() {
        crate::theme::AppTheme::HighContrast => (
            Color32::from_rgb(180, 180, 180),
            Color32::from_rgb(224, 224, 224),
            pal.accent,
        ),
        crate::theme::AppTheme::Dark => (
            lerp_color(pal.card_bg, pal.text_muted, 0.58),
            pal.text_weak,
            pal.accent,
        ),
        crate::theme::AppTheme::EyeCare => (
            lerp_color(pal.card_bg, pal.text_muted, 0.62),
            pal.text_weak,
            pal.accent,
        ),
        crate::theme::AppTheme::Light | crate::theme::AppTheme::System => (
            lerp_color(pal.card_bg, pal.text_muted, 0.62),
            pal.text_weak,
            pal.accent,
        ),
    };
    ui.visuals_mut().widgets.inactive.bg_fill = thumb_idle;
    ui.visuals_mut().widgets.hovered.bg_fill = thumb_hover;
    ui.visuals_mut().widgets.active.bg_fill = thumb_active;
}

/// 将非负整数格式化为带千分位逗号的计数文本（例如 `128`、`1,234`）。
pub(crate) fn format_count(n: u64) -> String {
    let s = n.to_string();
    if s.len() <= 3 {
        return s;
    }
    let mut out = String::with_capacity(s.len() + (s.len() - 1) / 3);
    let rem = s.len() % 3;
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && i >= rem && (i - rem) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// 三态筛选复选行的交互结果。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChecklistRowResult {
    /// 点击了复选行本体（切换勾选态）。
    pub toggled: bool,
    /// 点击了右侧悬停快捷按钮（如「仅筛选此项」）。
    pub action_clicked: bool,
}

/// 悬停时显示在复选行右侧的快捷按钮配置（如「仅筛选此项」）。
#[derive(Clone, Copy, Debug)]
pub struct ChecklistHoverAction<'a> {
    pub label: &'a str,
    pub tooltip: &'a str,
}

/// 铺满整行宽度的三态筛选复选行（带悬停高亮、矢量勾选/半选、超长裁切自动悬停提示与 A11y 元信息）。
pub fn checklist_row(
    ui: &mut egui::Ui,
    label: &str,
    checked: bool,
    mixed: bool,
    row_h: f32,
) -> bool {
    checklist_row_with_count(ui, label, None, checked, mixed, row_h)
}

/// 带右侧计数标签的三态筛选复选行（用于自动筛选列表与日期树展示同类项计数）。
pub fn checklist_row_with_count(
    ui: &mut egui::Ui,
    label: &str,
    count_text: Option<&str>,
    checked: bool,
    mixed: bool,
    row_h: f32,
) -> bool {
    let (rect, slot_resp) = ui.allocate_exact_size(
        Vec2::new(ui.available_width().max(80.0), row_h),
        egui::Sense::hover(),
    );
    checklist_row_inner(ui, slot_resp.id, rect, label, count_text, checked, mixed, row_h, None)
        .toggled
}

/// 带右侧计数标签与可选悬停快捷按钮的三态筛选复选行。
///
/// 未悬停时右侧显示计数标签；鼠标移到该行且提供 `hover_action` 时，
/// 右侧切换为紧凑快捷按钮（如「仅筛选此项」），点击仅触发快捷动作，不会误切换复选框。
pub fn checklist_row_with_hover_action(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash,
    label: &str,
    count_text: Option<&str>,
    checked: bool,
    mixed: bool,
    row_h: f32,
    hover_action: Option<ChecklistHoverAction<'_>>,
) -> ChecklistRowResult {
    let (rect, _) = ui.allocate_exact_size(
        Vec2::new(ui.available_width().max(80.0), row_h),
        egui::Sense::hover(),
    );
    let base_id = ui.id().with(&id_salt);
    checklist_row_inner(ui, base_id, rect, label, count_text, checked, mixed, row_h, hover_action)
}

#[allow(clippy::too_many_arguments)]
fn checklist_row_inner(
    ui: &mut egui::Ui,
    base_id: egui::Id,
    rect: egui::Rect,
    label: &str,
    count_text: Option<&str>,
    checked: bool,
    mixed: bool,
    row_h: f32,
    hover_action: Option<ChecklistHoverAction<'_>>,
) -> ChecklistRowResult {
    let pal = crate::theme::palette();
    let count_clean = count_text.filter(|s| !s.is_empty());
    let main_id = base_id.with("row");
    let action_id = base_id.with("action");

    let box_sz = 13.0_f32.min((row_h - 4.0).max(11.0));
    let boxr = egui::Rect::from_min_size(
        egui::pos2(rect.left() + 6.0, rect.center().y - box_sz * 0.5),
        Vec2::splat(box_sz),
    );
    let text_left = boxr.right() + 7.0;

    let row_hovered = ui.is_enabled()
        && !ui.input(|i| i.pointer.is_decidedly_dragging())
        && ui.rect_contains_pointer(rect);
    let action_focused = ui.ctx().memory(|m| m.has_focus(action_id));

    let mut action_layout: Option<(ChecklistHoverAction<'_>, egui::Rect)> = None;
    if let Some(act) = hover_action.filter(|a| !a.label.is_empty() && (row_hovered || action_focused)) {
        let text_size = ui
            .painter()
            .layout_no_wrap(act.label.to_owned(), FontId::proportional(11.0), pal.brand_ink())
            .size();
        let pad_x = 6.0;
        let pill_w = (text_size.x + pad_x * 2.0).max(34.0);
        let pill_h = (text_size.y + 2.0).clamp(15.0, (row_h - 2.0).max(15.0));
        let pill_left = rect.right() - 4.0 - pill_w;
        if pill_left > text_left + 16.0 {
            let pill_rect = egui::Rect::from_min_size(
                egui::pos2(pill_left, rect.center().y - pill_h * 0.5),
                Vec2::new(pill_w, pill_h),
            );
            action_layout = Some((act, pill_rect));
        }
    }

    let main_rect = match action_layout {
        Some((_, pill_rect)) => egui::Rect::from_min_max(
            rect.min,
            egui::pos2((pill_rect.left() - 2.0).max(rect.left()), rect.bottom()),
        ),
        None => rect,
    };
    let main_resp = ui.interact(main_rect, main_id, egui::Sense::click());
    let action_resp = action_layout.map(|(act, pill_rect)| {
        let resp = ui.interact(pill_rect, action_id, egui::Sense::click());
        (act, pill_rect, resp)
    });

    main_resp.widget_info(|| {
        if let Some(cnt) = count_clean {
            egui::WidgetInfo::selected(
                egui::WidgetType::Checkbox,
                true,
                checked,
                format!("{label} ({cnt})"),
            )
        } else {
            egui::WidgetInfo::selected(egui::WidgetType::Checkbox, true, checked, label)
        }
    });
    if mixed {
        let _ = ui.ctx().accesskit_node_builder(main_resp.id, |node| {
            node.set_toggled(egui::accesskit::Toggled::Mixed);
        });
    }

    let main_down = main_resp.is_pointer_button_down_on();
    let action_hot = action_resp
        .as_ref()
        .is_some_and(|(_, _, r)| r.hovered() || r.is_pointer_button_down_on());
    let any_hovered = main_resp.hovered() || main_down || action_hot || row_hovered;

    let p = ui.painter();
    if any_hovered {
        let bg = if main_down { pal.pressed } else { pal.hover };
        p.rect_filled(rect.shrink2(Vec2::new(2.0, 0.0)), 3.0, bg);
        if action_hot {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
    }
    paint_tristate_check(p, boxr, pal, checked, mixed);

    let mut text_right = rect.right() - 4.0;
    let mut action_clicked = false;
    if let Some((act, pill_rect, a_resp)) = action_resp {
        let a_pressed = a_resp.is_pointer_button_down_on();
        let a_hovered = a_resp.hovered();
        let (bg, fg, stroke) = if a_pressed {
            (pal.accent_hover, pal.on_accent(), Stroke::NONE)
        } else if a_hovered {
            (pal.accent, pal.on_accent(), Stroke::NONE)
        } else {
            let st = if pal.theme == crate::theme::AppTheme::HighContrast {
                Stroke::new(1.0_f32, pal.accent)
            } else {
                Stroke::NONE
            };
            (pal.accent_tint, pal.brand_ink(), st)
        };
        p.rect(pill_rect, 4.0, bg, stroke, egui::StrokeKind::Inside);
        let action_galley = p.layout_no_wrap(act.label.to_owned(), FontId::proportional(11.0), fg);
        let ax = pill_rect.center().x - action_galley.size().x * 0.5;
        let ay = pill_rect.center().y - action_galley.size().y * 0.5;
        p.galley(egui::pos2(ax, ay), action_galley, fg);
        focus_ring(ui, &a_resp, pill_rect, 4.0);
        a11y_name(&a_resp, act.label, true, None);
        action_clicked = if act.tooltip.is_empty() {
            a_resp.clicked()
        } else {
            a_resp.on_hover_text(act.tooltip).clicked()
        };
        text_right = pill_rect.left() - 6.0;
    } else if let Some(cnt) = count_clean {
        let count_galley = p.layout_no_wrap(cnt.to_string(), FontId::proportional(11.0), pal.text_weak);
        let pad_x = 5.0;
        let pill_w = (count_galley.size().x + pad_x * 2.0).max(18.0);
        let pill_h = (count_galley.size().y + 2.0).min((row_h - 3.0).max(12.0));
        let pill_left = rect.right() - 6.0 - pill_w;
        if pill_left > text_left + 14.0 {
            let pill_rect = egui::Rect::from_min_size(
                egui::pos2(pill_left, rect.center().y - pill_h * 0.5),
                Vec2::new(pill_w, pill_h),
            );
            let pill_fill = if pal.theme.is_dark() {
                if any_hovered {
                    Color32::from_white_alpha(24)
                } else {
                    Color32::from_white_alpha(14)
                }
            } else if any_hovered {
                Color32::from_black_alpha(18)
            } else {
                Color32::from_black_alpha(10)
            };
            p.rect_filled(pill_rect, 3.0, pill_fill);
            let cx = pill_rect.center().x - count_galley.size().x * 0.5;
            let cy = pill_rect.center().y - count_galley.size().y * 0.5;
            p.galley(egui::pos2(cx, cy), count_galley, pal.text_weak);
            text_right = pill_rect.left() - 6.0;
        }
    }

    let max_text_w = (text_right - text_left).max(12.0);
    let label_widget: egui::WidgetText =
        egui::RichText::new(label).size(12.0).color(pal.text).into();
    let galley = label_widget.into_galley(
        ui,
        Some(egui::TextWrapMode::Truncate),
        max_text_w,
        egui::TextStyle::Button,
    );
    let clipped = galley.elided || galley.size().x > max_text_w;
    let text_clip = egui::Rect::from_min_max(
        egui::pos2(text_left, rect.top()),
        egui::pos2(text_right.max(text_left), rect.bottom()),
    );
    p.with_clip_rect(ui.clip_rect().intersect(text_clip)).galley(
        egui::pos2(text_left, rect.center().y - galley.size().y * 0.5),
        galley,
        pal.text,
    );
    focus_ring(ui, &main_resp, rect.shrink(1.0), 3.0);
    if main_resp.gained_focus() {
        main_resp.scroll_to_me(None);
    }
    let main_clicked = if clipped {
        if let Some(cnt) = count_clean {
            let tip = if crate::i18n::is_en() {
                format!("{label} ({cnt} in column)")
            } else {
                format!("{label}（本列共 {cnt} 个）")
            };
            main_resp.on_hover_text(tip).clicked()
        } else {
            main_resp.on_hover_text(label).clicked()
        }
    } else {
        main_resp.clicked()
    };
    ChecklistRowResult {
        toggled: main_clicked && !action_clicked,
        action_clicked,
    }
}

/// 标准带边框全宽纵向滚动列表框：内置 `auto_shrink([false, false])` 与右侧清晰滚动条，
/// 确保指针停在列表框任意横向位置都能响应滚轮。
pub fn scroll_list_frame<R>(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash,
    max_height: f32,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::scroll_area::ScrollAreaOutput<R> {
    list_frame(ui, id_salt, max_height, |ui, area| area.show(ui, add_contents))
}

/// Use a fixed-height list when each row is a single, truncated label.
pub fn scroll_list_rows<R>(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash,
    max_height: f32,
    rows: usize,
    add_rows: impl FnOnce(&mut egui::Ui, std::ops::Range<usize>) -> R,
) -> egui::scroll_area::ScrollAreaOutput<R> {
    list_frame(ui, id_salt, max_height, |ui, area| {
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
        let height = ui.spacing().interact_size.y.max(
            ui.text_style_height(&egui::TextStyle::Button) + ui.spacing().button_padding.y * 2.0,
        );
        area.show_rows(ui, height, rows, add_rows)
    })
}

fn list_frame<R>(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash,
    max_height: f32,
    show: impl FnOnce(&mut egui::Ui, egui::ScrollArea) -> egui::scroll_area::ScrollAreaOutput<R>,
) -> egui::scroll_area::ScrollAreaOutput<R> {
    let pal = crate::theme::palette();
    egui::Frame::NONE
        .fill(pal.page_bg)
        .stroke(Stroke::new(1.0_f32, pal.card_border))
        .corner_radius(4.0)
        .inner_margin(egui::Margin::symmetric(4, 4))
        .show(ui, |ui| {
            let list_w = ui.available_width().max(120.0);
            ui.set_min_width(list_w);
            ui.set_max_width(list_w);
            ui.spacing_mut().item_spacing.y = 1.0;
            style_list_scrollbar(ui);
            let area = egui::ScrollArea::vertical()
                .id_salt(id_salt)
                .max_height(max_height)
                .min_scrolled_height(max_height.min(120.0))
                .auto_shrink([false, false])
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded);
            show(ui, area)
        })
        .inner
}

/// 标准化筛选勾选列表框配置（搜索 + 固定三态全选 + 虚拟化 `show_rows` + 全宽滚轮滚动）。
pub struct FilterListConfig<'a, S: std::hash::Hash> {
    pub scroll_salt: S,
    pub width: f32,
    pub list_height: f32,
    pub search_hint: &'a str,
    pub empty_text: &'a str,
    pub row_height: f32,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct FilterListOutcome {
    pub scroll_y: f32,
    #[allow(dead_code)]
    pub matched_count: usize,
    pub changed: bool,
}

/// 渲染标准筛选列表框（搜索框 + 顶部对齐的三态「(全选)」与已选计数 + 带边框虚拟化滚动复选列表）。
pub fn filter_list_box<T, S: std::hash::Hash>(
    ui: &mut egui::Ui,
    cfg: FilterListConfig<'_, S>,
    search: &mut String,
    items: &[T],
    mut key_of: impl FnMut(&T) -> &str,
    mut label_of: impl FnMut(&T) -> &str,
    mut matches_query: impl FnMut(&T, &str) -> bool,
    selected: &mut std::collections::HashSet<String>,
) -> FilterListOutcome {
    let pal = crate::theme::palette();
    let mut changed = false;

    // 1. 搜索栏 + 快捷清除
    ui.horizontal(|ui| {
        ui.set_width(cfg.width);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if !search.is_empty()
                && close_icon_button(ui, crate::i18n::pick("清空搜索", "Clear search")).clicked()
            {
                search.clear();
            }
            let edit_w = ui.available_width().max(80.0);
            let edit_id = ui
                .make_persistent_id(&cfg.scroll_salt)
                .with("filter_search_edit");
            EditField::new(edit_id).sized(Vec2::new(edit_w, 24.0))
                .show(ui, search, |edit| edit.desired_width(edit_w).hint_text(cfg.search_hint));
        });
    });
    ui.add_space(4.0);

    // 匹配索引与勾选计数按 (查询词, 条目指纹, 勾选指纹) 缓存在 egui 临时数据中，
    // 悬停/滚动等无变化的帧不再对全部条目逐项执行 `matches_query`（含小写化分配）与集合查找。
    let cache_id = ui
        .make_persistent_id(&cfg.scroll_salt)
        .with("filter_list_cache");
    let mut cache: FilterListCache = ui
        .ctx()
        .data_mut(|d| d.remove_temp::<FilterListCache>(cache_id))
        .unwrap_or_default();
    cache.refresh(
        search,
        items,
        &mut key_of,
        &mut label_of,
        &mut matches_query,
        selected,
    );
    let matched = std::sync::Arc::clone(&cache.matched);
    let matched_checked = cache.matched_checked;
    let selected_in_items = cache.selected_in_items;
    ui.ctx().data_mut(|d| d.insert_temp(cache_id, cache));
    let all_matched_on = !matched.is_empty() && matched_checked == matched.len();
    let mixed_matched = matched_checked > 0 && matched_checked < matched.len();

    // 2. 顶部固定「(全选)」复选行（与下方列表框内复选框像素对齐）+ 已选计数
    egui::Frame::NONE
        .inner_margin(egui::Margin::symmetric(4, 0))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.set_width((cfg.width - 8.0).max(120.0));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        egui::RichText::new(format!("{}/{}", selected_in_items, items.len()))
                            .size(11.0)
                            .color(pal.text_weak),
                    );
                    if !search.trim().is_empty() && !matched.is_empty() {
                        if small_action(ui, crate::i18n::pick("仅选结果", "Matches Only"))
                            .on_hover_text(crate::i18n::pick(
                                "仅勾选当前搜索匹配到的项目，取消勾选其余项目",
                                "Check only items matching the current search and uncheck all others",
                            ))
                            .clicked()
                        {
                            selected.clear();
                            for &idx in matched.iter() {
                                selected.insert(key_of(&items[idx]).to_owned());
                            }
                            changed = true;
                        }
                    }
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        let all_lbl = if search.trim().is_empty() {
                            crate::i18n::pick("(全选)", "(Select All)")
                        } else {
                            crate::i18n::pick("(全选搜索结果)", "(Select All Search Results)")
                        };
                        if checklist_row(ui, all_lbl, all_matched_on, mixed_matched, cfg.row_height)
                        {
                            changed = true;
                            if all_matched_on {
                                for &idx in matched.iter() {
                                    selected.remove(key_of(&items[idx]));
                                }
                            } else {
                                for &idx in matched.iter() {
                                    selected.insert(key_of(&items[idx]).to_owned());
                                }
                            }
                        }
                    });
                });
            });
        });
    ui.add_space(3.0);

    // 3. 带边框全宽虚拟化滚动列表
    let mut scroll_y = 0.0;
    egui::Frame::NONE
        .fill(pal.page_bg)
        .stroke(Stroke::new(1.0_f32, pal.card_border))
        .corner_radius(4.0)
        .inner_margin(egui::Margin::symmetric(4, 4))
        .show(ui, |ui| {
            let list_w = ui.available_width().max(120.0);
            ui.set_min_width(list_w);
            ui.set_max_width(list_w);
            ui.spacing_mut().item_spacing.y = 1.0;
            style_list_scrollbar(ui);
            if matched.is_empty() {
                ui.allocate_ui_with_layout(
                    Vec2::new(list_w, cfg.list_height.min(120.0)),
                    egui::Layout::centered_and_justified(egui::Direction::TopDown),
                    |ui| {
                        ui.label(
                            egui::RichText::new(cfg.empty_text)
                                .size(12.0)
                                .color(pal.text_weak),
                        );
                    },
                );
            } else {
                let scroll_out = egui::ScrollArea::vertical()
                    .id_salt(cfg.scroll_salt)
                    .max_height(cfg.list_height)
                    .min_scrolled_height(cfg.list_height.min(120.0))
                    .auto_shrink([false, false])
                    .scroll_bar_visibility(
                        egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded,
                    )
                    .show_rows(ui, cfg.row_height, matched.len(), |ui, range| {
                        for pos in range {
                            let it = &items[matched[pos]];
                            let k = key_of(it);
                            let on = selected.contains(k);
                            if checklist_row(ui, label_of(it), on, false, cfg.row_height) {
                                changed = true;
                                if on {
                                    selected.remove(k);
                                } else {
                                    selected.insert(k.to_owned());
                                }
                            }
                        }
                    });
                scroll_y = scroll_out.state.offset.y;
            }
        });

    FilterListOutcome {
        scroll_y,
        matched_count: matched.len(),
        changed,
    }
}

/// 固定种子哈希器：指纹需跨帧稳定。
fn filter_list_hasher() -> egui::ahash::RandomState {
    egui::ahash::RandomState::with_seeds(0x5eed_f117, 0x11a7_b0c5, 0xcafe_d00d, 0x0dd_ba11)
}

/// `filter_list_box` 的跨帧缓存：匹配索引只依赖 (查询词, 条目内容)，
/// 勾选计数另依赖勾选集合内容（长度 + 交换律哈希和，外部改动同样能失效）。
#[derive(Clone, Default)]
struct FilterListCache {
    query: String,
    items_fp: Option<u64>,
    matched: std::sync::Arc<Vec<usize>>,
    sel_fp: Option<(usize, u64)>,
    matched_checked: usize,
    selected_in_items: usize,
    match_builds: u64,
    count_builds: u64,
}

impl FilterListCache {
    fn refresh<T>(
        &mut self,
        query: &str,
        items: &[T],
        key_of: &mut impl FnMut(&T) -> &str,
        label_of: &mut impl FnMut(&T) -> &str,
        matches_query: &mut impl FnMut(&T, &str) -> bool,
        selected: &std::collections::HashSet<String>,
    ) {
        use std::hash::{BuildHasher, Hash, Hasher};
        let hs = filter_list_hasher();
        let mut h = hs.build_hasher();
        items.len().hash(&mut h);
        for it in items {
            key_of(it).hash(&mut h);
            label_of(it).hash(&mut h);
        }
        let items_fp = h.finish();
        let mut matched_rebuilt = false;
        if self.items_fp != Some(items_fp) || self.query != query {
            self.matched = std::sync::Arc::new(
                items
                    .iter()
                    .enumerate()
                    .filter(|(_, it)| matches_query(it, query))
                    .map(|(i, _)| i)
                    .collect(),
            );
            self.items_fp = Some(items_fp);
            self.query.clear();
            self.query.push_str(query);
            self.match_builds += 1;
            matched_rebuilt = true;
        }
        let sel_sum = selected
            .iter()
            .fold(0u64, |acc, k| acc.wrapping_add(hs.hash_one(k.as_str())));
        let sel_fp = (selected.len(), sel_sum);
        if matched_rebuilt || self.sel_fp != Some(sel_fp) {
            self.matched_checked = self
                .matched
                .iter()
                .filter(|&&i| selected.contains(key_of(&items[i])))
                .count();
            self.selected_in_items = items
                .iter()
                .filter(|it| selected.contains(key_of(it)))
                .count();
            self.sel_fp = Some(sel_fp);
            self.count_builds += 1;
        }
    }
}

#[cfg(test)]
mod filter_list_cache_tests {
    use super::FilterListCache;
    use std::collections::HashSet;

    fn refresh(
        c: &mut FilterListCache,
        q: &str,
        items: &[(String, String)],
        sel: &HashSet<String>,
        calls: &mut usize,
    ) {
        c.refresh(
            q,
            items,
            &mut |(k, _): &(String, String)| k.as_str(),
            &mut |(_, l): &(String, String)| l.as_str(),
            &mut |(_, l): &(String, String), q: &str| {
                *calls += 1;
                q.is_empty() || l.contains(q)
            },
            sel,
        );
    }

    #[test]
    fn filter_list_cache_hits_and_invalidates_on_query_items_and_selection() {
        let _env = crate::test_env::TestEnv::new("ui-kit-filter-list-cache");
        let mut items: Vec<(String, String)> =
            (0..50).map(|i| (format!("k{i}"), format!("label{i}"))).collect();
        let mut sel: HashSet<String> = items.iter().take(10).map(|(k, _)| k.clone()).collect();
        let mut c = FilterListCache::default();
        let mut calls = 0;
        refresh(&mut c, "", &items, &sel, &mut calls);
        assert_eq!((c.match_builds, c.count_builds), (1, 1));
        assert_eq!(c.matched.len(), 50);
        assert_eq!((c.matched_checked, c.selected_in_items), (10, 10));
        // 无变化：完全命中，不再调用 matches_query
        let before = calls;
        for _ in 0..5 {
            refresh(&mut c, "", &items, &sel, &mut calls);
        }
        assert_eq!(calls, before);
        assert_eq!((c.match_builds, c.count_builds), (1, 1));
        // 查询词变化
        refresh(&mut c, "label1", &items, &sel, &mut calls);
        assert_eq!(c.match_builds, 2);
        let expect: Vec<usize> =
            (0..50).filter(|i| format!("label{i}").contains("label1")).collect();
        assert_eq!(*c.matched, expect);
        assert_eq!(c.matched_checked, 1); // 仅 k1 已勾选且匹配
        // 勾选集合变化（外部改动，同长度替换）也必须失效
        sel.remove("k1");
        sel.insert("k11".into());
        refresh(&mut c, "label1", &items, &sel, &mut calls);
        assert_eq!((c.match_builds, c.count_builds), (2, 3));
        assert_eq!((c.matched_checked, c.selected_in_items), (1, 10));
        sel.clear();
        refresh(&mut c, "label1", &items, &sel, &mut calls);
        assert_eq!((c.matched_checked, c.selected_in_items), (0, 0));
        // 条目内容原地变化（同长度）必须失效
        items[3].1 = "label1-renamed".into();
        refresh(&mut c, "label1", &items, &sel, &mut calls);
        assert_eq!(c.match_builds, 3);
        assert!(c.matched.contains(&3));
    }
}

#[cfg(test)]
mod state_tests {
    use super::*;

    #[test]
    fn dark_plain_hint_is_weaker_than_entered_text() {
        let _env = crate::test_env::TestEnv::new("dark-plain-hint");
        let ctx = egui::Context::default();
        crate::theme::apply_app_theme(&ctx, crate::theme::AppTheme::Dark);
        let out = ctx.run(Default::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                singleline_input(ui, &mut String::new(), 160.0, "Search groups…");
                singleline_input(ui, &mut "Finance".to_owned(), 160.0, "Search groups…");
            });
        });
        let ink = |label: &str| out.shapes.iter().find_map(|s| match &s.shape {
            egui::Shape::Text(t) if t.galley.text() == label => {
                let color = t.galley.job.sections[0].format.color;
                Some(t.override_text_color.unwrap_or(
                    if color == Color32::PLACEHOLDER { t.fallback_color } else { color }
                ))
            }
            _ => None,
        }).expect("input text visible");
        let pal = crate::theme::palette();
        assert!(crate::theme::contrast_ratio(ink("Search groups…"), pal.grid_bg)
            < crate::theme::contrast_ratio(ink("Finance"), pal.grid_bg));
    }

    #[test]
    fn keyboard_combo_focuses_current_option_and_returns_focus_on_enter() {
        let _env = crate::test_env::TestEnv::new("ui-kit-combo-focus");
        let ctx = egui::Context::default();
        let mut button = egui::Id::NULL;
        let mut current = egui::Id::NULL;
        let mut picked = None;
        let mut step = |key: Option<egui::Key>| {
            let mut events = Vec::new();
            if let Some(key) = key {
                for pressed in [true, false] {
                    events.push(egui::Event::Key {
                        key, pressed, physical_key: None, repeat: false, modifiers: egui::Modifiers::NONE,
                    });
                }
            }
            let _ = ctx.run(egui::RawInput { events, ..Default::default() }, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let r = combo_box_custom(ui, "test-combo", "Two", 150.0, |ui, close| {
                        for (i, label) in ["One", "Two", "Three"].iter().enumerate() {
                            let row = combo_option_row(ui, label, i == 1, 120.0);
                            if i == 1 {
                                current = row.id;
                            }
                            if row.clicked() {
                                picked = Some(i);
                                *close = true;
                            }
                        }
                    });
                    if button == egui::Id::NULL {
                        r.request_focus();
                    }
                    button = r.id;
                });
            });
            (button, current, picked, ctx.memory(|m| m.focused()))
        };
        step(None);
        step(Some(egui::Key::ArrowDown));
        let (_, current, picked, focus) = step(None);
        assert_eq!(picked, None);
        assert_ne!(current, egui::Id::NULL);
        assert_eq!(focus, Some(current));
        let (button, _, picked, focus) = step(Some(egui::Key::Enter));
        assert_eq!(picked, Some(1));
        assert_eq!(focus, Some(button));
        assert!(!ctx.memory(|m| m.any_popup_open()));
    }

    #[test]
    fn widget_surfaces_match_on_startup_and_theme_switch() {
        use crate::theme::{self, AppTheme};
        let _env = crate::test_env::TestEnv::new("ui-kit-theme");
        let ctx = egui::Context::default();
        let original = theme::current_theme();
        let accent = theme::current_accent();
        apply_theme(&ctx);
        for (source, target) in [(AppTheme::Light, egui::Theme::Light), (AppTheme::Dark, egui::Theme::Dark)] {
            let startup = ctx.style_of(target);
            theme::apply_app_theme_and_accent(&ctx, source, accent);
            let switched = ctx.style_of(target);
            assert_eq!(startup.visuals.widgets, switched.visuals.widgets);
            assert_eq!(startup.visuals.popup_shadow, switched.visuals.popup_shadow);
            assert_eq!(startup.visuals.window_shadow, switched.visuals.window_shadow);
            assert_eq!(startup.visuals.window_corner_radius, switched.visuals.window_corner_radius);
        }
        theme::apply_app_theme_and_accent(&ctx, AppTheme::HighContrast, accent);
        assert_eq!(ctx.style_of(egui::Theme::Dark).visuals.window_shadow, egui::epaint::Shadow::NONE);
        theme::apply_app_theme_and_accent(&ctx, original, accent);
    }

    #[test]
    fn search_enter_is_consumed_once_and_respects_shift_and_ime() {
        let _env = crate::test_env::TestEnv::new("ui-kit-search-enter");
        let ctx = egui::Context::default();
        let id = egui::Id::new("search");
        let mut text = String::new();
        let mut step = |modifiers, mut events: Vec<egui::Event>| {
            ctx.memory_mut(|m| m.request_focus(id));
            for pressed in [true, false] {
                events.push(egui::Event::Key {
                    key: egui::Key::Enter, physical_key: None, pressed, repeat: false, modifiers,
                });
            }
            let mut submissions = Vec::new();
            let _ = ctx.run(egui::RawInput { events, modifiers, ..Default::default() }, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let response = singleline_edit_with_id(ui, id, &mut text, |edit| edit);
                    submissions.extend(search_enter_backwards(ui, &response));
                    assert_eq!(search_enter_backwards(ui, &response), None);
                });
            });
            submissions
        };
        assert_eq!(step(egui::Modifiers::NONE, vec![]), [false]);
        assert_eq!(step(egui::Modifiers::SHIFT, vec![]), [true]);
        assert!(step(egui::Modifiers::NONE, vec![
            egui::Event::Ime(egui::ImeEvent::Enabled),
            egui::Event::Ime(egui::ImeEvent::Commit("格".into())),
        ]).is_empty());
    }

    #[test]
    fn text_input_padding_accepts_focus_and_typing_at_each_dpi() {
        for ppp in [1.0, 1.5, 2.0] {
            let ctx = egui::Context::default();
            ctx.enable_accesskit();
            let mut buf = String::new();
            let mut rect = Rect::NOTHING;
            for frame in 0..4 {
                // 112pt 的视口扣除面板左右各 8pt，实际供字段使用 96pt。
                let mut input = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(112.0, 140.0))),
                    ..Default::default()
                };
                input.viewports.get_mut(&egui::ViewportId::ROOT).unwrap().native_pixels_per_point = Some(ppp);
                if frame == 1 || frame == 2 {
                    let pos = rect.left_bottom() + Vec2::new(2.0, -2.0);
                    input.events.push(egui::Event::PointerMoved(pos));
                    input.events.push(egui::Event::PointerButton {
                        pos, button: egui::PointerButton::Primary,
                        pressed: frame == 1, modifiers: egui::Modifiers::NONE,
                    });
                } else if frame == 3 {
                    input.events.push(egui::Event::Text("张".to_owned()));
                }
                let out = ctx.run(input, |ctx| {
                    assert_eq!(ctx.pixels_per_point(), ppp);
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let response = text_input(ui, &mut buf, "提示");
                        rect = response.rect;
                        assert!((rect.height() - 34.0).abs() < 0.01, "{ppp}: {rect:?}");
                        assert!(rect.width() <= 96.01, "{ppp}: {rect:?}");
                        if frame >= 2 { assert!(response.has_focus()); }
                    });
                });
                if frame == 0 {
                    let tree = out.platform_output.accesskit_update.unwrap();
                    let edit = tree.nodes.iter().map(|(_, n)| n)
                        .find(|n| n.role() == egui::accesskit::Role::TextInput).unwrap();
                    let bounds = edit.bounds().unwrap();
                    assert_eq!([bounds.x0, bounds.y0, bounds.x1, bounds.y1],
                        [rect.left() as f64, rect.top() as f64, rect.right() as f64, rect.bottom() as f64]);
                }
            }
            assert_eq!(buf, "张");
        }
    }

    #[test]
    fn spin_elides_long_values_only_when_they_exceed_the_numeric_area() {
        let ctx = egui::Context::default();
        for (width, expected) in [(44.0, true), (110.0, false)] {
            let out = ctx.run(egui::RawInput::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    spin(ui, &mut 123456.0, 0.0, 1e6, 1.0, width);
                });
            });
            let value = out.shapes.iter().find_map(|shape| match &shape.shape {
                egui::Shape::Text(t) if t.galley.text() == "123456" => Some(&t.galley),
                _ => None,
            }).expect("numeric value must be painted");
            assert_eq!(value.elided, expected, "width {width}");
        }
    }

    #[test]
    fn closing_dialog_keeps_accesskit_focus_on_a_current_widget() {
        let _env = crate::test_env::TestEnv::new("dialog-focus-restoration");
        for focus_elsewhere in [false, true] {
            let ctx = egui::Context::default();
            ctx.enable_accesskit();
            let mut open = true;
            let mut outside = None;
            for closing in [false, true] {
                let frame = ctx.run(egui::RawInput::default(), |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        if !closing {
                            ui.button("选项…").request_focus();
                        } else if focus_elsewhere {
                            let response = ui.push_id("other tool", |ui| ui.button("另一个工具")).inner;
                            response.request_focus();
                            outside = Some(response.id);
                        }
                    });
                    window(ctx, "CELLAN 选项", 360.0).open(&mut open).show(ctx, |ui| {
                        let done = ui.button("完成");
                        if closing {
                            if !focus_elsewhere { done.request_focus(); }
                            open = false;
                        }
                    });
                });
                if closing {
                    assert!(!open);
                    let tree = frame.platform_output.accesskit_update.unwrap();
                    assert!(tree.nodes.iter().any(|(id, _)| *id == tree.focus));
                    assert_eq!(ctx.memory(|m| m.focused()), outside);
                }
            }
        }
    }

    fn key_press(key: egui::Key) -> Vec<egui::Event> {
        [true, false].into_iter().map(|pressed| egui::Event::Key {
            key, physical_key: None, pressed, repeat: false, modifiers: egui::Modifiers::NONE,
        }).collect()
    }

    fn click_at(pos: egui::Pos2, pressed: bool) -> Vec<egui::Event> {
        vec![egui::Event::PointerMoved(pos), egui::Event::PointerButton {
            pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE,
        }]
    }

    #[test]
    fn dialog_body_runs_once_per_pass_and_its_value_reaches_the_caller() {
        // 返回值不可复制，闭包也只能调用一次：外壳与内核之间必须原样传递。
        struct Payload(String);
        let _env = crate::test_env::TestEnv::new("dlg-return-value");
        for scrollable in [true, false] {
            let ctx = egui::Context::default();
            let mut open = true;
            for frame in 0..4 {
                if frame == 3 {
                    open = false;
                }
                let (mut passes, mut calls) = (0, 0);
                let _ = ctx.run(egui::RawInput::default(), |ctx| {
                    passes += 1;
                    let owned = Payload(format!("frame {frame}"));
                    let shown = window(ctx, "返回值", 320.0)
                        .id_salt("return-value")
                        .scrollable(scrollable)
                        .open(&mut open)
                        .show(ctx, |ui| {
                            calls += 1;
                            ui.label("正文");
                            owned
                        });
                    if frame == 3 {
                        assert!(shown.is_none(), "closed dialog must not report a body");
                    } else {
                        let shown = shown.expect("open dialog must report its body");
                        assert_eq!(shown.inner.0, format!("frame {frame}"));
                        let area = egui::Id::new(("dlgwin_id", "return-value")).with("area");
                        assert_eq!(shown.response.layer_id, egui::LayerId::new(egui::Order::Foreground, area));
                    }
                });
                assert_eq!(calls, if frame == 3 { 0 } else { passes }, "scrollable {scrollable}, frame {frame}");
            }
        }
    }

    #[test]
    fn dialog_close_paths_report_the_body_value_and_clear_open() {
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Via { Button, Escape, Caller, Nothing, EscapeLocked }
        let _env = crate::test_env::TestEnv::new("dlg-close-paths");
        let id = egui::Id::new(("dlgwin_id", "close-paths"));
        for via in [Via::Button, Via::Escape, Via::Caller, Via::Nothing, Via::EscapeLocked] {
            let ctx = egui::Context::default();
            let mut open = true;
            let mut close = Rect::NOTHING;
            for frame in 0..5 {
                let events = match (via, frame) {
                    (Via::Button, 2 | 3) => click_at(close.center(), frame == 2),
                    (Via::Escape | Via::EscapeLocked, 3) => key_press(egui::Key::Escape),
                    _ => Vec::new(),
                };
                let was_open = open;
                // `open` 同时由窗口和正文改写，和业务对话框的“完成”按钮一致。
                let open_ptr: *mut bool = &mut open;
                let mut inner = None;
                let _ = ctx.run(egui::RawInput { events, time: Some(f64::from(frame) * 0.1), ..Default::default() }, |ctx| {
                    inner = window(ctx, "关闭方式", 320.0)
                        .id_salt("close-paths")
                        .fade_in(false)
                        .dismissible(via != Via::EscapeLocked)
                        .open(unsafe { &mut *open_ptr })
                        .show(ctx, |ui| {
                            ui.label("正文");
                            if via == Via::Caller && frame == 3 {
                                unsafe { *open_ptr = false };
                            }
                            frame
                        })
                        .map(|shown| shown.inner);
                    // 两帧之间读到的是更早一帧的位置，必须在本帧内取。
                    if let Some(r) = ctx.read_response(id.with("close")) {
                        close = r.rect;
                    }
                });
                assert_eq!(inner, was_open.then_some(frame), "{via:?}, frame {frame}");
                let closes = matches!(via, Via::Button | Via::Escape | Via::Caller);
                assert_eq!(open, !(closes && frame >= 3), "{via:?}, frame {frame}");
            }
        }
    }

    #[test]
    fn modal_dialog_keeps_tab_focus_inside_its_own_layer() {
        let _env = crate::test_env::TestEnv::new("dlg-tab-lock");
        let ctx = egui::Context::default();
        let layer = egui::LayerId::new(egui::Order::Foreground, egui::Id::new(("dlgwin", "焦点")).with("area"));
        let mut buttons = Vec::new();
        let mut focus = None;
        let mut visited = std::collections::HashSet::new();
        for frame in 0..14 {
            // 焦点从末项绕回首项要多等一帧，所以每次 Tab 后留一个空闲帧再检查。
            let tab = frame > 1 && frame % 2 == 0;
            let events = if tab { key_press(egui::Key::Tab) } else { Vec::new() };
            let _ = ctx.run(egui::RawInput { events, ..Default::default() }, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let _ = ui.button("背景");
                });
                buttons = window(ctx, "焦点", 320.0).fade_in(false).show(ctx, |ui| {
                    vec![ui.button("甲").id, ui.button("乙").id]
                }).unwrap().inner;
                focus = ctx.memory(|m| m.focused()).and_then(|id| ctx.read_response(id));
            });
            if frame > 2 && !tab {
                let focus = focus.as_ref().expect("Tab must land on a control");
                assert_eq!(focus.layer_id, layer, "frame {frame}: focus escaped the modal");
                visited.insert(focus.id);
            }
        }
        assert!(buttons.iter().all(|id| visited.contains(id)));
    }

    #[test]
    fn combo_popup_id_is_the_parent_scoped_salt_id_and_items_run_once_while_open() {
        // 弹层状态、测试和辅助功能都按 `ui.make_persistent_id(salt)` 找弹层；
        // 先把 salt 折成 `Id::new(salt)` 再混入父级会得到另一个 Id。
        fn check<H: std::hash::Hash + Copy>(salt: H) -> egui::Id {
            let ctx = egui::Context::default();
            let mut ids = Vec::new();
            for frame in 0..6 {
                let (mut passes, mut calls) = (0, 0);
                let _ = ctx.run(egui::RawInput::default(), |ctx| {
                    passes += 1;
                    egui::CentralPanel::default().show(ctx, |ui| {
                        ui.push_id("combo parent", |ui| {
                            let expected = ui.make_persistent_id(salt);
                            ids.push(expected);
                            if frame == 1 {
                                ui.memory_mut(|m| m.open_popup(expected));
                            }
                            let owned = String::from("只用一次");
                            combo_box_custom(ui, salt, "当前", 150.0, |ui, close| {
                                calls += 1;
                                drop(owned);
                                assert_eq!(ui.layer_id(), egui::LayerId::new(egui::Order::Tooltip, expected));
                                ui.label("选项");
                                *close = frame == 4;
                            });
                            let open = ui.memory(|m| m.is_popup_open(expected));
                            assert_eq!(open, (1..4).contains(&frame), "frame {frame}");
                        });
                    });
                });
                assert_eq!(calls, if (1..=4).contains(&frame) { passes } else { 0 }, "frame {frame}");
            }
            assert!(ids.iter().all(|id| *id == ids[0]));
            ids[0]
        }
        let _env = crate::test_env::TestEnv::new("combo-popup-id");
        let ids = [check("salt"), check(("salt", 1usize)), check(("salt", 2usize)), check(egui::Id::new("salt"))];
        for (i, id) in ids.iter().enumerate() {
            assert!(!ids[..i].contains(id));
        }
    }

    #[test]
    fn dialog_tabs_arrow_keys_switch_pages_and_tab_reaches_the_form() {
        let ctx = egui::Context::default();
        let mut selected = 1;
        let mut field = String::new();
        for (frame, key) in [None, None, Some(egui::Key::ArrowRight), Some(egui::Key::ArrowRight),
            Some(egui::Key::End), Some(egui::Key::Home), Some(egui::Key::Tab)].into_iter().enumerate()
        {
            let mut input = egui::RawInput::default();
            if let Some(key) = key {
                input.events.push(egui::Event::Key {
                    key, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE,
                });
            }
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let active_id = ui.next_auto_id().with("active_dialog_tab");
                    dialog_tabs(ui, &mut selected, &["数字", "对齐", "字体"]);
                    let edit = ui.text_edit_singleline(&mut field);
                    if frame == 0 { ui.memory_mut(|m| m.request_focus(active_id)); }
                    if key == Some(egui::Key::Tab) { assert!(edit.has_focus()); }
                });
            });
            assert_eq!(selected, [1, 1, 2, 0, 2, 0, 0][frame], "{key:?}");
        }
    }

    #[test]
    fn format_tabs_fit_one_row_at_dialog_width() {
        let ctx = egui::Context::default();
        for ppp in [1.0, 1.5, 2.0] {
            ctx.set_pixels_per_point(ppp);
            let _ = ctx.run(egui::RawInput::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.set_width(520.0);
                    let strip = ui.scope(|ui| {
                        dialog_tabs(ui, &mut 0, &["数字", "对齐", "字体", "边框", "填充", "保护"]);
                    });
                    assert!(strip.response.rect.height() < 45.0, "{ppp}: {:?}", strip.response.rect);
                });
            });
        }
    }

    #[test]
    fn dialog_restores_preferred_width_after_a_temporary_small_viewport() {
        let _env = crate::test_env::TestEnv::new("dialog-restore-width");
        let ctx = egui::Context::default();
        let id = egui::Id::new(("dlgwin", "Responsive"));
        let draw = |width: f32, events| {
            let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(width, 800.0));
            let _ = ctx.run(egui::RawInput {
                screen_rect: Some(screen), events, ..Default::default()
            }, |ctx| {
                window(ctx, "Responsive", 860.0).resizable(true).fade_in(false).show(ctx, |ui| {
                    ui.label("Short body");
                });
            });
            ctx.memory(|m| m.area_rect(id.with("area"))).unwrap()
        };
        let settle = |width| {
            for _ in 0..3 { draw(width, vec![]); }
            draw(width, vec![])
        };
        assert!(settle(520.0).width() <= 508.0);
        let full = settle(1280.0);
        assert!((860.0..=864.0).contains(&full.width()), "{full:?}");
        let start = full.max - Vec2::splat(7.0);
        let end = start - Vec2::new(72.0, 0.0);
        let button = |pos, pressed| egui::Event::PointerButton {
            pos, pressed, button: egui::PointerButton::Primary, modifiers: egui::Modifiers::NONE,
        };
        draw(1280.0, vec![egui::Event::PointerMoved(start)]);
        draw(1280.0, vec![button(start, true)]);
        draw(1280.0, vec![egui::Event::PointerMoved(end)]);
        draw(1280.0, vec![button(end, false)]);
        let resized = settle(1280.0);
        assert!(resized.width() < full.width() - 20.0, "{resized:?}");
        assert!(settle(520.0).width() <= 508.0);
        assert!((settle(1280.0).width() - resized.width()).abs() < 1.0);
    }

    #[test]
    fn opening_fit_respects_scrollbars_viewport_and_reopen() {
        let _env = crate::test_env::TestEnv::new("dialog-opening-fit");
        let ctx = egui::Context::default();
        let draw = |screen: Vec2, content: Vec2| {
            let mut area = Rect::NOTHING;
            let mut room = Vec2::ZERO;
            let _ = ctx.run(egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, screen)),
                ..Default::default()
            }, |ctx| {
                area = window(ctx, "Fit", 360.0).default_size([360.0, 180.0])
                    .fade_in(false).show(ctx, |ui| {
                        room = ui.available_size();
                        ui.allocate_space(content);
                    }).unwrap().response.rect;
            });
            (area, room)
        };
        let wide = Vec2::new(1080.0, 720.0);
        let form = Vec2::new(365.0, 222.0);
        for _ in 0..4 { draw(wide, form); }
        let (normal, room) = draw(wide, form);
        assert!(room.x >= form.x && room.y >= form.y, "{normal:?} {room:?}");
        assert!((normal.center().to_vec2() - wide * 0.5).length() <= 3.0, "{normal:?}");
        let _ = ctx.run(egui::RawInput::default(), |_| {});
        assert_eq!(draw(wide, form).0.size(), normal.size());
        // 大表不能每帧撑大窗口，小屏必须能收回。
        assert_eq!(draw(wide, Vec2::splat(4000.0)).0.width(), normal.width());
        let small = Vec2::new(320.0, 260.0);
        for _ in 0..4 { draw(small, form); }
        assert!(Rect::from_min_size(egui::Pos2::ZERO, small).contains_rect(draw(small, form).0));
        let list = Vec2::new(320.0, 900.0);
        for _ in 0..6 { draw(wide, list); }
        let (tall, room) = draw(wide, list);
        assert!(room.x >= list.x && room.y == 180.0, "{tall:?} {room:?}");
        assert!(tall.width() < normal.width() && tall.height() < normal.height());
        assert!((tall.center().to_vec2() - wide * 0.5).length() <= 3.0, "{tall:?}");
    }

    #[test]
    fn unsized_dialog_footer_is_reachable_on_a_short_viewport() {
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(760.0, 420.0));
        let mut initially_clipped = false;
        let mut reached = false;
        for frame in 0..30 {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                time: Some(frame as f64 / 30.0),
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| {
                let dlg = window(ctx, "格式测试", 560.0).show(ctx, |ui| {
                    for i in 0..20 {
                        let _ = ui.button(format!("选项 {i}"));
                    }
                    let last = secondary_button(ui, "取消");
                    let visible = ui.clip_rect().intersect(screen).contains_rect(last.rect);
                    if frame == 2 {
                        initially_clipped = !visible;
                        last.scroll_to_me(Some(egui::Align::Max));
                    } else if frame > 2 {
                        reached |= visible;
                    }
                }).unwrap();
                if frame > 1 {
                    assert!(screen.contains_rect(dlg.response.rect), "{:?}", dlg.response.rect);
                }
            });
        }
        assert!(initially_clipped && reached);
    }

    #[test]
    fn dialog_long_title_keeps_close_target_and_footer_in_bounds() {
        let _env = crate::test_env::TestEnv::new("dlg-long-title");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(760.0, 420.0));
        let title = "审阅导入的工作表 · ".repeat(20);
        let id = egui::Id::new(("dlgwin_id", "long-test"));
        for frame in 0..4 {
            let raw = egui::RawInput { screen_rect: Some(screen), ..Default::default() };
            let _ = ctx.run(raw, |ctx| {
                window(ctx, title.clone(), 320.0).id_salt("long-test").show(ctx, |ui| {
                    let first = ui.label("导入工作表").rect;
                    footer(ui, |ui| {
                        let cancel = secondary_button(ui, "取消").rect;
                        let _ = primary_button(ui, "确定");
                        if frame > 1 {
                            assert!(cancel.height() >= crate::tokens::dialog::ACTION_MIN[1]);
                            assert!(screen.contains_rect(cancel));
                            let heading = ctx.read_response(id.with("title")).unwrap().rect;
                            let close = ctx.read_response(id.with("close")).unwrap().rect;
                            assert!(heading.right() < close.left());
                            assert!((heading.left() - first.left()).abs() < 2.0);
                        }
                    });
                });
            });
        }
    }

    #[test]
    fn short_dialog_footer_stays_next_to_its_content() {
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1024.0, 768.0));
        for frame in 0..3 {
            let input = egui::RawInput { screen_rect: Some(screen), ..Default::default() };
            let _ = ctx.run(input, |ctx| {
                let dlg = window(ctx, "确认", 360.0).show(ctx, |ui| {
                    let text = ui.label("保存更改？").rect;
                    footer(ui, |ui| {
                        let cancel = secondary_button(ui, "取消").rect;
                        assert!(cancel.top() - text.bottom() < 48.0);
                    });
                }).unwrap();
                if frame > 0 {
                    assert!(dlg.response.rect.height() < 210.0);
                }
            });
        }
    }

    #[test]
    fn spin_delivers_focused_digits_once_and_preserves_click_editing() {
        use egui::{Event, Key};
        let _env = crate::test_env::TestEnv::new("spin-first-digit");
        let ctx = egui::Context::default();
        let mut value = 1.0;
        let mut frame = |events: Vec<Event>, focus: bool| {
            let mut draft = None;
            let mut changed = false;
            let _ = ctx.run(egui::RawInput { events, ..Default::default() }, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let id = ui.next_auto_id();
                    changed |= spin(ui, &mut value, 1.0, 999.0, 1.0, 120.0);
                    if focus {
                        ui.memory_mut(|m| m.request_focus(id));
                    }
                    draft = ctx.data(|d| d.get_temp::<String>(id.with("spin_edit")));
                });
            });
            (draft, value, changed)
        };
        let text = |s: &str| Event::Text(s.into());
        frame(vec![], true);
        frame(vec![], false);
        assert_eq!(frame(vec![text("2")], false), (Some("2".into()), 1.0, false));
        assert_eq!(frame(key_press(Key::Enter), false), (None, 2.0, true));
        frame(vec![], true);
        assert_eq!(frame(vec![text("3"), text("4")], false).0.as_deref(), Some("34"));
        assert_eq!(frame(vec![text("5")], false).0.as_deref(), Some("345"));
        assert_eq!(frame(key_press(Key::Enter), false), (None, 345.0, true));

        let pos = egui::pos2(30.0, 17.0);
        frame(vec![Event::PointerMoved(pos)], false);
        frame(click_at(pos, true), false);
        assert_eq!(frame(click_at(pos, false), false).0.as_deref(), Some("345"));
        assert_eq!(frame(key_press(Key::Escape), false), (None, 345.0, false));
    }

    #[test]
    fn spin_steps_only_the_focused_row_and_respects_its_limit() {
        let ctx = egui::Context::default();
        let mut values = [1.0, 1.0];
        for frame in 0..4 {
            let mut input = egui::RawInput::default();
            if frame >= 2 {
                input.events.push(egui::Event::Key {
                    key: egui::Key::ArrowUp,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                });
            }
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    assert!(!spin(ui, &mut values[0], 0.0, 2.0, 1.0, 64.0));
                    let id = ui.next_auto_id();
                    let changed = spin(ui, &mut values[1], 0.0, 2.0, 1.0, 64.0);
                    if frame == 0 {
                        ui.memory_mut(|m| m.request_focus(id));
                    }
                    assert_eq!(changed, frame == 2);
                });
            });
        }
        assert_eq!(values, [1.0, 2.0]);
    }

    #[test]
    fn disabled_has_no_background() {
        assert_eq!(state_bg(false, false, true, true, false), Color32::TRANSPARENT);
        assert_eq!(state_bg(false, true, true, true, true), Color32::TRANSPARENT);
    }

    #[test]
    fn pressed_beats_hover_and_checked_beats_hover() {
        let light = crate::theme::palette_for(crate::theme::AppTheme::Light);
        assert_eq!(state_bg(true, false, true, true, false), light.pressed);
        assert_eq!(state_bg(true, true, true, false, false), light.pressed);
        assert_eq!(state_bg(true, false, true, false, false), light.hover);
        assert_eq!(state_bg(true, false, false, false, false), Color32::TRANSPARENT);
    }

    #[test]
    fn text_toggle_renders_real_bold_and_italic_without_double_draw_ghosting() {
        let ctx = egui::Context::default();
        let out = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.horizontal(|ui| {
                    text_toggle(ui, "B", false, "", true, false, false);
                    text_toggle(ui, "I", false, "", false, true, false);
                    text_toggle(ui, "U", false, "", false, false, true);
                });
            });
        });
        let b_shapes = out
            .shapes
            .iter()
            .filter(|s| matches!(&s.shape, egui::Shape::Text(t) if t.galley.text() == "B"))
            .count();
        assert_eq!(b_shapes, 1, "Bold 'B' must render in a single pass without 0.55px double-draw");
        // Without ui-italic installed, Italic 'I' renders a crisp 3-segment vector italic glyph
        let i_text = out
            .shapes
            .iter()
            .filter(|s| matches!(&s.shape, egui::Shape::Text(t) if t.galley.text() == "I"))
            .count();
        assert_eq!(i_text, 0, "Without ui-italic font, 'I' should draw vector italic segments");
        let lines = out
            .shapes
            .iter()
            .filter(|s| matches!(&s.shape, egui::Shape::LineSegment { .. }))
            .count();
        assert!(lines >= 4, "Expected 3 italic 'I' vector segments + 1 underline segment, got {lines}");
    }

    #[test]
    fn brand_logo_renders_across_sizes_and_themes() {
        // Verify Fusion B gradient evaluator endpoints match SVG palette (indigo-blue C -> cyan-emerald cells)
        let c_top = brand_to_color32(brand_eval_c_rgb(30.0, 40.0));
        let c_bot = brand_to_color32(brand_eval_c_rgb(95.0, 206.0));
        let r_tr = brand_to_color32(brand_eval_r_rgb(150.0, 35.0));
        let r_br = brand_to_color32(brand_eval_r_rgb(215.0, 215.0));
        assert!(c_top.b() > 200 && c_top.r() > 70, "C top should be indigo-blue, got {c_top:?}");
        assert!(c_bot.b() > 200 && c_bot.g() > 170, "C bottom should flow to cyan, got {c_bot:?}");
        assert!(r_tr.g() > 150 && r_tr.b() > 180, "TR cell should be cyan-teal, got {r_tr:?}");
        assert!(r_br.g() > 200, "BR cell should be vivid mint-emerald, got {r_br:?}");

        for dark in [false, true] {
            let ctx = egui::Context::default();
            ctx.set_visuals(if dark { egui::Visuals::dark() } else { egui::Visuals::light() });
            let out = ctx.run(egui::RawInput::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let p = ui.painter();
                    for side in [0.0, 4.0, 15.0, 18.0, 20.0, 36.0, 128.0] {
                        let r = Rect::from_min_size(egui::pos2(10.0, 10.0), Vec2::splat(side));
                        draw_brand_logo(p, r);
                    }
                });
            });
            let vector_meshes: Vec<_> = out
                .shapes
                .iter()
                .filter_map(|s| match &s.shape {
                    egui::Shape::Mesh(m) if m.texture_id == egui::TextureId::Managed(0) && !m.indices.is_empty() => Some(m),
                    _ => None,
                })
                .collect();
            assert!(
                vector_meshes.len() >= 5,
                "expected >= 5 pure-vector gradient meshes for sides >= 6.0 (dark={dark}), got {}",
                vector_meshes.len()
            );
            assert!(
                vector_meshes.iter().all(|m| m.vertices.iter().any(|v| v.color == Color32::TRANSPARENT)),
                "each logo mesh should include zero-halo transparent feather ring"
            );
        }
    }

    #[test]
    fn lerp_color_preserves_endpoints_and_transparent_rgb() {
        let target = Color32::from_rgb(238, 242, 247);
        let accent = Color32::from_rgb(33, 115, 70);
        // Exact endpoint equality (including NaN / out-of-range guards)
        assert_eq!(lerp_color(Color32::TRANSPARENT, target, 0.0), Color32::TRANSPARENT);
        assert_eq!(lerp_color(Color32::TRANSPARENT, target, 0.0005), Color32::TRANSPARENT);
        assert_eq!(lerp_color(Color32::TRANSPARENT, target, f32::NAN), Color32::TRANSPARENT);
        assert_eq!(lerp_color(Color32::TRANSPARENT, target, -1.0), Color32::TRANSPARENT);
        assert_eq!(lerp_color(Color32::TRANSPARENT, target, 1.0), target);
        assert_eq!(lerp_color(Color32::TRANSPARENT, target, 0.9995), target);
        assert_eq!(lerp_color(Color32::TRANSPARENT, target, 2.0), target);
        assert_eq!(lerp_color(target, accent, 0.0), target);
        assert_eq!(lerp_color(target, accent, 1.0), accent);

        // Gamma-space premultiplied fade commutes with egui's Color32::blend (dst * (1 - a) + src):
        // fading in from or out to TRANSPARENT stays strictly between backdrop and target
        // (never dark-fringing through black and never over-brightening to white).
        let backdrop = Color32::from_rgb(223, 229, 238);
        let mid_in = lerp_color(Color32::TRANSPARENT, target, 0.5);
        assert!((120..=135).contains(&mid_in.a()), "expected ~50% alpha, got {}", mid_in.a());
        assert!(
            mid_in.r() <= mid_in.a() && mid_in.g() <= mid_in.a() && mid_in.b() <= mid_in.a(),
            "gamma-premultiplied channels must never exceed alpha: {mid_in:?}"
        );
        let comp_in = backdrop.blend(mid_in);
        let exp_mid = backdrop.lerp_to_gamma(target, 0.5);
        assert!(
            comp_in.r().abs_diff(exp_mid.r()) <= 2
                && comp_in.g().abs_diff(exp_mid.g()) <= 2
                && comp_in.b().abs_diff(exp_mid.b()) <= 2,
            "composited TRANSPARENT -> target midpoint mismatch: got {comp_in:?} vs {exp_mid:?}"
        );

        let mid_out = lerp_color(accent, Color32::TRANSPARENT, 0.5);
        assert!((120..=135).contains(&mid_out.a()), "expected ~50% alpha, got {}", mid_out.a());
        assert!(
            mid_out.r() <= mid_out.a() && mid_out.g() <= mid_out.a() && mid_out.b() <= mid_out.a(),
            "gamma-premultiplied channels must never exceed alpha: {mid_out:?}"
        );
        let comp_out = backdrop.blend(mid_out);
        let exp_out = accent.lerp_to_gamma(backdrop, 0.5);
        assert!(
            comp_out.r().abs_diff(exp_out.r()) <= 2
                && comp_out.g().abs_diff(exp_out.g()) <= 2
                && comp_out.b().abs_diff(exp_out.b()) <= 2,
            "composited source -> TRANSPARENT midpoint mismatch: got {comp_out:?} vs {exp_out:?}"
        );
    }

    #[test]
    fn lerp_color_transparent_fade_never_overbrightens_across_all_themes() {
        let assert_channel_bounded = |ch: u8, a: u8, b: u8, ctx: &str| {
            let lo = a.min(b).saturating_sub(1);
            let hi = a.max(b).saturating_add(1);
            assert!(
                (lo..=hi).contains(&ch),
                "{ctx}: composited channel {ch} escaped [{lo}, {hi}] (endpoints {a}, {b})"
            );
        };
        for theme in [
            crate::theme::AppTheme::Light,
            crate::theme::AppTheme::EyeCare,
            crate::theme::AppTheme::Dark,
            crate::theme::AppTheme::HighContrast,
        ] {
            let pal = crate::theme::palette_for(theme);
            let rail_hover = lerp_color(pal.title_bg, pal.page_bg, 0.55);
            let pairs = [
                ("home_rail", pal.title_bg, rail_hover),
                ("card_hover", pal.card_bg, pal.hover),
                ("page_hover", pal.page_bg, pal.hover_on_page),
                ("title_tab", pal.title_bg, lerp_color(pal.title_bg, pal.page_bg, 0.62)),
            ];
            for (name, bg, target) in pairs {
                for step in 0..=100 {
                    let t = step as f32 / 100.0;
                    for (dir, fg) in [
                        ("in", lerp_color(Color32::TRANSPARENT, target, t)),
                        ("out", lerp_color(target, Color32::TRANSPARENT, t)),
                    ] {
                        assert!(
                            fg.r() <= fg.a() && fg.g() <= fg.a() && fg.b() <= fg.a(),
                            "{theme:?}/{name}/{dir} t={t:.2}: non-gamma-premultiplied {fg:?}"
                        );
                        let out = bg.blend(fg);
                        let label = format!("{theme:?}/{name}/{dir} t={t:.2}");
                        assert_channel_bounded(out.r(), bg.r(), target.r(), &label);
                        assert_channel_bounded(out.g(), bg.g(), target.g(), &label);
                        assert_channel_bounded(out.b(), bg.b(), target.b(), &label);
                    }
                }
            }

            // Nested semi-transparent -> opaque interpolation (used by tab drag lift & split controls)
            let tab_hover = lerp_color(pal.title_bg, pal.page_bg, 0.62);
            let lifted = lerp_color(tab_hover, pal.page_bg, 0.82);
            let hover_mid = lerp_color(Color32::TRANSPARENT, tab_hover, 0.5);
            let nested = lerp_color(hover_mid, lifted, 0.5);
            assert!(nested.r() <= nested.a() && nested.g() <= nested.a() && nested.b() <= nested.a());
            let nested_out = pal.title_bg.blend(nested);
            let base_out = pal.title_bg.blend(hover_mid);
            assert_channel_bounded(nested_out.r(), base_out.r(), lifted.r(), "nested_r");
            assert_channel_bounded(nested_out.g(), base_out.g(), lifted.g(), "nested_g");
            assert_channel_bounded(nested_out.b(), base_out.b(), lifted.b(), "nested_b");
        }
    }

    #[test]
    fn anim_hover_and_toggle_reach_exact_endpoints_and_high_contrast_is_instant() {
        let orig = crate::theme::current_theme();
        crate::theme::set_current_theme(crate::theme::AppTheme::Light);

        let ctx = egui::Context::default();
        let hov_id = egui::Id::new("test_anim_hover");
        let tog_id = egui::Id::new("test_anim_toggle");
        let run_step = |t: f64, active: bool| -> (f32, f32) {
            let mut hv = 0.0;
            let mut tg = 0.0;
            let _ = ctx.run(
                egui::RawInput {
                    time: Some(t),
                    ..Default::default()
                },
                |ctx| {
                    hv = anim_hover(ctx, hov_id, active);
                    tg = anim_toggle(ctx, tog_id, active);
                },
            );
            (hv, tg)
        };

        // Initialized at rest -> exact 0.0
        assert_eq!(run_step(1.0, false), (0.0, 0.0));
        // Mid-transition at +50ms -> strictly between 0 and 1
        let (hv_mid, tg_mid) = run_step(1.05, true);
        assert!(hv_mid > 0.0 && hv_mid < 1.0, "hover mid={hv_mid}");
        assert!(tg_mid > 0.0 && tg_mid < 1.0, "toggle mid={tg_mid}");
        // Settled well past 140ms -> exact 1.0
        assert_eq!(run_step(1.30, true), (1.0, 1.0));
        // Fade back out -> settles to exact 0.0
        let (hv_out, tg_out) = run_step(1.35, false);
        assert!(hv_out > 0.0 && hv_out < 1.0, "hover out={hv_out}");
        assert!(tg_out > 0.0 && tg_out < 1.0, "toggle out={tg_out}");
        assert_eq!(run_step(1.60, false), (0.0, 0.0));

        // HighContrast snaps immediately without muddy intermediate alpha
        crate::theme::set_current_theme(crate::theme::AppTheme::HighContrast);
        assert_eq!(run_step(1.61, true), (1.0, 1.0));
        assert_eq!(run_step(1.62, false), (0.0, 0.0));

        crate::theme::set_current_theme(orig);
    }

    #[test]
    fn anim_enter_settles_cleanly_and_snaps_on_static_frames() {
        let orig = crate::theme::current_theme();
        crate::theme::set_current_theme(crate::theme::AppTheme::Light);

        // 1. Static single-frame harness (`RawInput::default()`, pass == 0) snaps immediately to 1.0
        let static_ctx = egui::Context::default();
        let mut static_val = 0.0;
        let _ = static_ctx.run(egui::RawInput::default(), |ctx| {
            static_val = anim_enter(ctx, egui::Id::new("static_enter"));
        });
        assert_eq!(static_val, 1.0, "static single-frame test must land crisp at 1.0");

        // 2. Real advancing time (opened after boot pass 0) eases smoothly 0.0 -> (0..1) -> 1.0 and stops repainting
        let ctx = egui::Context::default();
        let _ = ctx.run(egui::RawInput { time: Some(1.0), ..Default::default() }, |_| {});
        let eid = egui::Id::new("live_enter");
        let step = |t: f64| -> (f32, bool) {
            let mut val = 0.0;
            let out = ctx.run(
                egui::RawInput {
                    time: Some(t),
                    ..Default::default()
                },
                |ctx| {
                    val = anim_enter(ctx, eid);
                },
            );
            let repaint = out.viewport_output[&egui::ViewportId::ROOT].repaint_delay.is_zero();
            (val, repaint)
        };
        let (v0, rep0) = step(2.0);
        assert_eq!(v0, 0.0);
        assert!(rep0, "opening frame should request repaint to animate");
        let (v1, rep1) = step(2.04);
        assert!(v1 > 0.0 && v1 < 1.0, "mid entrance should ease smoothly: {v1}");
        assert!(rep1, "mid entrance should continue repainting");
        let (v2, _) = step(2.20);
        assert_eq!(v2, 1.0, "entrance must settle at exact 1.0");
        // Drain egui's single trailing pass from prior request_repaint(), then verify 0 idle repaints.
        let (v3, _) = step(2.25);
        assert_eq!(v3, 1.0);
        let (v4, rep4) = step(2.30);
        assert_eq!(v4, 1.0);
        assert!(!rep4, "settled entrance must not request idle repaints");

        // 3. Frozen clock (`dt == 0.0`) settles cleanly to 1.0
        let fid = egui::Id::new("frozen_enter");
        let _ = ctx.run(egui::RawInput { time: Some(3.0), ..Default::default() }, |ctx| {
            let _ = anim_enter(ctx, fid);
        });
        let mut frozen_val = 0.0;
        let _ = ctx.run(egui::RawInput { time: Some(3.0), ..Default::default() }, |ctx| {
            frozen_val = anim_enter(ctx, fid);
        });
        assert_eq!(frozen_val, 1.0, "zero-dt repeated frame must settle to 1.0");

        // 4. HighContrast always lands immediately at 1.0
        crate::theme::set_current_theme(crate::theme::AppTheme::HighContrast);
        let (vhc, rephc) = step(5.0);
        assert_eq!(vhc, 1.0);
        assert!(!rephc);

        crate::theme::set_current_theme(orig);
    }

    #[test]
    fn side_panel_card_preserves_clip_margin_for_edge_hover_stroke() {
        let _env = crate::test_env::TestEnv::new("panel-hover-clip");
        let ctx = egui::Context::default();
        let mut tab = Rect::NOTHING;
        for (frame, padding) in [10, 10, 0].into_iter().enumerate() {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1280.0, 800.0))),
                time: Some(frame as f64 + 1.0),
                events: if frame == 1 {
                    vec![egui::Event::PointerMoved(tab.center())]
                } else {
                    vec![]
                },
                ..Default::default()
            };
            let output = ctx.run(input, |ctx| {
                side_panel_card("edge_hover_clip", 296.0, 260.0..=380.0)
                    .inner_margin(egui::Margin::same(padding))
                    .show(ctx, |ui, _| {
                        let bounds = ui.max_rect();
                        if padding == 0 {
                            assert!(bounds.contains_rect(ui.clip_rect()));
                        } else {
                            assert!(ui.clip_rect().left() < bounds.left());
                        }
                        ui.horizontal(|ui| {
                            let response = ui.selectable_label(true, "Edge");
                            tab = response.rect;
                            if frame == 1 {
                                assert!(response.hovered());
                            }
                        });
                    });
                egui::CentralPanel::default().show(ctx, |_| {});
            });
            if frame == 1 {
                let (stroke, clip) = output.shapes.iter().find_map(|paint| {
                    if let egui::Shape::Rect(r) = &paint.shape
                        && r.rect.contains(tab.center()) && r.rect.width() < tab.width() + 10.0
                    {
                        Some((r.rect, paint.clip_rect))
                    } else {
                        None
                    }
                }).expect("hovered tab must be painted");
                assert!(clip.contains_rect(stroke), "clip={clip:?} tab={stroke:?}");
            }
        }
    }

    #[test]
    fn side_panel_card_locks_width_and_resizes_narrower_without_snapback() {
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1280.0, 800.0));
        let mut last_rect = egui::Rect::NOTHING;
        let run_frame = |events: Vec<egui::Event>, out_rect: &mut egui::Rect| {
            let raw = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                let resp = side_panel_card("unit_test_side_panel_card", 340.0, 240.0..=500.0)
                    .show(ctx, |ui, inner_w| {
                        // 故意在内部塞入一行超长标签与宽控件，验证不会把侧边栏反推撑宽
                        ui.horizontal(|ui| {
                            ui.set_width(inner_w);
                            ui.label("这是一段刻意很长很长用来检验防撑宽与防回弹宽锁的标题文字");
                        });
                    });
                *out_rect = resp.response.rect;
                egui::CentralPanel::default().show(ctx, |_| {});
            });
        };

        for _ in 0..4 {
            run_frame(vec![], &mut last_rect);
        }
        let w_initial = last_rect.width();
        assert!(
            (w_initial - 340.0).abs() <= 2.0,
            "侧边栏初始宽度应稳定在 340px 附近，不应被子控件撑宽：w={w_initial:.1}"
        );

        // 拖动左边缘向右收缩 70px（340 -> ~270）
        let edge_x = last_rect.left();
        let edge_y = last_rect.center().y;
        run_frame(
            vec![
                egui::Event::PointerMoved(egui::pos2(edge_x, edge_y)),
                egui::Event::PointerButton {
                    pos: egui::pos2(edge_x, edge_y),
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            &mut last_rect,
        );
        for step in 1..=5 {
            let x = edge_x + 14.0 * step as f32;
            run_frame(vec![egui::Event::PointerMoved(egui::pos2(x, edge_y))], &mut last_rect);
        }
        run_frame(
            vec![egui::Event::PointerButton {
                pos: egui::pos2(edge_x + 70.0, edge_y),
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
            &mut last_rect,
        );
        let w_after_drag = last_rect.width();
        assert!(
            w_after_drag < w_initial - 40.0,
            "向右拖动收缩后宽度应明显变窄：before={w_initial:.1}, after={w_after_drag:.1}"
        );

        // 松手后连续跑多帧空闲帧，验证绝不会回弹变宽或逐帧向左漂移
        for _ in 0..8 {
            run_frame(vec![], &mut last_rect);
        }
        assert!(
            (last_rect.width() - w_after_drag).abs() <= 1.5,
            "松手后侧边栏宽度不得回弹或漂移：after_drag={w_after_drag:.1}, settled={:.1}",
            last_rect.width()
        );
    }

    #[test]
    fn filter_list_box_scrolls_across_full_width_and_supports_search() {
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1024.0, 768.0));
        let items: Vec<(String, String)> = (0..60)
            .map(|i| (format!("k{i}"), format!("2021/{}/1", (i % 12) + 1)))
            .collect();
        let mut selected: std::collections::HashSet<String> =
            items.iter().map(|(k, _)| k.clone()).collect();
        let mut search = String::new();

        let mut run_frame =
            |events: Vec<egui::Event>, search_ref: &mut String| -> (FilterListOutcome, egui::Rect) {
                let mut out = FilterListOutcome::default();
                let mut rect = egui::Rect::NOTHING;
                let raw = egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                };
                let _ = ctx.run(raw, |ctx| {
                    let area = egui::Area::new(egui::Id::new("test_filter_list_box_area"))
                        .fixed_pos(egui::pos2(100.0, 80.0))
                        .show(ctx, |ui| {
                            egui::Frame::popup(ui.style()).show(ui, |ui| {
                                ui.set_width(260.0);
                                out = filter_list_box(
                                    ui,
                                    FilterListConfig {
                                        scroll_salt: "test_flb_scroll",
                                        width: 260.0,
                                        list_height: 180.0,
                                        search_hint: "搜索…",
                                        empty_text: "无匹配项",
                                        row_height: 22.0,
                                    },
                                    search_ref,
                                    &items,
                                    |(k, _)| k.as_str(),
                                    |(_, l)| l.as_str(),
                                    |(_, l), q| q.is_empty() || l.contains(q.trim()),
                                    &mut selected,
                                );
                            });
                        });
                    rect = area.response.rect;
                });
                (out, rect)
            };

        let mut last_out = FilterListOutcome::default();
        let mut area_rect = egui::Rect::NOTHING;
        for _ in 0..3 {
            (last_out, area_rect) = run_frame(vec![], &mut search);
        }
        assert_eq!(last_out.matched_count, 60);

        // 指针停在列表框右侧 80% 空白处滚动滚轮，必须真正滚下去
        let right_pos = egui::pos2(
            area_rect.left() + area_rect.width() * 0.80,
            area_rect.top() + area_rect.height() * 0.65,
        );
        let _ = run_frame(vec![egui::Event::PointerMoved(right_pos)], &mut search);
        for _ in 0..5 {
            (last_out, _) = run_frame(
                vec![
                    egui::Event::PointerMoved(right_pos),
                    egui::Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Point,
                        delta: Vec2::new(0.0, -100.0),
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                &mut search,
            );
        }
        for _ in 0..4 {
            (last_out, _) = run_frame(vec![], &mut search);
        }
        assert!(
            last_out.scroll_y > 60.0,
            "filter_list_box 右侧空白处滚动滚轮必须生效：scroll_y={:.1}",
            last_out.scroll_y
        );

        // 搜索过滤与空结果态校验
        search = "2021/12/1".into();
        (last_out, _) = run_frame(vec![], &mut search);
        assert_eq!(last_out.matched_count, 5);

        search = "__no_such_item__".into();
        (last_out, _) = run_frame(vec![], &mut search);
        assert_eq!(last_out.matched_count, 0);
        assert_eq!(last_out.scroll_y, 0.0);
    }

    #[test]
    fn checklist_row_hover_action_only_shows_on_hovered_row_and_isolates_clicks() {
        let _env = crate::test_env::TestEnv::new("ui-kit-checklist-hover-only");
        fn find_text_rect(
            shapes: &[egui::epaint::Shape],
            needle: &str,
            out: &mut Option<egui::Rect>,
        ) {
            for s in shapes {
                match s {
                    egui::epaint::Shape::Text(ts) => {
                        if ts.galley.job.text == needle && out.is_none() {
                            *out = Some(ts.visual_bounding_rect());
                        }
                    }
                    egui::epaint::Shape::Vec(inner) => find_text_rect(inner, needle, out),
                    _ => {}
                }
            }
        }
        let locate = |out: &egui::FullOutput, needle: &str| -> Option<egui::Rect> {
            let mut found = None;
            for clipped in &out.shapes {
                find_text_rect(std::slice::from_ref(&clipped.shape), needle, &mut found);
                if found.is_some() {
                    break;
                }
            }
            found
        };

        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(800.0, 600.0));
        let mut results = [ChecklistRowResult::default(); 2];
        let mut scroll_y = 0.0f32;
        let run = |events: Vec<egui::Event>,
                   results: &mut [ChecklistRowResult; 2],
                   scroll_y: &mut f32|
         -> egui::FullOutput {
            *results = [ChecklistRowResult::default(); 2];
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::Area::new(egui::Id::new("checklist_hover_action_area"))
                        .fixed_pos(egui::pos2(60.0, 60.0))
                        .show(ctx, |ui| {
                            egui::Frame::popup(ui.style()).show(ui, |ui| {
                                ui.set_width(250.0);
                                let action = ChecklistHoverAction {
                                    label: "仅筛选此项",
                                    tooltip: "仅筛选此项并立即应用",
                                };
                                let sc = egui::ScrollArea::vertical()
                                    .id_salt("checklist_hover_scroll")
                                    .max_height(100.0)
                                    .auto_shrink([false, false])
                                    .show(ui, |ui| {
                                        results[0] = checklist_row_with_hover_action(
                                            ui,
                                            ("row", 0usize),
                                            "华东",
                                            Some("12"),
                                            true,
                                            false,
                                            20.0,
                                            Some(action),
                                        );
                                        results[1] = checklist_row_with_hover_action(
                                            ui,
                                            ("row", 1usize),
                                            "华南",
                                            Some("5"),
                                            true,
                                            false,
                                            20.0,
                                            Some(action),
                                        );
                                        for i in 2..15usize {
                                            let _ = checklist_row_with_hover_action(
                                                ui,
                                                ("row", i),
                                                &format!("项{i}"),
                                                Some("1"),
                                                true,
                                                false,
                                                20.0,
                                                Some(action),
                                            );
                                        }
                                    });
                                *scroll_y = sc.state.offset.y;
                            });
                        });
                },
            )
        };

        // 1. Initial frames with no pointer hover: 「仅筛选此项」 must NOT render; counts must render.
        let _ = run(vec![], &mut results, &mut scroll_y);
        let out_idle = run(vec![], &mut results, &mut scroll_y);
        assert!(locate(&out_idle, "仅筛选此项").is_none(), "must stay hidden when not hovered");
        assert!(locate(&out_idle, "12").is_some());
        assert!(locate(&out_idle, "5").is_some());
        let row1_rect = locate(&out_idle, "华南").expect("row 1 label");

        // 2. Hover row 1 -> 「仅筛选此项」 appears on row 1 and replaces its count "5", while row 0 keeps "12".
        let out_hov = run(
            vec![egui::Event::PointerMoved(row1_rect.center())],
            &mut results,
            &mut scroll_y,
        );
        let only_rect = locate(&out_hov, "仅筛选此项").expect("hovering row 1 must reveal 仅筛选此项");
        assert!((only_rect.center().y - row1_rect.center().y).abs() <= 6.0);
        assert!(locate(&out_hov, "12").is_some(), "unhovered row 0 must keep its count");
        assert!(locate(&out_hov, "5").is_none(), "hovered row 1 count must yield to 仅筛选此项");

        // 3. Click 「仅筛选此项」 -> fires action_clicked only (never toggles checkbox).
        let p_only = only_rect.center();
        let _ = run(vec![egui::Event::PointerMoved(p_only)], &mut results, &mut scroll_y);
        let _ = run(
            vec![egui::Event::PointerButton {
                pos: p_only,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
            &mut results,
            &mut scroll_y,
        );
        let _ = run(
            vec![egui::Event::PointerButton {
                pos: p_only,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
            &mut results,
            &mut scroll_y,
        );
        assert!(results[1].action_clicked);
        assert!(!results[1].toggled);
        assert!(!results[0].action_clicked && !results[0].toggled);

        // 4. Click row 1 label/checkbox area -> toggles checkbox only (never fires action_clicked).
        let p_label = row1_rect.center();
        let _ = run(vec![egui::Event::PointerMoved(p_label)], &mut results, &mut scroll_y);
        let _ = run(
            vec![egui::Event::PointerButton {
                pos: p_label,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
            &mut results,
            &mut scroll_y,
        );
        let _ = run(
            vec![egui::Event::PointerButton {
                pos: p_label,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
            &mut results,
            &mut scroll_y,
        );
        assert!(results[1].toggled);
        assert!(!results[1].action_clicked);

        // 5. Mouse wheel over 「仅筛选此项」 still scrolls the list smoothly.
        for _ in 0..4 {
            let _ = run(
                vec![
                    egui::Event::PointerMoved(p_only),
                    egui::Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Point,
                        delta: Vec2::new(0.0, -80.0),
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                &mut results,
                &mut scroll_y,
            );
        }
        for _ in 0..3 {
            let _ = run(vec![], &mut results, &mut scroll_y);
        }
        assert!(scroll_y > 10.0, "wheel over hover action must still scroll: {scroll_y}");

        // 6. Move pointer outside -> 「仅筛选此项」 disappears again.
        let out_away = run(
            vec![egui::Event::PointerMoved(egui::pos2(5.0, 5.0))],
            &mut results,
            &mut scroll_y,
        );
        assert!(locate(&out_away, "仅筛选此项").is_none());
    }

    #[test]
    fn text_input_and_password_input_right_click_paste_copy_cut_select_all() {
        fn find_text_center(
            shapes: &[egui::epaint::Shape],
            needle: &str,
            out: &mut Option<egui::Pos2>,
        ) {
            for s in shapes {
                match s {
                    egui::epaint::Shape::Text(ts) => {
                        if ts.galley.job.text == needle && out.is_none() {
                            *out = Some(ts.visual_bounding_rect().center());
                        }
                    }
                    egui::epaint::Shape::Vec(inner) => find_text_center(inner, needle, out),
                    _ => {}
                }
            }
        }

        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(800.0, 600.0));
        let mut url = String::new();
        let mut api_key = String::new();
        let mut url_rect = egui::Rect::NOTHING;
        let mut pw_rect = egui::Rect::NOTHING;
        let mut url_changed_any = false;
        let mut pw_changed_any = false;

        let run_step = |events: Vec<egui::Event>,
                        url: &mut String,
                        api_key: &mut String,
                        url_rect: &mut egui::Rect,
                        pw_rect: &mut egui::Rect,
                        url_changed_any: &mut bool,
                        pw_changed_any: &mut bool|
         -> egui::FullOutput {
            let raw = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            ctx.run(raw, |ctx| {
                window(ctx, "设置测试", 360.0).show(ctx, |ui| {
                    let r1 = text_input(ui, url, "接口地址");
                    *url_rect = r1.rect;
                    *url_changed_any |= r1.changed();
                    ui.add_space(6.0);
                    let r2 = password_input(ui, "test_api_key_pw", api_key, "API Key");
                    *pw_rect = r2.rect;
                    *pw_changed_any |= r2.changed();
                });
            })
        };

        for _ in 0..3 {
            let _ = run_step(
                vec![],
                &mut url,
                &mut api_key,
                &mut url_rect,
                &mut pw_rect,
                &mut url_changed_any,
                &mut pw_changed_any,
            );
        }

        // 1) 右键 text_input -> 粘贴（剔除 \r\n 并触发 changed）
        crate::clipboard::set_test_clipboard("https://example.com/v1\r\n");
        let mut menu_out = None;
        for pressed in [true, false] {
            menu_out = Some(run_step(
                vec![
                    egui::Event::PointerMoved(url_rect.center()),
                    egui::Event::PointerButton {
                        pos: url_rect.center(),
                        button: egui::PointerButton::Secondary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                &mut url,
                &mut api_key,
                &mut url_rect,
                &mut pw_rect,
                &mut url_changed_any,
                &mut pw_changed_any,
            ));
        }
        let mut paste_pos = None;
        for cs in &menu_out.unwrap().shapes {
            find_text_center(std::slice::from_ref(&cs.shape), "粘贴", &mut paste_pos);
        }
        let paste_pos = paste_pos.expect("text_input 右键菜单应包含粘贴");
        for pressed in [true, false] {
            let _ = run_step(
                vec![
                    egui::Event::PointerMoved(paste_pos),
                    egui::Event::PointerButton {
                        pos: paste_pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                &mut url,
                &mut api_key,
                &mut url_rect,
                &mut pw_rect,
                &mut url_changed_any,
                &mut pw_changed_any,
            );
        }
        assert_eq!(url, "https://example.com/v1");
        assert!(url_changed_any, "右键粘贴必须标记 response.changed()");
        let _ = run_step(
            vec![],
            &mut url,
            &mut api_key,
            &mut url_rect,
            &mut pw_rect,
            &mut url_changed_any,
            &mut pw_changed_any,
        );

        // 2) 全选 + 剪切：应把文本写入剪贴板命令并清空输入框
        let mut menu_out = None;
        for pressed in [true, false] {
            menu_out = Some(run_step(
                vec![
                    egui::Event::PointerMoved(url_rect.center()),
                    egui::Event::PointerButton {
                        pos: url_rect.center(),
                        button: egui::PointerButton::Secondary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                &mut url,
                &mut api_key,
                &mut url_rect,
                &mut pw_rect,
                &mut url_changed_any,
                &mut pw_changed_any,
            ));
        }
        let mut sel_all_pos = None;
        for cs in &menu_out.unwrap().shapes {
            find_text_center(std::slice::from_ref(&cs.shape), "全选", &mut sel_all_pos);
        }
        let sel_all_pos = sel_all_pos.expect("应显示全选");
        for pressed in [true, false] {
            let _ = run_step(
                vec![
                    egui::Event::PointerMoved(sel_all_pos),
                    egui::Event::PointerButton {
                        pos: sel_all_pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                &mut url,
                &mut api_key,
                &mut url_rect,
                &mut pw_rect,
                &mut url_changed_any,
                &mut pw_changed_any,
            );
        }
        let _ = run_step(
            vec![],
            &mut url,
            &mut api_key,
            &mut url_rect,
            &mut pw_rect,
            &mut url_changed_any,
            &mut pw_changed_any,
        );
        let mut menu_out = None;
        for pressed in [true, false] {
            menu_out = Some(run_step(
                vec![
                    egui::Event::PointerMoved(url_rect.center()),
                    egui::Event::PointerButton {
                        pos: url_rect.center(),
                        button: egui::PointerButton::Secondary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                &mut url,
                &mut api_key,
                &mut url_rect,
                &mut pw_rect,
                &mut url_changed_any,
                &mut pw_changed_any,
            ));
        }
        let mut cut_pos = None;
        for cs in &menu_out.unwrap().shapes {
            find_text_center(std::slice::from_ref(&cs.shape), "剪切", &mut cut_pos);
        }
        let cut_pos = cut_pos.expect("应显示剪切");
        let mut copied_cmd = None;
        for pressed in [true, false] {
            let out = run_step(
                vec![
                    egui::Event::PointerMoved(cut_pos),
                    egui::Event::PointerButton {
                        pos: cut_pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                &mut url,
                &mut api_key,
                &mut url_rect,
                &mut pw_rect,
                &mut url_changed_any,
                &mut pw_changed_any,
            );
            for cmd in &out.platform_output.commands {
                if let egui::OutputCommand::CopyText(s) = cmd {
                    copied_cmd = Some(s.clone());
                }
            }
        }
        assert_eq!(copied_cmd.as_deref(), Some("https://example.com/v1"));
        assert!(url.is_empty(), "全选后右键剪切应清空输入框");
        let _ = run_step(
            vec![],
            &mut url,
            &mut api_key,
            &mut url_rect,
            &mut pw_rect,
            &mut url_changed_any,
            &mut pw_changed_any,
        );

        // 3) 密文 password_input 右键粘贴可用，且密文态下复制不得泄露密钥
        crate::clipboard::set_test_clipboard("sk-secret-key\n");
        let pw_click = egui::pos2(pw_rect.left() + 40.0, pw_rect.center().y);
        let mut menu_out = None;
        for pressed in [true, false] {
            menu_out = Some(run_step(
                vec![
                    egui::Event::PointerMoved(pw_click),
                    egui::Event::PointerButton {
                        pos: pw_click,
                        button: egui::PointerButton::Secondary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                &mut url,
                &mut api_key,
                &mut url_rect,
                &mut pw_rect,
                &mut url_changed_any,
                &mut pw_changed_any,
            ));
        }
        let mut pw_paste_pos = None;
        for cs in &menu_out.unwrap().shapes {
            find_text_center(std::slice::from_ref(&cs.shape), "粘贴", &mut pw_paste_pos);
        }
        let pw_paste_pos = pw_paste_pos.expect("password_input 右键菜单应包含粘贴");
        for pressed in [true, false] {
            let _ = run_step(
                vec![
                    egui::Event::PointerMoved(pw_paste_pos),
                    egui::Event::PointerButton {
                        pos: pw_paste_pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                &mut url,
                &mut api_key,
                &mut url_rect,
                &mut pw_rect,
                &mut url_changed_any,
                &mut pw_changed_any,
            );
        }
        assert_eq!(api_key, "sk-secret-key");
        assert!(pw_changed_any, "密文框右键粘贴必须标记 response.changed()");
        let _ = run_step(
            vec![],
            &mut url,
            &mut api_key,
            &mut url_rect,
            &mut pw_rect,
            &mut url_changed_any,
            &mut pw_changed_any,
        );

        // 全选密文后点击复制，密文态不得输出 CopyText
        let mut menu_out = None;
        for pressed in [true, false] {
            menu_out = Some(run_step(
                vec![
                    egui::Event::PointerMoved(pw_click),
                    egui::Event::PointerButton {
                        pos: pw_click,
                        button: egui::PointerButton::Secondary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                &mut url,
                &mut api_key,
                &mut url_rect,
                &mut pw_rect,
                &mut url_changed_any,
                &mut pw_changed_any,
            ));
        }
        let mut pw_sel_all = None;
        for cs in &menu_out.unwrap().shapes {
            find_text_center(std::slice::from_ref(&cs.shape), "全选", &mut pw_sel_all);
        }
        for pressed in [true, false] {
            let _ = run_step(
                vec![
                    egui::Event::PointerMoved(pw_sel_all.unwrap()),
                    egui::Event::PointerButton {
                        pos: pw_sel_all.unwrap(),
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                &mut url,
                &mut api_key,
                &mut url_rect,
                &mut pw_rect,
                &mut url_changed_any,
                &mut pw_changed_any,
            );
        }
        let _ = run_step(
            vec![],
            &mut url,
            &mut api_key,
            &mut url_rect,
            &mut pw_rect,
            &mut url_changed_any,
            &mut pw_changed_any,
        );
        let mut menu_out = None;
        for pressed in [true, false] {
            menu_out = Some(run_step(
                vec![
                    egui::Event::PointerMoved(pw_click),
                    egui::Event::PointerButton {
                        pos: pw_click,
                        button: egui::PointerButton::Secondary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                &mut url,
                &mut api_key,
                &mut url_rect,
                &mut pw_rect,
                &mut url_changed_any,
                &mut pw_changed_any,
            ));
        }
        let mut pw_copy_pos = None;
        for cs in &menu_out.unwrap().shapes {
            find_text_center(std::slice::from_ref(&cs.shape), "复制", &mut pw_copy_pos);
        }
        let mut leaked_secret = false;
        for pressed in [true, false] {
            let out = run_step(
                vec![
                    egui::Event::PointerMoved(pw_copy_pos.unwrap()),
                    egui::Event::PointerButton {
                        pos: pw_copy_pos.unwrap(),
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                &mut url,
                &mut api_key,
                &mut url_rect,
                &mut pw_rect,
                &mut url_changed_any,
                &mut pw_changed_any,
            );
            leaked_secret |= out
                .platform_output
                .commands
                .iter()
                .any(|c| matches!(c, egui::OutputCommand::CopyText(_)));
        }
        assert!(!leaked_secret, "密文状态下右键复制不得泄露密钥");

        // 全选密文后右键粘贴新密钥，应整体覆盖旧密钥而不是拼接
        crate::clipboard::set_test_clipboard("sk-replaced-key\r\n");
        let _ = run_step(
            vec![],
            &mut url,
            &mut api_key,
            &mut url_rect,
            &mut pw_rect,
            &mut url_changed_any,
            &mut pw_changed_any,
        );
        let mut menu_out = None;
        for pressed in [true, false] {
            menu_out = Some(run_step(
                vec![
                    egui::Event::PointerMoved(pw_click),
                    egui::Event::PointerButton {
                        pos: pw_click,
                        button: egui::PointerButton::Secondary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                &mut url,
                &mut api_key,
                &mut url_rect,
                &mut pw_rect,
                &mut url_changed_any,
                &mut pw_changed_any,
            ));
        }
        let mut pw_replace_paste = None;
        for cs in &menu_out.unwrap().shapes {
            find_text_center(std::slice::from_ref(&cs.shape), "粘贴", &mut pw_replace_paste);
        }
        for pressed in [true, false] {
            let _ = run_step(
                vec![
                    egui::Event::PointerMoved(pw_replace_paste.unwrap()),
                    egui::Event::PointerButton {
                        pos: pw_replace_paste.unwrap(),
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                &mut url,
                &mut api_key,
                &mut url_rect,
                &mut pw_rect,
                &mut url_changed_any,
                &mut pw_changed_any,
            );
        }
        assert_eq!(api_key, "sk-replaced-key");
        crate::clipboard::clear_test_clipboard();
    }

    #[test]
    fn singleline_and_multiline_inputs_guard_ime_enter_and_expose_context_menu() {
        let ctx = egui::Context::default();
        let mut s1 = String::new();
        let mut s2 = String::new();
        let mut multi = "首行".to_string();
        let mut id1 = egui::Id::NULL;
        let mut id2 = egui::Id::NULL;
        let mut id_multi = egui::Id::NULL;
        let mut rect1 = Rect::NOTHING;
        let mut rect_multi = Rect::NOTHING;

        let enter_down = egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: Some(egui::Key::Enter),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let enter_up = egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: Some(egui::Key::Enter),
            pressed: false,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };

        let run_step = |events: Vec<egui::Event>,
                        s1: &mut String,
                        s2: &mut String,
                        multi: &mut String,
                        id1: &mut egui::Id,
                        id2: &mut egui::Id,
                        id_multi: &mut egui::Id,
                        rect1: &mut Rect,
                        rect_multi: &mut Rect|
         -> (egui::FullOutput, bool, bool) {
            let mut sub1 = false;
            let mut sub2 = false;
            let out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(640.0, 420.0))),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let r1 = singleline_input(ui, s1, 180.0, "第一项");
                        *id1 = r1.id;
                        *rect1 = r1.rect;
                        sub1 = text_edit_enter_submitted(ui, &r1);

                        let r2 = singleline_input(ui, s2, 180.0, "第二项");
                        *id2 = r2.id;
                        sub2 = text_edit_enter_submitted(ui, &r2);

                        let rm = multiline_input(ui, multi, 220.0, 3, "多行备注");
                        *id_multi = rm.id;
                        *rect_multi = rm.rect;
                    });
                },
            );
            (out, sub1, sub2)
        };

        // 0) 两个连续 singleline_input 必须拥有独立 Id
        let _ = run_step(
            vec![],
            &mut s1,
            &mut s2,
            &mut multi,
            &mut id1,
            &mut id2,
            &mut id_multi,
            &mut rect1,
            &mut rect_multi,
        );
        assert_ne!(id1, id2, "连续调用 singleline_input 不得发生 Id 碰撞");
        assert_ne!(id1, id_multi);

        // 1) 单行输入框获焦后：中文 IME Preedit + Enter 与 Commit + Enter 均不得误提交或失焦
        ctx.memory_mut(|m| m.request_focus(id1));
        let (_, sub1, sub2) = run_step(
            vec![
                egui::Event::Ime(egui::ImeEvent::Enabled),
                egui::Event::Ime(egui::ImeEvent::Preedit("caiwu".into())),
                enter_down.clone(),
                enter_up.clone(),
            ],
            &mut s1,
            &mut s2,
            &mut multi,
            &mut id1,
            &mut id2,
            &mut id_multi,
            &mut rect1,
            &mut rect_multi,
        );
        assert!(!sub1 && !sub2, "IME Preedit 期间 Enter 不得触发提交");
        assert!(ctx.memory(|m| m.has_focus(id1)), "IME Preedit 期间 Enter 不得让单行框失焦");

        let (_, sub1, _) = run_step(
            vec![
                egui::Event::Ime(egui::ImeEvent::Commit("财务".into())),
                enter_down.clone(),
                enter_up.clone(),
            ],
            &mut s1,
            &mut s2,
            &mut multi,
            &mut id1,
            &mut id2,
            &mut id_multi,
            &mut rect1,
            &mut rect_multi,
        );
        assert!(!sub1, "IME Commit 同帧 Enter 不得提前提交对话框");
        assert_eq!(s1, "财务");
        assert!(ctx.memory(|m| m.has_focus(id1)), "IME Commit 同帧 Enter 不得让单行框失焦");

        // 非 IME 态按 Enter 应正常提交
        let (_, sub1, sub2) = run_step(
            vec![enter_down.clone(), enter_up.clone()],
            &mut s1,
            &mut s2,
            &mut multi,
            &mut id1,
            &mut id2,
            &mut id_multi,
            &mut rect1,
            &mut rect_multi,
        );
        assert!(sub1 && !sub2, "非 IME 态按 Enter 应触发当前聚焦输入框提交");

        // 2) 多行输入框：IME Commit + Enter 不得插入换行；右键粘贴保留多行
        ctx.memory_mut(|m| m.request_focus(id_multi));
        let _ = run_step(
            vec![
                egui::Event::Ime(egui::ImeEvent::Preedit("huizong".into())),
                enter_down.clone(),
                enter_up.clone(),
            ],
            &mut s1,
            &mut s2,
            &mut multi,
            &mut id1,
            &mut id2,
            &mut id_multi,
            &mut rect1,
            &mut rect_multi,
        );
        let _ = run_step(
            vec![
                egui::Event::Ime(egui::ImeEvent::Commit("汇总".into())),
                enter_down.clone(),
                enter_up.clone(),
            ],
            &mut s1,
            &mut s2,
            &mut multi,
            &mut id1,
            &mut id2,
            &mut id_multi,
            &mut rect1,
            &mut rect_multi,
        );
        assert!(
            !multi.contains('\n'),
            "多行框中文 IME 上屏同帧 Enter 不得误插换行：{multi:?}"
        );

        // 3) 右键菜单粘贴：单行框自动剥离换行，多行框保留换行
        fn find_text_center(shapes: &[egui::epaint::Shape], target: &str, out: &mut Option<egui::Pos2>) {
            for s in shapes {
                match s {
                    egui::epaint::Shape::Text(t) if t.galley.text() == target => {
                        *out = Some(t.visual_bounding_rect().center());
                    }
                    egui::epaint::Shape::Vec(v) => find_text_center(v, target, out),
                    _ => {}
                }
            }
        }
        crate::clipboard::set_test_clipboard("A\r\nB");
        let mut menu_out = None;
        for pressed in [true, false] {
            let (out, _, _) = run_step(
                vec![
                    egui::Event::PointerMoved(rect1.center()),
                    egui::Event::PointerButton {
                        pos: rect1.center(),
                        button: egui::PointerButton::Secondary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                &mut s1,
                &mut s2,
                &mut multi,
                &mut id1,
                &mut id2,
                &mut id_multi,
                &mut rect1,
                &mut rect_multi,
            );
            menu_out = Some(out);
        }
        let mut paste_pos = None;
        for cs in &menu_out.unwrap().shapes {
            find_text_center(std::slice::from_ref(&cs.shape), "粘贴", &mut paste_pos);
        }
        let paste_pos = paste_pos.expect("singleline_input 必须自带右键粘贴菜单");
        ctx.memory_mut(|m| m.request_focus(id1));
        let (_, submit, _) = run_step(
            vec![enter_down.clone(), enter_up.clone()],
            &mut s1, &mut s2, &mut multi, &mut id1, &mut id2, &mut id_multi,
            &mut rect1, &mut rect_multi,
        );
        assert!(!submit && text_edit_context_menu_open(&ctx, id1));
        assert!(ctx.memory(|m| m.has_focus(id1)));
        for pressed in [true, false] {
            let _ = run_step(
                vec![
                    egui::Event::PointerMoved(paste_pos),
                    egui::Event::PointerButton {
                        pos: paste_pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                &mut s1,
                &mut s2,
                &mut multi,
                &mut id1,
                &mut id2,
                &mut id_multi,
                &mut rect1,
                &mut rect_multi,
            );
        }
        assert!(!s1.contains('\n') && s1.contains("AB"), "单行框粘贴应剥离换行：{s1:?}");

        // 多行框右键粘贴保留换行
        let _ = run_step(
            vec![],
            &mut s1,
            &mut s2,
            &mut multi,
            &mut id1,
            &mut id2,
            &mut id_multi,
            &mut rect1,
            &mut rect_multi,
        );
        let mut menu_out = None;
        for pressed in [true, false] {
            let (out, _, _) = run_step(
                vec![
                    egui::Event::PointerMoved(rect_multi.center()),
                    egui::Event::PointerButton {
                        pos: rect_multi.center(),
                        button: egui::PointerButton::Secondary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                &mut s1,
                &mut s2,
                &mut multi,
                &mut id1,
                &mut id2,
                &mut id_multi,
                &mut rect1,
                &mut rect_multi,
            );
            menu_out = Some(out);
        }
        let mut multi_paste = None;
        for cs in &menu_out.unwrap().shapes {
            find_text_center(std::slice::from_ref(&cs.shape), "粘贴", &mut multi_paste);
        }
        let multi_paste = multi_paste.expect("multiline_input 必须自带右键粘贴菜单");
        for pressed in [true, false] {
            let _ = run_step(
                vec![
                    egui::Event::PointerMoved(multi_paste),
                    egui::Event::PointerButton {
                        pos: multi_paste,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                &mut s1,
                &mut s2,
                &mut multi,
                &mut id1,
                &mut id2,
                &mut id_multi,
                &mut rect1,
                &mut rect_multi,
            );
        }
        assert!(multi.contains("A\nB"), "多行框粘贴应保留换行：{multi:?}");

        // 4) 失焦后必须清空非空选区缓存：随后直接右键未聚焦框不得复活过期选区
        s1 = "abcdef".into();
        ctx.memory_mut(|m| m.request_focus(id1));
        set_text_edit_cursor(&ctx, id1, 4, 0);
        let _ = run_step(
            vec![],
            &mut s1,
            &mut s2,
            &mut multi,
            &mut id1,
            &mut id2,
            &mut id_multi,
            &mut rect1,
            &mut rect_multi,
        );
        // 切焦到 s2 使 s1 失焦
        ctx.memory_mut(|m| m.request_focus(id2));
        let _ = run_step(
            vec![],
            &mut s1,
            &mut s2,
            &mut multi,
            &mut id1,
            &mut id2,
            &mut id_multi,
            &mut rect1,
            &mut rect_multi,
        );
        s1 = "hello".into();
        for pressed in [true, false] {
            let _ = run_step(
                vec![
                    egui::Event::PointerMoved(rect1.center()),
                    egui::Event::PointerButton {
                        pos: rect1.center(),
                        button: egui::PointerButton::Secondary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                &mut s1,
                &mut s2,
                &mut multi,
                &mut id1,
                &mut id2,
                &mut id_multi,
                &mut rect1,
                &mut rect_multi,
            );
        }
        let resurrected = egui::TextEdit::load_state(&ctx, id1)
            .and_then(|s| s.cursor.char_range())
            .is_some_and(|r| r.primary.index != r.secondary.index);
        assert!(
            !resurrected,
            "失焦后直接右键未聚焦输入框不得复活先前残留的非空选区"
        );
        crate::clipboard::clear_test_clipboard();
    }

    #[test]
    fn modal_window_text_input_ime_enter_does_not_blur_or_trigger_primary_button() {
        let ctx = egui::Context::default();
        let mut buf = String::new();
        let mut input_id = egui::Id::NULL;
        let enter_down = egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: Some(egui::Key::Enter),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let enter_up = egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: Some(egui::Key::Enter),
            pressed: false,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };

        let step = |events: Vec<egui::Event>, buf: &mut String, input_id: &mut egui::Id| -> bool {
            let mut primary_clicked = false;
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(640.0, 420.0))),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    window(ctx, "IME 测试弹窗", 360.0).show(ctx, |ui| {
                        let resp = text_input(ui, buf, "输入内容");
                        *input_id = resp.id;
                        footer(ui, |ui| {
                            if primary_button(ui, "确定").clicked() {
                                primary_clicked = true;
                            }
                        });
                    });
                },
            );
            primary_clicked
        };

        // 第 0 帧创建弹窗并聚焦 text_input
        assert!(!step(vec![], &mut buf, &mut input_id));
        ctx.memory_mut(|m| m.request_focus(input_id));

        // 第 1 帧：IME Enabled + Preedit + Enter 不得失焦，也不得误触 primary_button
        assert!(
            !step(
                vec![
                    egui::Event::Ime(egui::ImeEvent::Enabled),
                    egui::Event::Ime(egui::ImeEvent::Preedit("caiwu".into())),
                    enter_down.clone(),
                    enter_up.clone(),
                ],
                &mut buf,
                &mut input_id,
            ),
            "IME 组字期按 Enter 不得误触弹窗主确定按钮"
        );
        assert!(
            ctx.memory(|m| m.has_focus(input_id)),
            "IME 组字期按 Enter 不得令 ui_kit::text_input 失焦"
        );

        // 第 2 帧：IME Commit + Enter 仅上屏文本，不得误触 primary_button 或失焦
        assert!(
            !step(
                vec![
                    egui::Event::Ime(egui::ImeEvent::Commit("财务".into())),
                    enter_down.clone(),
                    enter_up.clone(),
                ],
                &mut buf,
                &mut input_id,
            ),
            "IME 上屏同帧 Enter 不得误触弹窗主确定按钮"
        );
        assert_eq!(buf, "财务");
        assert!(
            ctx.memory(|m| m.has_focus(input_id)),
            "IME 上屏同帧 Enter 不得令 ui_kit::text_input 失焦"
        );

        // 第 3 帧：非 IME 态按 Enter 应正常提交弹窗
        assert!(
            step(vec![enter_down, enter_up], &mut buf, &mut input_id),
            "非 IME 态按 Enter 应正常触发弹窗主确定按钮"
        );
    }

    #[test]
    fn medium_in_routes_small_physical_pixels_to_hinted_family() {
        let ctx = egui::Context::default();
        let mut defs = egui::FontDefinitions::default();
        let stub = egui::FontData::from_static(crate::system_fonts::FONT_SANS_MEDIUM);
        defs.font_data.insert("sys-ui-segoe-sb".into(), stub.clone().into());
        defs.font_data.insert("sys-ui-msyh".into(), stub.clone().into());
        defs.font_data.insert("noto-sans".into(), stub.into());
        defs.families.insert(
            FontFamily::Name("ui-medium".into()),
            vec!["sys-ui-segoe-sb".into(), "sys-ui-msyh".into()],
        );
        crate::system_fonts::install(&ctx, defs);

        let mut small_100 = FontId::proportional(12.0);
        let mut title_100 = FontId::proportional(14.0);
        let mut large_100 = FontId::proportional(16.0);
        let mut small_150 = FontId::proportional(12.0);

        let raw_100 = egui::RawInput {
            viewport_id: egui::ViewportId::ROOT,
            viewports: [(
                egui::ViewportId::ROOT,
                egui::ViewportInfo {
                    native_pixels_per_point: Some(1.0),
                    ..Default::default()
                },
            )]
            .into_iter()
            .collect(),
            ..Default::default()
        };
        let _ = ctx.run(raw_100, |ctx| {
            small_100 = medium_in(ctx, 12.0);
            title_100 = medium_in(ctx, 14.0);
            large_100 = medium_in(ctx, 16.0);
        });

        let raw_150 = egui::RawInput {
            viewport_id: egui::ViewportId::ROOT,
            viewports: [(
                egui::ViewportId::ROOT,
                egui::ViewportInfo {
                    native_pixels_per_point: Some(1.5),
                    ..Default::default()
                },
            )]
            .into_iter()
            .collect(),
            ..Default::default()
        };
        let _ = ctx.run(raw_150, |ctx| {
            small_150 = medium_in(ctx, 12.0);
        });

        assert_eq!(small_100.family, fam_ui_medium_hinted());
        assert_eq!(title_100.family, fam_ui_medium_hinted());
        assert_eq!(large_100.family, fam_ui_medium());
        assert_eq!(small_150.family, fam_ui_medium());
    }

    #[test]
    fn apply_theme_uses_theme_palette_accent_without_hardcoded_brand_navy() {
        let orig = crate::theme::current_theme();
        crate::theme::set_current_theme(crate::theme::AppTheme::Light);
        let ctx = egui::Context::default();
        apply_theme(&ctx);

        let light_pal = crate::theme::palette_for(crate::theme::AppTheme::Light);
        let light_style = ctx.style_of(egui::Theme::Light);
        assert_eq!(light_style.visuals.widgets.active.bg_stroke.color, light_pal.accent);
        assert_ne!(light_style.visuals.widgets.active.bg_stroke.color, BRAND_NAVY);
        assert_eq!(light_style.visuals.widgets.hovered.bg_stroke.color, light_pal.accent);
        assert_eq!(light_style.visuals.selection.bg_fill, light_pal.accent_tint);

        let dark_pal = crate::theme::palette_for(crate::theme::AppTheme::Dark);
        let dark_style = ctx.style_of(egui::Theme::Dark);
        assert_eq!(dark_style.visuals.widgets.active.bg_stroke.color, dark_pal.accent);
        assert_eq!(dark_style.visuals.widgets.hovered.bg_stroke.color, dark_pal.accent);
        assert_eq!(dark_style.visuals.window_corner_radius, egui::CornerRadius::same(SURFACE_RADIUS_DIALOG));

        crate::theme::set_current_theme(orig);
    }

    #[test]
    fn floating_toast_animates_cubic_out_and_disables_motion_in_high_contrast() {
        let orig = crate::theme::current_theme();
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1024.0, 680.0));
        let toast_id = egui::Id::new("unit_test_floating_toast");

        // All 4 levels render while within duration and stop once expired
        crate::theme::set_current_theme(crate::theme::AppTheme::Light);
        for level in [ToastLevel::Info, ToastLevel::Success, ToastLevel::Warn, ToastLevel::Error] {
            let mut active = false;
            let out = ctx.run(
                egui::RawInput { screen_rect: Some(screen), time: Some(1.0), ..Default::default() },
                |ctx| {
                    active = draw_floating_toast(ctx, toast_id.with(level as u8), "已保存工作簿", level, 0.5, 2.0);
                },
            );
            assert!(active, "toast {level:?} must be visible during hold phase");
            assert!(
                out.shapes.iter().any(|s| matches!(&s.shape, egui::Shape::Text(t) if t.galley.job.text == "已保存工作簿")),
                "toast {level:?} must draw its message text"
            );
        }

        // Expired or empty returns false and draws nothing
        let mut expired = true;
        let _ = ctx.run(
            egui::RawInput { screen_rect: Some(screen), time: Some(2.0), ..Default::default() },
            |ctx| {
                expired = draw_floating_toast(ctx, toast_id, "过期消息", ToastLevel::Info, 2.5, 2.0);
            },
        );
        assert!(!expired);

        // Live entrance slide: y at 0.02s sits lower than settled y at 0.5s
        let toast_y = |elapsed: f32| -> f32 {
            let out = ctx.run(
                egui::RawInput { screen_rect: Some(screen), time: Some(3.0 + elapsed as f64), ..Default::default() },
                |ctx| {
                    assert!(draw_floating_toast(ctx, toast_id, "复制成功", ToastLevel::Success, elapsed, 2.0));
                },
            );
            out.shapes
                .iter()
                .find_map(|s| match &s.shape {
                    egui::Shape::Text(t) if t.galley.job.text == "复制成功" => Some(t.pos.y),
                    _ => None,
                })
                .expect("toast text")
        };
        let y_enter = toast_y(0.02);
        let y_hold = toast_y(0.60);
        assert!(y_enter > y_hold + 2.0, "cubic-out entrance should slide upward: enter={y_enter}, hold={y_hold}");

        // HighContrast disables slide & shadow completely
        crate::theme::set_current_theme(crate::theme::AppTheme::HighContrast);
        let y_hc_enter = toast_y(0.01);
        let y_hc_hold = toast_y(0.60);
        assert!((y_hc_enter - y_hc_hold).abs() < 0.01, "HighContrast must disable toast slide animation");
        assert_eq!(toast_shadow(crate::theme::palette(), 1.0), egui::epaint::Shadow::NONE);

        crate::theme::set_current_theme(orig);
    }

    #[test]
    fn side_panel_card_entrance_animation_has_zero_width_drift() {
        let orig = crate::theme::current_theme();
        crate::theme::set_current_theme(crate::theme::AppTheme::Light);
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1280.0, 800.0));
        // Boot pass 0 so panel opens cleanly at pass 1 with live advancing time
        let _ = ctx.run(egui::RawInput { screen_rect: Some(screen), time: Some(1.0), ..Default::default() }, |_| {});

        let mut widths = Vec::new();
        for step in 0..10 {
            let t = 2.0 + step as f64 * 0.025;
            let mut panel_w = 0.0;
            let _ = ctx.run(
                egui::RawInput { screen_rect: Some(screen), time: Some(t), ..Default::default() },
                |ctx| {
                    let resp = side_panel_card("unit_test_panel_entrance_drift", 340.0, 240.0..=500.0)
                        .show(ctx, |ui, inner_w| {
                            ui.set_width(inner_w);
                            ui.label("侧边栏入场无宽度漂移校验内容");
                        });
                    panel_w = resp.response.rect.width();
                    egui::CentralPanel::default().show(ctx, |_| {});
                },
            );
            widths.push(panel_w);
        }
        let first = widths[0];
        for (i, w) in widths.iter().enumerate() {
            assert!(
                (*w - first).abs() <= 0.5 && (*w - 340.0).abs() <= 2.0,
                "panel width drifted during entrance at frame {i}: {widths:?}"
            );
        }
        crate::theme::set_current_theme(orig);
    }

    #[test]
    fn carets_use_unified_stroke_weight_and_continuous_polylines() {
        let ctx = egui::Context::default();
        let out = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                caret(ui, egui::pos2(20.0, 20.0), Color32::WHITE);
                caret_up(ui, egui::pos2(40.0, 20.0), Color32::WHITE);
                caret_left(ui, egui::pos2(60.0, 20.0), Color32::WHITE);
                caret_right(ui, egui::pos2(80.0, 20.0), Color32::WHITE);
            });
        });
        let caret_paths: Vec<f32> = out
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::Shape::Path(p) if p.points.len() == 3 => Some(p.stroke.width),
                _ => None,
            })
            .collect();
        assert_eq!(caret_paths.len(), 4, "all 4 carets should render as 3-point polylines");
        for w in caret_paths {
            assert!((w - CARET_STROKE_W).abs() < 1e-4, "expected unified caret stroke {CARET_STROKE_W}, got {w}");
        }
    }

    #[test]
    fn peer_color_meets_wcag_aa_contrast_with_white() {
        for idx in 0..7u8 {
            let bg = peer_color(idx);
            let cr = crate::theme::contrast_ratio(Color32::WHITE, bg);
            assert!(
                cr >= 4.5,
                "peer_color({idx}) = {bg:?} must meet WCAG AA >= 4.5:1 with white, got {cr:.2}"
            );
        }
    }

    #[test]
    fn singleline_keyboard_paste_strips_line_breaks_without_mutating_other_targets() {
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(640.0, 320.0));
        let mut s_plain = String::new();
        let mut s_limited = String::new();
        let mut s_keep = "keep".to_owned();
        let mut s_multi = String::new();

        let id_plain = egui::Id::new("paste_guard_plain");
        let id_limited = egui::Id::new("paste_guard_limited");
        let id_keep = egui::Id::new("paste_guard_keep");
        let id_multi = egui::Id::new("paste_guard_multi");

        let mut step = |events: Vec<egui::Event>,
                        s_plain: &mut String,
                        s_limited: &mut String,
                        s_keep: &mut String,
                        s_multi: &mut String|
         -> (egui::FullOutput, bool, bool, Vec<String>) {
            let mut plain_changed = false;
            let mut keep_changed = false;
            let mut remaining_pastes = Vec::new();
            let out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let r_plain =
                            text_input_sized(ui, Some(id_plain), s_plain, "", Vec2::new(220.0, 30.0));
                        plain_changed = r_plain.changed();
                        let _ = singleline_edit_with_id(ui, id_limited, s_limited, |te| {
                            te.char_limit(6).desired_width(220.0)
                        });
                        let r_keep =
                            text_input_sized(ui, Some(id_keep), s_keep, "", Vec2::new(220.0, 30.0));
                        keep_changed = r_keep.changed();
                        let _ = multiline_edit_with_id(ui, id_multi, s_multi, |te| {
                            te.desired_width(220.0).desired_rows(3)
                        });
                        // Verify raw Event::Paste is fully restored for later consumers in the same frame.
                        ui.input(|i| {
                            for ev in &i.events {
                                if let egui::Event::Paste(raw) = ev {
                                    remaining_pastes.push(raw.clone());
                                }
                            }
                        });
                    });
                },
            );
            (out, plain_changed, keep_changed, remaining_pastes)
        };

        // Warm up widget ids
        let _ = step(vec![], &mut s_plain, &mut s_limited, &mut s_keep, &mut s_multi);

        // 1) Copying a single spreadsheet cell produces trailing '\n' (or '\r\n' from Excel):
        //    Ctrl+V into a singleline input must strip line breaks and render no '\n' replacement glyph.
        ctx.memory_mut(|m| m.request_focus(id_plain));
        let (out, plain_changed, _, remaining) = step(
            vec![egui::Event::Paste("愉悦-F6789\n".into())],
            &mut s_plain,
            &mut s_limited,
            &mut s_keep,
            &mut s_multi,
        );
        assert!(plain_changed);
        assert_eq!(s_plain, "愉悦-F6789");
        assert_eq!(remaining, vec!["愉悦-F6789\n".to_owned()]);
        fn any_galley_contains_newline(shapes: &[egui::epaint::Shape]) -> bool {
            shapes.iter().any(|s| match s {
                egui::epaint::Shape::Text(t) => t.galley.text().contains('\n'),
                egui::epaint::Shape::Vec(v) => any_galley_contains_newline(v),
                _ => false,
            })
        }
        assert!(
            !out.shapes
                .iter()
                .any(|cs| any_galley_contains_newline(std::slice::from_ref(&cs.shape))),
            "singleline pasted text must not leave '\\n' in any rendered galley"
        );

        // 2) char_limit counts only sanitized characters, not stripped '\r'/'\n'.
        ctx.memory_mut(|m| m.request_focus(id_limited));
        let _ = step(
            vec![egui::Event::Paste("A\r\nBC\rDEF\n".into())],
            &mut s_plain,
            &mut s_limited,
            &mut s_keep,
            &mut s_multi,
        );
        assert_eq!(s_limited, "ABCDEF");

        // 3) Pasting an empty copied cell ("\n") over selected text in a singleline box is a no-op
        //    (matches right-click Paste semantics: does not wipe selection or mark changed).
        ctx.memory_mut(|m| m.request_focus(id_keep));
        set_text_edit_cursor(&ctx, id_keep, 4, 0);
        let (_, _, keep_changed, _) = step(
            vec![egui::Event::Paste("\n".into())],
            &mut s_plain,
            &mut s_limited,
            &mut s_keep,
            &mut s_multi,
        );
        assert!(!keep_changed);
        assert_eq!(s_keep, "keep");

        // 4) Unfocused singleline widgets earlier in the same frame must not strip newlines
        //    from a focused multiline editor (nor from downstream raw Event::Paste consumers).
        ctx.memory_mut(|m| m.request_focus(id_multi));
        let (_, _, _, remaining) = step(
            vec![egui::Event::Paste("L1\r\nL2\rL3\n".into())],
            &mut s_plain,
            &mut s_limited,
            &mut s_keep,
            &mut s_multi,
        );
        assert_eq!(s_multi, "L1\nL2\nL3\n");
        assert_eq!(remaining, vec!["L1\r\nL2\rL3\n".to_owned()]);
    }

    #[test]
    fn guard_ime_events_tracks_enabled_paired_vk_processkey_and_late_disabled() {
        let phys_press = |key: egui::Key| egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let mut composing = false;

        // 1) ImeEvent::Enabled without Preedit enters composing and strips nav/Enter keys.
        let mut evs = vec![
            phys_press(egui::Key::A),
            egui::Event::Ime(egui::ImeEvent::Enabled),
        ];
        assert!(guard_ime_events(&mut composing, &mut evs));
        assert!(composing);

        let mut split_enter = vec![phys_press(egui::Key::Enter)];
        assert!(guard_ime_events(&mut composing, &mut split_enter));
        assert!(split_enter.is_empty(), "IME 组字态下跨帧到达的 Enter 必须被拦截");
        assert!(composing);

        let mut commit = vec![
            phys_press(egui::Key::Enter),
            egui::Event::Ime(egui::ImeEvent::Commit("财务".into())),
            egui::Event::Ime(egui::ImeEvent::Disabled),
        ];
        assert!(guard_ime_events(&mut composing, &mut commit));
        assert!(!composing);
        assert!(
            !commit.iter().any(|e| matches!(e, egui::Event::Key { key: egui::Key::Enter, .. })),
            "IME Commit 同帧 Enter 必须被剥离"
        );

        // 2) Trailing isolated ImeEvent::Disabled after composition ended must NOT swallow real Enter.
        let mut late_disabled_enter = vec![
            egui::Event::Ime(egui::ImeEvent::Disabled),
            phys_press(egui::Key::Enter),
        ];
        assert!(!guard_ime_events(&mut composing, &mut late_disabled_enter));
        assert!(
            late_disabled_enter
                .iter()
                .any(|e| matches!(e, egui::Event::Key { key: egui::Key::Enter, pressed: true, .. })),
            "跨帧迟到的孤立 Disabled 不得吞掉正常 Enter"
        );

        // 3) Windows VK_PROCESSKEY(Enter) + WM_CHAR paired Text strips only the fake Enter.
        let mut paired = vec![
            phys_press(egui::Key::Enter),
            egui::Event::Text("科目".into()),
        ];
        assert!(guard_ime_events(&mut composing, &mut paired));
        assert!(!composing);
        assert_eq!(paired.len(), 1);
        assert!(matches!(&paired[0], egui::Event::Text(t) if t == "科目"));

        // 4) Real Enter followed by a separate physical letter key + Text keeps Enter intact.
        let mut enter_then_a = vec![
            phys_press(egui::Key::Enter),
            phys_press(egui::Key::A),
            egui::Event::Text("a".into()),
        ];
        assert!(!guard_ime_events(&mut composing, &mut enter_then_a));
        assert_eq!(enter_then_a.len(), 3);

        // 5) Stuck composing still unlocks on ordinary plain Text.
        composing = true;
        let mut plain = vec![egui::Event::Text("x".into())];
        assert!(!guard_ime_events(&mut composing, &mut plain));
        assert!(!composing);
    }

    #[test]
    fn guard_ime_events_preserves_ctrl_shift_arrows_and_repeats_and_unlocks_stale_composing() {
        let key_ev = |key: egui::Key, repeat: bool, modifiers: egui::Modifiers| egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat,
            modifiers,
        };
        let ctrl_shift = egui::Modifiers::CTRL | egui::Modifiers::SHIFT;

        // 1) Stale composing unlocks on Ctrl+Shift+ArrowUp and keeps the shortcut intact.
        let mut composing = true;
        let mut evs = vec![key_ev(egui::Key::ArrowUp, false, ctrl_shift)];
        assert!(!guard_ime_events(&mut composing, &mut evs));
        assert!(!composing, "Ctrl+Shift+↑ 应解锁卡死的空闲 IME 组字态");
        assert_eq!(evs.len(), 1);

        // 2) Same-frame ImeEvent::Enabled + Ctrl+Shift+ArrowUp (initial + repeat) + plain ArrowUp:
        //    plain ArrowUp is stripped for IME candidate safety, while Ctrl+Shift+ArrowUp survives.
        let mut mixed = vec![
            egui::Event::Ime(egui::ImeEvent::Enabled),
            key_ev(egui::Key::ArrowUp, false, egui::Modifiers::NONE),
            key_ev(egui::Key::ArrowUp, false, ctrl_shift),
            key_ev(egui::Key::ArrowUp, true, ctrl_shift),
        ];
        assert!(guard_ime_events(&mut composing, &mut mixed));
        assert!(composing);
        let arrow_events: Vec<_> = mixed
            .iter()
            .filter_map(|e| match e {
                egui::Event::Key {
                    key: egui::Key::ArrowUp,
                    repeat,
                    modifiers,
                    ..
                } => Some((*repeat, *modifiers)),
                _ => None,
            })
            .collect();
        assert_eq!(arrow_events, vec![(false, ctrl_shift), (true, ctrl_shift)]);

        // 3) Active Preedit still strips unmodified repeat Backspace while keeping Ctrl+Shift+ArrowUp repeat.
        let mut preedit_mix = vec![
            egui::Event::Ime(egui::ImeEvent::Preedit("ni".into())),
            key_ev(egui::Key::Backspace, true, egui::Modifiers::NONE),
            key_ev(egui::Key::ArrowUp, true, ctrl_shift),
        ];
        assert!(guard_ime_events(&mut composing, &mut preedit_mix));
        assert!(
            !preedit_mix
                .iter()
                .any(|e| matches!(e, egui::Event::Key { key: egui::Key::Backspace, .. })),
            "组字期无修饰重复 Backspace 仍须剥离"
        );
        assert!(
            preedit_mix.iter().any(|e| matches!(
                e,
                egui::Event::Key {
                    key: egui::Key::ArrowUp,
                    repeat: true,
                    modifiers,
                    ..
                } if modifiers.ctrl && modifiers.shift
            )),
            "组字期带 Ctrl+Shift 修饰的重复方向键不得被误吞"
        );
    }

    #[test]
    fn stacked_modal_previously_opened_standalone_stays_clickable_above_its_scrim_and_owns_escape() {
        let ctx = egui::Context::default();
        let make_raw = |t: f64, events: Vec<egui::Event>| egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1280.0, 800.0))),
            time: Some(t),
            events,
            ..Default::default()
        };

        let mut parent_open = false;
        let mut child_open = true;
        let mut child_btn_rect = Rect::NOTHING;
        let mut child_clicks = 0usize;
        let mut parent_clicks = 0usize;
        let mut parent_btn_rect = Rect::NOTHING;

        let step = |t: f64,
                        events: Vec<egui::Event>,
                        parent_open: &mut bool,
                        child_open: &mut bool,
                        child_btn_rect: &mut Rect,
                        parent_btn_rect: &mut Rect,
                        child_clicks: &mut usize,
                        parent_clicks: &mut usize| {
            let _ = ctx.run(make_raw(t, events), |ctx| {
                reset_dialog_blocking(ctx);
                if *parent_open {
                    window(ctx, "Parent Modal", 760.0)
                        .id_salt("stacked_repro_parent")
                        .fade_in(false)
                        .open(parent_open)
                        .show(ctx, |ui| {
                            let resp = ui.button("Parent Action");
                            *parent_btn_rect = resp.rect;
                            if resp.clicked() {
                                *parent_clicks += 1;
                            }
                        });
                }
                if *child_open {
                    window(ctx, "Child Modal", 420.0)
                        .id_salt("stacked_repro_child")
                        .fade_in(false)
                        .open(child_open)
                        .show(ctx, |ui| {
                            let resp = ui.button("Child Action");
                            *child_btn_rect = resp.rect;
                            if resp.clicked() {
                                *child_clicks += 1;
                            }
                        });
                }
            });
        };

        // 1) Open Child standalone first (its `area` enters Order::Foreground while its `block` is Order::Middle).
        for k in 0..2 {
            step(
                k as f64 * 0.1,
                vec![],
                &mut parent_open,
                &mut child_open,
                &mut child_btn_rect,
                &mut parent_btn_rect,
                &mut child_clicks,
                &mut parent_clicks,
            );
        }

        // 2) Now Parent also opens before Child, so Child transitions to `stacked_modal = true`
        //    and creates a brand-new Foreground `block` layer after its existing `area`.
        parent_open = true;
        for k in 2..4 {
            step(
                k as f64 * 0.1,
                vec![],
                &mut parent_open,
                &mut child_open,
                &mut child_btn_rect,
                &mut parent_btn_rect,
                &mut child_clicks,
                &mut parent_clicks,
            );
        }
        assert!(child_btn_rect.width() > 0.0);

        // 3) Clicking Child's button must NOT be swallowed by Child's own Foreground scrim!
        let pos = child_btn_rect.center();
        for (idx, pressed) in [true, false].into_iter().enumerate() {
            step(
                0.5 + idx as f64 * 0.05,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                &mut parent_open,
                &mut child_open,
                &mut child_btn_rect,
                &mut parent_btn_rect,
                &mut child_clicks,
                &mut parent_clicks,
            );
        }
        assert_eq!(
            child_clicks, 1,
            "stacked modal button must remain clickable even when modal previously ran standalone"
        );

        // 4) Clicking Parent's exposed button underneath must still be blocked by Child's stacked scrim.
        let ppos = parent_btn_rect.center();
        if !child_btn_rect.contains(ppos) {
            for (idx, pressed) in [true, false].into_iter().enumerate() {
                step(
                    0.7 + idx as f64 * 0.05,
                    vec![
                        egui::Event::PointerMoved(ppos),
                        egui::Event::PointerButton {
                            pos: ppos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                    &mut parent_open,
                    &mut child_open,
                    &mut child_btn_rect,
                    &mut parent_btn_rect,
                    &mut child_clicks,
                    &mut parent_clicks,
                );
            }
            assert_eq!(
                parent_clicks, 0,
                "parent modal behind stacked child scrim must not receive clicks"
            );
        }

        // 5) First Escape closes ONLY Child (not Parent), even without parent manually calling `.dismissible(false)`.
        step(
            0.9,
            vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            &mut parent_open,
            &mut child_open,
            &mut child_btn_rect,
            &mut parent_btn_rect,
            &mut child_clicks,
            &mut parent_clicks,
        );
        assert!(!child_open, "first Escape must close the top stacked child modal");
        assert!(parent_open, "first Escape must keep the underlying parent modal open");

        // 6) Second Escape closes Parent cleanly.
        step(
            1.1,
            vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            &mut parent_open,
            &mut child_open,
            &mut child_btn_rect,
            &mut parent_btn_rect,
            &mut child_clicks,
            &mut parent_clicks,
        );
        assert!(!parent_open, "second Escape must close the remaining parent modal");
    }
}
