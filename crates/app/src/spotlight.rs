//! 聚光灯（阅读模式）渲染几何、配色方案与设置浮层。
//!
//! 特性：
//! - 联动完整选区（单格、合并格、连续多行/多列/块选区、Ctrl 非连续多选区），
//!   借助 `SelectionIndex` 严格按视口裁剪，万行级碎片选区仍保持每帧 O(visible)。
//! - 自动避免整行/整列/全表选区把整个画布刷满；所有绘制矩形保证两两互不相交，杜绝双重 alpha 叠暗。
//! - 支持「行和列 / 仅高亮行 / 仅高亮列」三种模式、跟随主题色、8 组护眼预设色、自由 HSV/RGB/Hex 选色与 5%–50% 浓度调节。

use eframe::egui::{self, Align2, Color32, FontId, Pos2, Rect, Sense, Stroke, Vec2};
use sheetcore::sync::{MAX_COLS, MAX_ROWS};

use crate::selection_index::{CellRect, SelectionIndex, interval_contains};
use crate::theme::{AppTheme, ThemePalette};
use crate::ui_kit;
use crate::ui_prefs::UiPrefs;

/// 聚光灯自定义透明度下限（%）。
pub(crate) const SPOTLIGHT_OPACITY_MIN: u8 = 5;
/// 聚光灯自定义透明度上限（%）。
pub(crate) const SPOTLIGHT_OPACITY_MAX: u8 = 50;

/// 聚光灯高亮方式。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[repr(u8)]
pub(crate) enum SpotlightMode {
    /// 行和列（十字交叉）
    #[default]
    Crosshair = 0,
    /// 仅高亮行
    Rows = 1,
    /// 仅高亮列
    Cols = 2,
}

impl SpotlightMode {
    pub(crate) const ALL: [Self; 3] = [Self::Crosshair, Self::Rows, Self::Cols];

    #[inline]
    pub(crate) fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Rows,
            2 => Self::Cols,
            _ => Self::Crosshair,
        }
    }

    #[inline]
    pub(crate) fn includes_rows(self) -> bool {
        matches!(self, Self::Crosshair | Self::Rows)
    }

    #[inline]
    pub(crate) fn includes_cols(self) -> bool {
        matches!(self, Self::Crosshair | Self::Cols)
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Crosshair => crate::i18n::pick("行和列", "Row & Col"),
            Self::Rows => crate::i18n::pick("仅高亮行", "Rows Only"),
            Self::Cols => crate::i18n::pick("仅高亮列", "Cols Only"),
        }
    }

    pub(crate) fn a11y_label(self) -> &'static str {
        match self {
            Self::Crosshair => crate::i18n::pick("聚光灯方式 行和列", "Spotlight mode Row & Col"),
            Self::Rows => crate::i18n::pick("聚光灯方式 仅高亮行", "Spotlight mode Rows Only"),
            Self::Cols => crate::i18n::pick("聚光灯方式 仅高亮列", "Spotlight mode Cols Only"),
        }
    }
}

/// 聚光灯预设颜色条目。
#[derive(Clone, Copy, Debug)]
pub(crate) struct SpotlightPreset {
    pub(crate) zh: &'static str,
    pub(crate) en: &'static str,
    pub(crate) rgb: [u8; 3],
}

impl SpotlightPreset {
    pub(crate) fn label(self) -> &'static str {
        crate::i18n::pick(self.zh, self.en)
    }

    pub(crate) fn a11y_label(self) -> String {
        if crate::i18n::is_en() {
            format!("Spotlight color {}", self.en)
        } else {
            format!("聚光灯颜色 {}", self.zh)
        }
    }
}

/// 8 组面向财务长表核对调校的护眼聚光灯预设色。
pub(crate) const SPOTLIGHT_PRESETS: [SpotlightPreset; 8] = [
    SpotlightPreset { zh: "护眼绿", en: "Mint Green", rgb: [0x22, 0xC5, 0x5E] },
    SpotlightPreset { zh: "暖阳黄", en: "Warm Amber", rgb: [0xEA, 0xB3, 0x08] },
    SpotlightPreset { zh: "晴空蓝", en: "Sky Blue", rgb: [0x3B, 0x82, 0xF6] },
    SpotlightPreset { zh: "珊瑚橙", en: "Coral Orange", rgb: [0xF9, 0x73, 0x16] },
    SpotlightPreset { zh: "玫瑰粉", en: "Rose Pink", rgb: [0xEC, 0x48, 0x99] },
    SpotlightPreset { zh: "薰衣草紫", en: "Lavender", rgb: [0xA8, 0x55, 0xF7] },
    SpotlightPreset { zh: "碧海青", en: "Teal", rgb: [0x14, 0xB8, 0xA6] },
    SpotlightPreset { zh: "淡雅灰", en: "Slate Gray", rgb: [0x64, 0x74, 0x8B] },
];

/// 各主题下「自动浓度」的默认百分比。
#[inline]
pub(crate) fn default_opacity_pct(th: AppTheme) -> u8 {
    match th {
        AppTheme::HighContrast => 22,
        AppTheme::Dark => 18,
        _ => 13,
    }
}

/// 返回当前生效的聚光灯不透明度百分比（5..=50）。
#[inline]
pub(crate) fn effective_opacity_pct(prefs: &UiPrefs, th: AppTheme) -> u8 {
    if prefs.spotlight_opacity == 0 {
        default_opacity_pct(th)
    } else {
        prefs
            .spotlight_opacity
            .clamp(SPOTLIGHT_OPACITY_MIN, SPOTLIGHT_OPACITY_MAX)
    }
}

/// 返回当前生效的聚光灯基础 RGB（若未自定义则取画布主题强调色）。
#[inline]
pub(crate) fn resolve_spotlight_rgb(prefs: &UiPrefs, canvas_pal: ThemePalette) -> [u8; 3] {
    prefs.spotlight_color.unwrap_or([
        canvas_pal.accent.r(),
        canvas_pal.accent.g(),
        canvas_pal.accent.b(),
    ])
}

/// 返回当前用于画布叠加渲染的预乘半透明聚光灯颜色。
#[inline]
pub(crate) fn resolve_spotlight_color(prefs: &UiPrefs, canvas_pal: ThemePalette) -> Color32 {
    let [r, g, b] = resolve_spotlight_rgb(prefs, canvas_pal);
    let alpha = f32::from(effective_opacity_pct(prefs, canvas_pal.theme)) / 100.0;
    Color32::from_rgb(r, g, b).gamma_multiply(alpha)
}

/// 返回用于状态栏/功能区指示点的实心聚光灯颜色（无自定义时跟随当前界面强调色）。
#[inline]
pub(crate) fn indicator_color(prefs: &UiPrefs, pal: ThemePalette) -> Color32 {
    if let Some([r, g, b]) = prefs.spotlight_color {
        Color32::from_rgb(r, g, b)
    } else {
        pal.accent
    }
}

/// 格式化 `#RRGGBB` 十六进制色值。
#[inline]
pub(crate) fn format_hex_rgb(rgb: [u8; 3]) -> String {
    format!("#{:02X}{:02X}{:02X}", rgb[0], rgb[1], rgb[2])
}

// ============================================================================
// 几何计算引擎（纯数据输入输出，零双重 alpha，严格视口裁剪）
// ============================================================================

/// 单个可见行或列在屏幕轴上的区间。
#[derive(Clone, Copy, Debug)]
pub(crate) struct VisibleCellSpan {
    pub(crate) idx: u32,
    pub(crate) lo: f32,
    pub(crate) hi: f32,
}

/// 单个窗格条带（冻结带或正文带）在某一条轴上的可见单元格列表与裁剪边界。
#[derive(Clone, Debug)]
pub(crate) struct AxisStrip {
    pub(crate) clip_lo: f32,
    pub(crate) clip_hi: f32,
    pub(crate) cells: Vec<VisibleCellSpan>,
}

impl AxisStrip {
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.clip_hi <= self.clip_lo + 0.25
    }

    #[inline]
    fn idx_bounds(&self) -> Option<(u32, u32)> {
        let first = self.cells.first()?.idx;
        let last = self.cells.last()?.idx;
        Some((first, last))
    }

    /// 将单元格索引区间 `[lo_idx, hi_idx]` 投影为本条带内的一个或多个互不重叠屏幕区间
    /// （常规视图合并为 1 段；分页预览跨页缝时自动保留页缝不被跨越）。
    fn project_index_range(&self, lo_idx: u32, hi_idx: u32, out: &mut Vec<(f32, f32)>) {
        if self.cells.is_empty() || lo_idx > hi_idx {
            return;
        }
        let i0 = self.cells.partition_point(|c| c.idx < lo_idx);
        let i1 = self.cells.partition_point(|c| c.idx <= hi_idx);
        let base_len = out.len();
        for cell in &self.cells[i0..i1] {
            if cell.hi <= cell.lo + 0.25 {
                continue;
            }
            if out.len() > base_len
                && let Some(last) = out.last_mut()
                && cell.lo <= last.1 + 0.5
            {
                last.1 = last.1.max(cell.hi);
            } else {
                out.push((cell.lo, cell.hi));
            }
        }
    }
}

#[inline]
fn is_whole_row(r: CellRect) -> bool {
    r.1 == 0 && r.3 >= MAX_COLS - 1
}

#[inline]
fn is_whole_col(r: CellRect) -> bool {
    r.0 == 0 && r.2 >= MAX_ROWS - 1
}

#[inline]
fn push_merged_span(out: &mut Vec<(f32, f32)>, lo: f32, hi: f32) {
    if hi <= lo + 0.25 {
        return;
    }
    if let Some(last) = out.last_mut()
        && lo <= last.1 + 0.5
        && hi >= last.0 - 0.5
    {
        last.0 = last.0.min(lo);
        last.1 = last.1.max(hi);
        return;
    }
    out.push((lo, hi));
}

fn merge_f32_spans(mut raw: Vec<(f32, f32)>) -> Vec<(f32, f32)> {
    raw.retain(|&(a, b)| b > a + 0.25);
    if raw.len() <= 1 {
        return raw;
    }
    raw.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));
    let mut out = Vec::with_capacity(raw.len());
    for (a, b) in raw {
        push_merged_span(&mut out, a, b);
    }
    out
}

/// 返回 `[lo, hi]` 减去已排序、已合并区间 `cuts` 后的补集区间。
fn subtract_1d_spans(lo: f32, hi: f32, cuts: &[(f32, f32)], out: &mut Vec<(f32, f32)>) {
    out.clear();
    if hi <= lo + 0.25 {
        return;
    }
    let mut cur = lo;
    for &(ca, cb) in cuts {
        if cb <= cur + 0.25 {
            continue;
        }
        if ca >= hi - 0.25 {
            break;
        }
        if ca > cur + 0.25 {
            out.push((cur, ca.min(hi)));
        }
        cur = cur.max(cb);
        if cur >= hi - 0.25 {
            return;
        }
    }
    if hi > cur + 0.25 {
        out.push((cur, hi));
    }
}

/// 从一组已排序无重叠区间 `base` 中扣除已排序区间 `cuts`。
fn subtract_span_lists(base: &[(f32, f32)], cuts: &[(f32, f32)]) -> Vec<(f32, f32)> {
    if base.is_empty() || cuts.is_empty() {
        return base.to_vec();
    }
    let mut out = Vec::with_capacity(base.len() + cuts.len());
    let mut scratch = Vec::new();
    for &(a, b) in base {
        subtract_1d_spans(a, b, cuts, &mut scratch);
        out.extend_from_slice(&scratch);
    }
    out
}

#[inline]
fn spans_approx_eq(a: &[(f32, f32)], b: &[(f32, f32)]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b.iter())
            .all(|(&(a0, a1), &(b0, b1))| (a0 - b0).abs() <= 0.5 && (a1 - b1).abs() <= 0.5)
}

/// 聚光灯选区快照（借用 `SelectionIndex`，零堆分配）。
pub(crate) struct SpotlightSelection<'a> {
    pub(crate) primary: CellRect,
    pub(crate) active_block: CellRect,
    pub(crate) extra_index: Option<&'a SelectionIndex>,
}

impl<'a> SpotlightSelection<'a> {
    fn primary_row_band(&self) -> Option<(u32, u32)> {
        let wr = is_whole_row(self.primary);
        let wc = is_whole_col(self.primary);
        if wr && wc {
            None
        } else if wc {
            // 整列选中时只点亮活动单元格所在行，避免把全部 104 万行横向刷满
            Some((self.active_block.0, self.active_block.2))
        } else {
            Some((self.primary.0, self.primary.2))
        }
    }

    fn primary_col_band(&self) -> Option<(u32, u32)> {
        let wr = is_whole_row(self.primary);
        let wc = is_whole_col(self.primary);
        if wr && wc {
            None
        } else if wr {
            // 整行选中时只点亮活动单元格所在列，避免把全部 1.6 万列纵向刷满
            Some((self.active_block.1, self.active_block.3))
        } else {
            Some((self.primary.1, self.primary.3))
        }
    }

    #[inline]
    fn row_active(&self, r: u32) -> bool {
        if let Some((a, b)) = self.primary_row_band()
            && (a..=b).contains(&r)
        {
            return true;
        }
        self.extra_index
            .is_some_and(|idx| interval_contains(idx.spotlight_extra_row_intervals(), r))
    }

    #[inline]
    fn col_active(&self, c: u32) -> bool {
        if let Some((a, b)) = self.primary_col_band()
            && (a..=b).contains(&c)
        {
            return true;
        }
        self.extra_index
            .is_some_and(|idx| interval_contains(idx.spotlight_extra_col_intervals(), c))
    }
}

/// 按窗格象限计算所有聚光灯填充矩形，返回 `(象限裁剪框, 互不重叠的填充矩形列表)`。
pub(crate) fn compute_spotlight_quads(
    x_strips: &[AxisStrip],
    y_strips: &[AxisStrip],
    sel: &SpotlightSelection<'_>,
    mode: SpotlightMode,
) -> Vec<(Rect, Vec<Rect>)> {
    let mut out = Vec::with_capacity(x_strips.len() * y_strips.len());
    let has_extra = sel.extra_index.is_some();

    for y_strip in y_strips {
        if y_strip.is_empty() {
            continue;
        }
        let mut spot_rows: Vec<VisibleCellSpan> = Vec::new();
        if mode.includes_rows() {
            for &cell in &y_strip.cells {
                if sel.row_active(cell.idx) {
                    spot_rows.push(cell);
                }
            }
        }
        let mut h_y_bands: Vec<(f32, f32)> = Vec::new();
        for cell in &spot_rows {
            push_merged_span(&mut h_y_bands, cell.lo, cell.hi);
        }

        for x_strip in x_strips {
            if x_strip.is_empty() {
                continue;
            }
            let qclip = Rect::from_min_max(
                Pos2::new(x_strip.clip_lo, y_strip.clip_lo),
                Pos2::new(x_strip.clip_hi, y_strip.clip_hi),
            );
            let mut spot_cols: Vec<VisibleCellSpan> = Vec::new();
            if mode.includes_cols() {
                for &cell in &x_strip.cells {
                    if sel.col_active(cell.idx) {
                        spot_cols.push(cell);
                    }
                }
            }
            if spot_rows.is_empty() && spot_cols.is_empty() {
                continue;
            }

            // 收集落在本象限可见范围内的选区抠除矩形（仅遍历视口相关行带，保持 O(visible + log K)）
            let mut cutouts: Vec<CellRect> = Vec::new();
            let row_bounds = y_strip.idx_bounds();
            let col_bounds = x_strip.idx_bounds();
            if let (Some((vr0, vr1)), Some((vc0, vc1))) = (row_bounds, col_bounds) {
                let p = sel.primary;
                if p.2 >= vr0 && p.0 <= vr1 && p.3 >= vc0 && p.1 <= vc1 {
                    cutouts.push(p);
                }
                if let Some(idx) = sel.extra_index {
                    idx.visit_extra_in_row_bands(Some((vr0, vr1)), None, |r| {
                        if r.3 >= vc0 && r.1 <= vc1 {
                            cutouts.push(r);
                        }
                    });
                }
            }

            let mut rects: Vec<Rect> = Vec::new();

            // 1. 横向聚光灯带（所有被选中行的全宽高亮，抠除选中单元格本身）
            if !spot_rows.is_empty() {
                if !has_extra {
                    // 常见单选区快路径：合并全部相邻选中行为 1 条带，扣除主选区水平投影
                    let mut x_cuts = Vec::new();
                    if let Some(&p) = cutouts.first() {
                        x_strip.project_index_range(p.1, p.3, &mut x_cuts);
                        x_cuts = merge_f32_spans(x_cuts);
                    }
                    let mut x_segs = Vec::new();
                    subtract_1d_spans(qclip.left(), qclip.right(), &x_cuts, &mut x_segs);
                    for &(hy0, hy1) in &h_y_bands {
                        for &(hx0, hx1) in &x_segs {
                            rects.push(Rect::from_min_max(
                                Pos2::new(hx0, hy0),
                                Pos2::new(hx1, hy1),
                            ));
                        }
                    }
                } else {
                    // 多选区通用路径：逐行 1D 抠除并纵向合并 X 分段完全一致的相邻行
                    let mut coalesced: Vec<(f32, f32, Vec<(f32, f32)>)> = Vec::new();
                    let mut row_cuts = Vec::new();
                    let mut row_segs = Vec::new();
                    for &cell in &spot_rows {
                        row_cuts.clear();
                        for &c in &cutouts {
                            if cell.idx >= c.0 && cell.idx <= c.2 {
                                x_strip.project_index_range(c.1, c.3, &mut row_cuts);
                            }
                        }
                        let merged_cuts = merge_f32_spans(std::mem::take(&mut row_cuts));
                        subtract_1d_spans(qclip.left(), qclip.right(), &merged_cuts, &mut row_segs);
                        if row_segs.is_empty() {
                            continue;
                        }
                        if let Some(last) = coalesced.last_mut()
                            && cell.lo <= last.1 + 0.5
                            && spans_approx_eq(&last.2, &row_segs)
                        {
                            last.1 = last.1.max(cell.hi);
                        } else {
                            coalesced.push((cell.lo, cell.hi, row_segs.clone()));
                        }
                    }
                    for (hy0, hy1, segs) in coalesced {
                        for (hx0, hx1) in segs {
                            rects.push(Rect::from_min_max(
                                Pos2::new(hx0, hy0),
                                Pos2::new(hx1, hy1),
                            ));
                        }
                    }
                }
            }

            // 2. 纵向聚光灯带
            if !spot_cols.is_empty() {
                if mode.includes_rows() {
                    // 十字交叉模式：纵向带仅绘制在 y_gaps = [top, bottom] \ h_y_bands，
                    // 从数学上保证与横向带零重叠、零双重 alpha；同时扣除整列选区避免叠暗。
                    let mut v_x_bands: Vec<(f32, f32)> = Vec::new();
                    for cell in &spot_cols {
                        push_merged_span(&mut v_x_bands, cell.lo, cell.hi);
                    }
                    let mut whole_col_x_cuts = Vec::new();
                    if is_whole_col(sel.primary) && !is_whole_row(sel.primary) {
                        x_strip.project_index_range(
                            sel.primary.1,
                            sel.primary.3,
                            &mut whole_col_x_cuts,
                        );
                    }
                    if let Some(idx) = sel.extra_index {
                        for &(wc1, wc2) in idx.extra_whole_col_intervals() {
                            x_strip.project_index_range(wc1, wc2, &mut whole_col_x_cuts);
                        }
                    }
                    let whole_col_x_cuts = merge_f32_spans(whole_col_x_cuts);
                    let final_v_x = subtract_span_lists(&v_x_bands, &whole_col_x_cuts);
                    let mut y_gaps = Vec::new();
                    subtract_1d_spans(qclip.top(), qclip.bottom(), &h_y_bands, &mut y_gaps);
                    for &(vx0, vx1) in &final_v_x {
                        for &(gy0, gy1) in &y_gaps {
                            rects.push(Rect::from_min_max(
                                Pos2::new(vx0, gy0),
                                Pos2::new(vx1, gy1),
                            ));
                        }
                    }
                } else if !has_extra {
                    // 仅高亮列模式（单选区快路径）
                    let mut v_x_bands: Vec<(f32, f32)> = Vec::new();
                    for cell in &spot_cols {
                        push_merged_span(&mut v_x_bands, cell.lo, cell.hi);
                    }
                    let mut y_cuts = Vec::new();
                    if let Some(&p) = cutouts.first() {
                        y_strip.project_index_range(p.0, p.2, &mut y_cuts);
                        y_cuts = merge_f32_spans(y_cuts);
                    }
                    let mut y_segs = Vec::new();
                    subtract_1d_spans(qclip.top(), qclip.bottom(), &y_cuts, &mut y_segs);
                    for &(vx0, vx1) in &v_x_bands {
                        for &(vy0, vy1) in &y_segs {
                            rects.push(Rect::from_min_max(
                                Pos2::new(vx0, vy0),
                                Pos2::new(vx1, vy1),
                            ));
                        }
                    }
                } else {
                    // 仅高亮列模式（多选区通用路径）：逐列 1D 抠除并横向合并相同 Y 分段的相邻列
                    let mut coalesced: Vec<(f32, f32, Vec<(f32, f32)>)> = Vec::new();
                    let mut col_cuts = Vec::new();
                    let mut col_segs = Vec::new();
                    for &cell in &spot_cols {
                        col_cuts.clear();
                        for &c in &cutouts {
                            if cell.idx >= c.1 && cell.idx <= c.3 {
                                y_strip.project_index_range(c.0, c.2, &mut col_cuts);
                            }
                        }
                        let merged_cuts = merge_f32_spans(std::mem::take(&mut col_cuts));
                        subtract_1d_spans(qclip.top(), qclip.bottom(), &merged_cuts, &mut col_segs);
                        if col_segs.is_empty() {
                            continue;
                        }
                        if let Some(last) = coalesced.last_mut()
                            && cell.lo <= last.1 + 0.5
                            && spans_approx_eq(&last.2, &col_segs)
                        {
                            last.1 = last.1.max(cell.hi);
                        } else {
                            coalesced.push((cell.lo, cell.hi, col_segs.clone()));
                        }
                    }
                    for (vx0, vx1, segs) in coalesced {
                        for (vy0, vy1) in segs {
                            rects.push(Rect::from_min_max(
                                Pos2::new(vx0, vy0),
                                Pos2::new(vx1, vy1),
                            ));
                        }
                    }
                }
            }

            if !rects.is_empty() {
                out.push((qclip, rects));
            }
        }
    }

    out
}

/// 将计算得到的聚光灯分象限矩形批量绘制到画布上。
pub(crate) fn paint_spotlight_quads(
    painter: &egui::Painter,
    quads: &[(Rect, Vec<Rect>)],
    color: Color32,
) {
    for (qclip, rects) in quads {
        if rects.is_empty() {
            continue;
        }
        let pt = painter.with_clip_rect(*qclip);
        for &r in rects {
            pt.rect_filled(r, 0.0, color);
        }
    }
}

// ============================================================================
// 统一聚光灯设置浮层（状态栏 / 视图功能区 / 精简功能区 / 命令面板共用，零 SheetApp 字段）
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PopoverPlacement {
    /// 锚定在触发按钮上方（状态栏）
    AboveRight,
    /// 锚定在触发按钮下方（功能区 / 精简功能区）
    BelowLeft,
    /// 居中或顶栏下方（命令面板 / 溢出菜单无具体按钮坐标时）
    CenterTop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PopoverSource {
    StatusBar,
    Ribbon,
    CompactRibbon,
    Command,
}

#[derive(Clone, Copy, Debug)]
struct PopoverState {
    anchor: Rect,
    placement: PopoverPlacement,
    source: PopoverSource,
}

fn popover_state_id() -> egui::Id {
    egui::Id::new("cellan_spotlight_popover_state")
}

fn popover_pass_id() -> egui::Id {
    egui::Id::new("cellan_spotlight_popover_pass")
}

fn popover_custom_open_id() -> egui::Id {
    egui::Id::new("cellan_spotlight_popover_custom_open")
}

fn popover_dirty_save_id() -> egui::Id {
    egui::Id::new("cellan_spotlight_popover_dirty_save")
}

pub(crate) fn is_popover_open(ctx: &egui::Context) -> bool {
    ctx.data(|d| {
        d.get_temp::<Option<PopoverState>>(popover_state_id())
            .flatten()
            .is_some()
    })
}

pub(crate) fn close_popover(ctx: &egui::Context) {
    ctx.data_mut(|d| {
        d.remove_temp::<Option<PopoverState>>(popover_state_id());
        d.remove_temp::<bool>(popover_dirty_save_id());
    });
    ui_kit::clear_popup_dismiss_pass(ctx, popover_pass_id());
}

pub(crate) fn open_popover(
    ctx: &egui::Context,
    anchor: Rect,
    placement: PopoverPlacement,
    source: PopoverSource,
) {
    ctx.data_mut(|d| {
        d.insert_temp::<Option<PopoverState>>(
            popover_state_id(),
            Some(PopoverState {
                anchor,
                placement,
                source,
            }),
        );
    });
    ui_kit::clear_popup_dismiss_pass(ctx, popover_pass_id());
    ctx.request_repaint();
}

pub(crate) fn toggle_popover(
    ctx: &egui::Context,
    anchor: Rect,
    placement: PopoverPlacement,
    source: PopoverSource,
) {
    let same_source = ctx.data(|d| {
        d.get_temp::<Option<PopoverState>>(popover_state_id())
            .flatten()
            .is_some_and(|st| st.source == source)
    });
    if same_source {
        close_popover(ctx);
    } else {
        open_popover(ctx, anchor, placement, source);
    }
}

/// 渲染聚光灯设置浮层（返回本帧是否保持打开）。
pub(crate) fn draw_popover(
    ctx: &egui::Context,
    pal: ThemePalette,
    live_status_anchor: Option<Rect>,
    prefs: &mut UiPrefs,
) -> bool {
    let Some(mut state) = ctx.data(|d| {
        d.get_temp::<Option<PopoverState>>(popover_state_id())
            .flatten()
    }) else {
        return false;
    };

    if state.source == PopoverSource::StatusBar
        && let Some(live) = live_status_anchor
    {
        state.anchor = live;
        ctx.data_mut(|d| d.insert_temp::<Option<PopoverState>>(popover_state_id(), Some(state)));
    }

    let screen = ctx.screen_rect();
    let pop_w = 276.0_f32.min((screen.width() - 16.0).max(220.0));
    let max_h = (screen.height() - 56.0).clamp(200.0, 660.0);
    let pop_id = egui::Id::new("spotlight_settings_popover");
    let enter = ui_kit::anim_enter(ctx, pop_id);
    let is_hc = pal.theme == AppTheme::HighContrast;

    let (pivot, fixed_pos) = match state.placement {
        PopoverPlacement::AboveRight => {
            let right_x = state.anchor.right().clamp(
                screen.left() + pop_w + 8.0,
                (screen.right() - 8.0).max(screen.left() + pop_w + 8.0),
            );
            let bottom_y = (state.anchor.top() - 6.0 + (1.0 - enter) * 4.0).max(screen.top() + 36.0);
            (Align2::RIGHT_BOTTOM, Pos2::new(right_x, bottom_y))
        }
        PopoverPlacement::BelowLeft => {
            let left_x = state.anchor.left().clamp(
                screen.left() + 8.0,
                (screen.right() - pop_w - 8.0).max(screen.left() + 8.0),
            );
            let top_y = (state.anchor.bottom() + 4.0 - (1.0 - enter) * 3.0)
                .clamp(screen.top() + 8.0, (screen.bottom() - 220.0).max(screen.top() + 8.0));
            (Align2::LEFT_TOP, Pos2::new(left_x, top_y))
        }
        PopoverPlacement::CenterTop => {
            let cx = screen.center().x;
            let top_y = (screen.top() + ui_kit::TITLE_H + ui_kit::RIBBON_H + 8.0)
                .min((screen.bottom() - 220.0).max(screen.top() + 40.0));
            (Align2::CENTER_TOP, Pos2::new(cx, top_y))
        }
    };

    let mut custom_open = ctx.data(|d| d.get_temp::<bool>(popover_custom_open_id()).unwrap_or(false));
    let mut immediate_save = false;
    let mut deferred_save = false;

    let area = egui::Area::new(pop_id)
        .order(egui::Order::Foreground)
        .pivot(pivot)
        .fixed_pos(fixed_pos)
        .constrain_to(screen.shrink(6.0))
        .show(ctx, |ui| {
            ui_kit::popup_frame(ui.style())
                .shadow(ui_kit::popup_shadow(pal))
                .inner_margin(egui::Margin::same(12))
                .show(ui, |ui| {
                    ui.set_width(pop_w - 24.0);
                    egui::ScrollArea::vertical()
                        .id_salt("spotlight_settings_popover_scroll")
                        .max_height(max_h)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);

                            // 1. 顶部标题与总开关
                            ui.horizontal(|ui| {
                                ui.label(
                                    egui::RichText::new(crate::i18n::pick(
                                        "聚光灯设置",
                                        "Spotlight Settings",
                                    ))
                                    .font(ui_kit::medium_in(ctx, 13.0))
                                    .color(pal.text),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        let on = prefs.spotlight;
                                        let chip_lbl = if on {
                                            crate::i18n::pick("已开启", "On")
                                        } else {
                                            crate::i18n::pick("已关闭", "Off")
                                        };
                                        let tw = ui
                                            .painter()
                                            .layout_no_wrap(
                                                chip_lbl.to_owned(),
                                                FontId::proportional(11.0),
                                                pal.text,
                                            )
                                            .size()
                                            .x;
                                        let (r, resp) = ui.allocate_exact_size(
                                            Vec2::new((tw + 18.0).max(52.0), 22.0),
                                            Sense::click(),
                                        );
                                        if resp.hovered() {
                                            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                        }
                                        let (fill, border, ink) = if on {
                                            if is_hc {
                                                (pal.accent, pal.accent, pal.on_accent())
                                            } else {
                                                (pal.accent_tint, pal.accent, pal.accent)
                                            }
                                        } else {
                                            (
                                                if resp.hovered() {
                                                    pal.hover
                                                } else {
                                                    pal.surface_subtle()
                                                },
                                                pal.card_border,
                                                pal.text_weak,
                                            )
                                        };
                                        ui.painter().rect(
                                            r,
                                            11.0,
                                            fill,
                                            Stroke::new(1.0_f32, border),
                                            egui::StrokeKind::Inside,
                                        );
                                        ui.painter().text(
                                            r.center(),
                                            Align2::CENTER_CENTER,
                                            chip_lbl,
                                            if on {
                                                ui_kit::medium_in(ctx, 11.0)
                                            } else {
                                                FontId::proportional(11.0)
                                            },
                                            ink,
                                        );
                                        ui_kit::focus_ring(ui, &resp, r, 11.0);
                                        ui_kit::a11y_name(
                                            &resp,
                                            crate::i18n::pick("启用聚光灯", "Enable Spotlight"),
                                            true,
                                            Some(on),
                                        );
                                        if resp.clicked() {
                                            prefs.spotlight = !prefs.spotlight;
                                            immediate_save = true;
                                        }
                                    },
                                );
                            });

                            ui.add_space(2.0);

                            // 2. 高亮方式：行和列 / 仅高亮行 / 仅高亮列
                            ui.label(
                                egui::RichText::new(crate::i18n::pick(
                                    "高亮方式",
                                    "Highlight Mode",
                                ))
                                .size(11.0)
                                .color(pal.text_weak),
                            );
                            let cur_mode = SpotlightMode::from_u8(prefs.spotlight_mode);
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 5.0;
                                let seg_w = ((ui.available_width() - 10.0) / 3.0).max(60.0);
                                for mode in SpotlightMode::ALL {
                                    let selected = cur_mode == mode;
                                    let (r, resp) = ui.allocate_exact_size(
                                        Vec2::new(seg_w, 24.0),
                                        Sense::click(),
                                    );
                                    if resp.hovered() {
                                        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                    }
                                    let hov = ui_kit::anim_hover(
                                        ctx,
                                        resp.id.with("hov"),
                                        !selected && resp.hovered(),
                                    );
                                    let (fill, border, ink) = if selected {
                                        if is_hc {
                                            (pal.accent, pal.accent, pal.on_accent())
                                        } else {
                                            (pal.accent_tint, pal.accent, pal.accent)
                                        }
                                    } else {
                                        (
                                            ui_kit::lerp_color(
                                                pal.surface_subtle(),
                                                pal.hover,
                                                hov,
                                            ),
                                            ui_kit::lerp_color(
                                                pal.card_border,
                                                pal.accent,
                                                hov * 0.6,
                                            ),
                                            pal.text,
                                        )
                                    };
                                    ui.painter().rect(
                                        r,
                                        6.0,
                                        fill,
                                        Stroke::new(
                                            if selected { 1.25_f32 } else { 1.0_f32 },
                                            border,
                                        ),
                                        egui::StrokeKind::Inside,
                                    );
                                    ui.painter().text(
                                        r.center(),
                                        Align2::CENTER_CENTER,
                                        mode.label(),
                                        if selected {
                                            ui_kit::medium_in(ctx, 11.0)
                                        } else {
                                            FontId::proportional(11.0)
                                        },
                                        ink,
                                    );
                                    ui_kit::focus_ring(ui, &resp, r, 6.0);
                                    ui_kit::a11y_name(&resp, mode.a11y_label(), true, Some(selected));
                                    if resp.clicked() {
                                        prefs.spotlight_mode = mode as u8;
                                        prefs.spotlight = true;
                                        immediate_save = true;
                                    }
                                }
                            });

                            ui.add_space(2.0);

                            // 3. 聚光灯颜色（跟随主题色 + 8 预设圆点 + 自由拾色器）
                            let active_rgb = resolve_spotlight_rgb(prefs, pal);
                            let hex_text = format_hex_rgb(active_rgb);
                            ui.horizontal(|ui| {
                                ui.label(
                                    egui::RichText::new(crate::i18n::pick(
                                        "聚光灯颜色",
                                        "Spotlight Color",
                                    ))
                                    .size(11.0)
                                    .color(pal.text_weak),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.label(
                                            egui::RichText::new(&hex_text)
                                                .font(FontId::monospace(11.0))
                                                .color(pal.text_weak),
                                        );
                                        let (dot_r, _) = ui.allocate_exact_size(
                                            Vec2::splat(12.0),
                                            Sense::hover(),
                                        );
                                        let sw_col = Color32::from_rgb(
                                            active_rgb[0],
                                            active_rgb[1],
                                            active_rgb[2],
                                        );
                                        ui.painter().circle_filled(dot_r.center(), 5.0, sw_col);
                                        ui.painter().circle_stroke(
                                            dot_r.center(),
                                            5.0,
                                            Stroke::new(1.0_f32, pal.card_border),
                                        );
                                    },
                                );
                            });

                            // 跟随主题色按钮
                            let follow_theme = prefs.spotlight_color.is_none();
                            {
                                let (r, resp) = ui.allocate_exact_size(
                                    Vec2::new(ui.available_width(), 26.0),
                                    Sense::click(),
                                );
                                if resp.hovered() {
                                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                }
                                let hov = ui_kit::anim_hover(
                                    ctx,
                                    resp.id.with("hov"),
                                    !follow_theme && resp.hovered(),
                                );
                                let (fill, border) = if follow_theme {
                                    (
                                        if is_hc { pal.accent } else { pal.accent_tint },
                                        pal.accent,
                                    )
                                } else {
                                    (
                                        ui_kit::lerp_color(pal.surface_subtle(), pal.hover, hov),
                                        ui_kit::lerp_color(pal.card_border, pal.accent, hov * 0.5),
                                    )
                                };
                                ui.painter().rect(
                                    r,
                                    6.0,
                                    fill,
                                    Stroke::new(
                                        if follow_theme { 1.25_f32 } else { 1.0_f32 },
                                        border,
                                    ),
                                    egui::StrokeKind::Inside,
                                );
                                let dot_c = Pos2::new(r.left() + 14.0, r.center().y);
                                ui.painter().circle_filled(dot_c, 5.5, pal.accent);
                                ui.painter().circle_stroke(
                                    dot_c,
                                    5.5,
                                    Stroke::new(1.0_f32, pal.card_border),
                                );
                                let text_col = if follow_theme && is_hc {
                                    pal.on_accent()
                                } else if follow_theme {
                                    pal.accent
                                } else {
                                    pal.text
                                };
                                ui.painter().text(
                                    Pos2::new(r.left() + 26.0, r.center().y),
                                    Align2::LEFT_CENTER,
                                    crate::i18n::pick("跟随主题色", "Follow Theme Accent"),
                                    if follow_theme {
                                        ui_kit::medium_in(ctx, 11.0)
                                    } else {
                                        FontId::proportional(11.0)
                                    },
                                    text_col,
                                );
                                if follow_theme {
                                    let ck = Pos2::new(r.right() - 14.0, r.center().y);
                                    ui.painter().add(egui::Shape::line(
                                        vec![
                                            ck + Vec2::new(-3.5, 0.2),
                                            ck + Vec2::new(-1.0, 2.7),
                                            ck + Vec2::new(3.8, -2.8),
                                        ],
                                        Stroke::new(1.6_f32, text_col),
                                    ));
                                }
                                ui_kit::focus_ring(ui, &resp, r, 6.0);
                                ui_kit::a11y_name(
                                    &resp,
                                    crate::i18n::pick(
                                        "聚光灯颜色 跟随主题色",
                                        "Spotlight color Follow Theme Accent",
                                    ),
                                    true,
                                    Some(follow_theme),
                                );
                                if resp.clicked() {
                                    prefs.spotlight_color = None;
                                    prefs.spotlight = true;
                                    immediate_save = true;
                                }
                            }

                            // 8 个预设色圆点（单行均布）
                            ui.horizontal(|ui| {
                                let avail_w = ui.available_width();
                                let count = SPOTLIGHT_PRESETS.len() as f32;
                                let cell_sz = 26.0_f32;
                                let gap = ((avail_w - count * cell_sz) / (count - 1.0)).clamp(2.0, 8.0);
                                ui.spacing_mut().item_spacing.x = gap;
                                for preset in SPOTLIGHT_PRESETS {
                                    let selected = prefs.spotlight_color == Some(preset.rgb);
                                    let (r, resp) = ui.allocate_exact_size(
                                        Vec2::splat(cell_sz),
                                        Sense::click(),
                                    );
                                    if resp.hovered() {
                                        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                    }
                                    let swatch = Color32::from_rgb(
                                        preset.rgb[0],
                                        preset.rgb[1],
                                        preset.rgb[2],
                                    );
                                    let center = r.center();
                                    if selected {
                                        ui.painter().circle_stroke(
                                            center,
                                            11.5,
                                            Stroke::new(
                                                1.75_f32,
                                                if is_hc { pal.accent } else { swatch },
                                            ),
                                        );
                                    } else if resp.hovered() {
                                        ui.painter().circle_stroke(
                                            center,
                                            11.5,
                                            Stroke::new(1.25_f32, pal.card_border),
                                        );
                                    }
                                    ui.painter().circle_filled(center, 8.5, swatch);
                                    if selected {
                                        let check_ink =
                                            if egui::Rgba::from(swatch).intensity() > 0.35 {
                                                Color32::from_rgb(16, 22, 32)
                                            } else {
                                                Color32::WHITE
                                            };
                                        ui.painter().add(egui::Shape::line(
                                            vec![
                                                center + Vec2::new(-3.4, 0.2),
                                                center + Vec2::new(-0.9, 2.7),
                                                center + Vec2::new(3.6, -2.7),
                                            ],
                                            Stroke::new(1.6_f32, check_ink),
                                        ));
                                    }
                                    ui_kit::focus_ring(ui, &resp, r, 13.0);
                                    let a11y_lbl = preset.a11y_label();
                                    ui_kit::a11y_name(&resp, &a11y_lbl, true, Some(selected));
                                    if resp.on_hover_text(preset.label()).clicked() {
                                        prefs.spotlight_color = Some(preset.rgb);
                                        prefs.spotlight = true;
                                        immediate_save = true;
                                    }
                                }
                            });

                            // 4. 颜色浓度滑杆（5%–50%，支持一键恢复自动；置于自由选色上方避免展开时控件跳动）
                            let auto_pct = default_opacity_pct(pal.theme);
                            let is_auto = prefs.spotlight_opacity == 0;
                            ui.add_space(2.0);
                            ui.horizontal(|ui| {
                                ui.label(
                                    egui::RichText::new(crate::i18n::pick(
                                        "颜色浓度",
                                        "Highlight Opacity",
                                    ))
                                    .size(11.0)
                                    .color(pal.text_weak),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if is_auto {
                                            ui.label(
                                                egui::RichText::new(if crate::i18n::is_en() {
                                                    format!("Auto ({auto_pct}%)")
                                                } else {
                                                    format!("自动 ({auto_pct}%)")
                                                })
                                                .size(11.0)
                                                .color(pal.text_weak),
                                            );
                                        } else {
                                            let reset_lbl =
                                                crate::i18n::pick("恢复自动", "Reset Auto");
                                            let resp = ui_kit::link_button(ui, reset_lbl);
                                            ui_kit::a11y_name(
                                                &resp,
                                                crate::i18n::pick(
                                                    "聚光灯浓度恢复自动",
                                                    "Reset spotlight opacity to auto",
                                                ),
                                                true,
                                                None,
                                            );
                                            if resp.clicked() {
                                                prefs.spotlight_opacity = 0;
                                                immediate_save = true;
                                            }
                                        }
                                    },
                                );
                            });
                            let mut op_f = f32::from(effective_opacity_pct(prefs, pal.theme));
                            let slider_resp = ui.add(
                                ui_kit::VectorSlider::new(
                                    &mut op_f,
                                    f32::from(SPOTLIGHT_OPACITY_MIN)
                                        ..=f32::from(SPOTLIGHT_OPACITY_MAX),
                                )
                                .integer()
                                .suffix("%")
                                .a11y_label(crate::i18n::pick(
                                    "聚光灯颜色浓度",
                                    "Spotlight opacity",
                                )),
                            );
                            if slider_resp.changed() {
                                let next = op_f
                                    .round()
                                    .clamp(
                                        f32::from(SPOTLIGHT_OPACITY_MIN),
                                        f32::from(SPOTLIGHT_OPACITY_MAX),
                                    ) as u8;
                                prefs.spotlight_opacity = next;
                                prefs.spotlight = true;
                                deferred_save = true;
                            }

                            ui.add_space(2.0);
                            ui.separator();

                            // 5. 自由选色（自定义颜色折叠区，展开时使用紧凑宽度保证整屏可见）
                            {
                                let (r, resp) = ui.allocate_exact_size(
                                    Vec2::new(ui.available_width(), 26.0),
                                    Sense::click(),
                                );
                                if resp.hovered() {
                                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                }
                                let is_custom_non_preset = prefs.spotlight_color.is_some_and(|c| {
                                    !SPOTLIGHT_PRESETS.iter().any(|p| p.rgb == c)
                                });
                                let fill = if custom_open {
                                    pal.accent_tint
                                } else if resp.hovered() {
                                    pal.hover
                                } else {
                                    pal.surface_subtle()
                                };
                                let border = if custom_open || is_custom_non_preset {
                                    pal.accent
                                } else {
                                    pal.card_border
                                };
                                ui.painter().rect(
                                    r,
                                    6.0,
                                    fill,
                                    Stroke::new(1.0_f32, border),
                                    egui::StrokeKind::Inside,
                                );
                                let sw_rect = Rect::from_center_size(
                                    Pos2::new(r.left() + 14.0, r.center().y),
                                    Vec2::splat(12.0),
                                );
                                ui.painter().rect(
                                    sw_rect,
                                    3.0,
                                    Color32::from_rgb(
                                        active_rgb[0],
                                        active_rgb[1],
                                        active_rgb[2],
                                    ),
                                    Stroke::new(1.0_f32, pal.card_border),
                                    egui::StrokeKind::Inside,
                                );
                                ui.painter().text(
                                    Pos2::new(r.left() + 26.0, r.center().y),
                                    Align2::LEFT_CENTER,
                                    if custom_open {
                                        crate::i18n::pick("收起自由选色", "Hide Custom Color")
                                    } else {
                                        crate::i18n::pick("自由选色…", "Custom Color…")
                                    },
                                    FontId::proportional(11.0),
                                    if custom_open { pal.accent } else { pal.text },
                                );
                                // 右侧小箭头
                                let arrow_c = Pos2::new(r.right() - 12.0, r.center().y);
                                let dy = if custom_open { -2.0 } else { 2.0 };
                                ui.painter().add(egui::Shape::line(
                                    vec![
                                        arrow_c + Vec2::new(-3.5, -dy * 0.5),
                                        arrow_c + Vec2::new(0.0, dy),
                                        arrow_c + Vec2::new(3.5, -dy * 0.5),
                                    ],
                                    Stroke::new(1.3_f32, pal.text_weak),
                                ));
                                ui_kit::focus_ring(ui, &resp, r, 6.0);
                                ui_kit::a11y_name(
                                    &resp,
                                    crate::i18n::pick("聚光灯自由选色", "Spotlight custom color"),
                                    true,
                                    Some(custom_open),
                                );
                                if resp.clicked() {
                                    custom_open = !custom_open;
                                    ctx.data_mut(|d| {
                                        d.insert_temp::<bool>(popover_custom_open_id(), custom_open);
                                    });
                                }
                            }

                            if custom_open {
                                let mut rgb = active_rgb;
                                ui.add_space(2.0);
                                let changed = ui
                                    .scope(|ui| {
                                        ui.spacing_mut().slider_width =
                                            (ui.available_width() - 16.0).clamp(150.0, 210.0);
                                        ui_kit::inline_color_picker_rgb(ui, &mut rgb)
                                    })
                                    .inner;
                                if changed {
                                    prefs.spotlight_color = Some(rgb);
                                    prefs.spotlight = true;
                                    deferred_save = true;
                                }
                            }

                            ui.add_space(2.0);
                            ui.label(
                                egui::RichText::new(crate::i18n::pick(
                                    "选中多行或多列时自动联动高亮",
                                    "Highlights all selected rows and columns automatically",
                                ))
                                .size(10.0)
                                .color(pal.text_muted),
                            );
                        });
                });
        });

    if deferred_save {
        ctx.data_mut(|d| d.insert_temp::<bool>(popover_dirty_save_id(), true));
        ctx.request_repaint();
    }
    let has_pending_save =
        ctx.data(|d| d.get_temp::<bool>(popover_dirty_save_id()).unwrap_or(false));
    let pointer_down = ctx.input(|i| i.pointer.any_down());
    if immediate_save || (has_pending_save && !pointer_down) {
        prefs.save();
        ctx.data_mut(|d| d.insert_temp::<bool>(popover_dirty_save_id(), false));
        ctx.request_repaint();
    }

    let dismiss_rects = [state.anchor, area.response.rect];
    if ui_kit::should_dismiss_popup(ctx, popover_pass_id(), &dismiss_rects) {
        if ctx.data(|d| d.get_temp::<bool>(popover_dirty_save_id()).unwrap_or(false)) {
            prefs.save();
        }
        close_popover(ctx);
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::selection_index::{SelectionIndex, SelectionIndexKey};
    use crate::theme;

    fn uniform_strip(start: u32, count: u32, origin: f32, size: f32) -> AxisStrip {
        let cells = (start..start + count)
            .map(|i| {
                let lo = origin + (i - start) as f32 * size;
                VisibleCellSpan {
                    idx: i,
                    lo,
                    hi: lo + size,
                }
            })
            .collect();
        AxisStrip {
            clip_lo: origin,
            clip_hi: origin + count as f32 * size,
            cells,
        }
    }

    fn rects_overlap_2d(a: Rect, b: Rect) -> bool {
        a.min.x < b.max.x - 0.1
            && a.max.x > b.min.x + 0.1
            && a.min.y < b.max.y - 0.1
            && a.max.y > b.min.y + 0.1
    }

    fn assert_pairwise_disjoint(quads: &[(Rect, Vec<Rect>)]) {
        let mut all = Vec::new();
        for (clip, rs) in quads {
            for &r in rs {
                let c = r.intersect(*clip);
                assert!(c.width() > 0.0 && c.height() > 0.0, "empty rect emitted: {r:?}");
                all.push(c);
            }
        }
        for i in 0..all.len() {
            for j in (i + 1)..all.len() {
                assert!(
                    !rects_overlap_2d(all[i], all[j]),
                    "spotlight emitted overlapping rects (double-alpha risk): {:?} vs {:?}",
                    all[i],
                    all[j]
                );
            }
        }
    }

    fn point_covered(quads: &[(Rect, Vec<Rect>)], p: Pos2) -> bool {
        quads
            .iter()
            .any(|(clip, rs)| clip.contains(p) && rs.iter().any(|r| r.contains(p)))
    }

    #[test]
    fn spotlight_multi_row_selection_highlights_every_selected_row_without_double_alpha() {
        // 复现用户截图场景：选中 B9666:B9667（2 行 × 1 列）
        let x = [uniform_strip(0, 8, 50.0, 80.0)]; // cols A..H
        let y = [uniform_strip(9660, 15, 20.0, 22.0)]; // rows 9660..9674
        let sel = SpotlightSelection {
            primary: (9666, 1, 9667, 1),
            active_block: (9666, 1, 9666, 1),
            extra_index: None,
        };

        let quads = compute_spotlight_quads(&x, &y, &sel, SpotlightMode::Crosshair);
        assert_pairwise_disjoint(&quads);

        let cell_center = |r: u32, c: u32| {
            Pos2::new(
                50.0 + c as f32 * 80.0 + 40.0,
                20.0 + (r - 9660) as f32 * 22.0 + 11.0,
            )
        };
        // 第 9666 行与第 9667 行在 B 列左侧（A 列）和右侧（C..H 列）均须高亮
        for r in [9666u32, 9667u32] {
            assert!(point_covered(&quads, cell_center(r, 0)), "row {r} col A must be lit");
            assert!(point_covered(&quads, cell_center(r, 2)), "row {r} col C must be lit");
            assert!(point_covered(&quads, cell_center(r, 7)), "row {r} col H must be lit");
            // 选中格 B9666 / B9667 本身抠除，避免双重叠暗
            assert!(
                !point_covered(&quads, cell_center(r, 1)),
                "selected cell B{r} must be cut out"
            );
        }
        // B 列在选区上方和下方均须高亮，相邻未选行 C9665 / C9668 不得高亮
        assert!(point_covered(&quads, cell_center(9665, 1)));
        assert!(point_covered(&quads, cell_center(9668, 1)));
        assert!(!point_covered(&quads, cell_center(9665, 2)));
        assert!(!point_covered(&quads, cell_center(9668, 2)));
    }

    #[test]
    fn spotlight_modes_rows_cols_and_2d_block_selection() {
        let x = [uniform_strip(0, 6, 0.0, 50.0)];
        let y = [uniform_strip(0, 6, 0.0, 20.0)];
        let sel = SpotlightSelection {
            primary: (1, 1, 2, 3), // B2:D3
            active_block: (1, 1, 1, 1),
            extra_index: None,
        };
        let center = |r: u32, c: u32| Pos2::new(c as f32 * 50.0 + 25.0, r as f32 * 20.0 + 10.0);

        // Rows only
        let rows_q = compute_spotlight_quads(&x, &y, &sel, SpotlightMode::Rows);
        assert_pairwise_disjoint(&rows_q);
        assert!(point_covered(&rows_q, center(1, 0)));
        assert!(point_covered(&rows_q, center(2, 5)));
        assert!(!point_covered(&rows_q, center(1, 2))); // inside selection
        assert!(!point_covered(&rows_q, center(0, 1))); // col band off

        // Cols only
        let cols_q = compute_spotlight_quads(&x, &y, &sel, SpotlightMode::Cols);
        assert_pairwise_disjoint(&cols_q);
        assert!(point_covered(&cols_q, center(0, 1)));
        assert!(point_covered(&cols_q, center(5, 3)));
        assert!(!point_covered(&cols_q, center(2, 2))); // inside selection
        assert!(!point_covered(&cols_q, center(1, 0))); // row band off

        // Crosshair
        let cross_q = compute_spotlight_quads(&x, &y, &sel, SpotlightMode::Crosshair);
        assert_pairwise_disjoint(&cross_q);
        assert!(point_covered(&cross_q, center(1, 0)));
        assert!(point_covered(&cross_q, center(2, 5)));
        assert!(point_covered(&cross_q, center(0, 1)));
        assert!(point_covered(&cross_q, center(5, 3)));
        assert!(!point_covered(&cross_q, center(1, 1)));
        assert!(!point_covered(&cross_q, center(2, 3)));
        assert!(!point_covered(&cross_q, center(4, 4)));
    }

    #[test]
    fn spotlight_multi_area_and_5000_fragmented_extra_sel_disjoint_and_viewport_culled() {
        let x = [uniform_strip(0, 8, 0.0, 50.0)];
        let y = [uniform_strip(5000, 20, 0.0, 20.0)];
        let extra: Vec<CellRect> = (1..5000u32).map(|i| (i * 2, 3, i * 2, 3)).collect();
        let key = SelectionIndexKey::compute(1, 0, (5001, 1, 5001, 1), 1, &extra);
        let idx = SelectionIndex::build(key, &extra, false, |_, _| None, |r| r);
        let sel = SpotlightSelection {
            primary: (5001, 1, 5001, 1),
            active_block: (5001, 1, 5001, 1),
            extra_index: Some(&idx),
        };

        let quads = compute_spotlight_quads(&x, &y, &sel, SpotlightMode::Crosshair);
        assert_pairwise_disjoint(&quads);
        let center =
            |r: u32, c: u32| Pos2::new(c as f32 * 50.0 + 25.0, (r - 5000) as f32 * 20.0 + 10.0);
        // Primary row 5001 & extra row 5002 both lit across unselected columns (including crossings!)
        assert!(point_covered(&quads, center(5001, 3))); // crossing of row 5001 and col 3: lit once!
        assert!(point_covered(&quads, center(5002, 1))); // crossing of row 5002 and col 1: lit once!
        assert!(!point_covered(&quads, center(5001, 1))); // primary cell cut out
        assert!(!point_covered(&quads, center(5002, 3))); // extra cell cut out
        // Unselected odd row 5003: only cols 1 & 3 lit
        assert!(point_covered(&quads, center(5003, 1)));
        assert!(point_covered(&quads, center(5003, 3)));
        assert!(!point_covered(&quads, center(5003, 5)));
    }

    #[test]
    fn spotlight_whole_row_col_and_sheet_do_not_flood_canvas() {
        let x = [uniform_strip(0, 6, 0.0, 50.0)];
        let y = [uniform_strip(0, 6, 0.0, 20.0)];
        let center = |r: u32, c: u32| Pos2::new(c as f32 * 50.0 + 25.0, r as f32 * 20.0 + 10.0);

        // Whole row 2 (active cell A3 = (2, 0)): only col 0 gets vertical guide, cols 1..5 are NOT flooded!
        let whole_row_sel = SpotlightSelection {
            primary: (2, 0, 2, MAX_COLS - 1),
            active_block: (2, 0, 2, 0),
            extra_index: None,
        };
        let wr_q = compute_spotlight_quads(&x, &y, &whole_row_sel, SpotlightMode::Crosshair);
        assert_pairwise_disjoint(&wr_q);
        assert!(point_covered(&wr_q, center(0, 0)));
        assert!(point_covered(&wr_q, center(4, 0)));
        assert!(!point_covered(&wr_q, center(0, 3)), "whole-row selection must not flood other columns");

        // Whole col 2 (active cell C1 = (0, 2)): only row 0 gets horizontal guide, rows 1..5 are NOT flooded!
        let whole_col_sel = SpotlightSelection {
            primary: (0, 2, MAX_ROWS - 1, 2),
            active_block: (0, 2, 0, 2),
            extra_index: None,
        };
        let wc_q = compute_spotlight_quads(&x, &y, &whole_col_sel, SpotlightMode::Crosshair);
        assert_pairwise_disjoint(&wc_q);
        assert!(point_covered(&wc_q, center(0, 0)));
        assert!(point_covered(&wc_q, center(0, 4)));
        assert!(!point_covered(&wc_q, center(3, 0)), "whole-col selection must not flood other rows");

        // Whole sheet (Ctrl+A): emits nothing
        let all_sel = SpotlightSelection {
            primary: (0, 0, MAX_ROWS - 1, MAX_COLS - 1),
            active_block: (0, 0, 0, 0),
            extra_index: None,
        };
        assert!(compute_spotlight_quads(&x, &y, &all_sel, SpotlightMode::Crosshair).is_empty());
    }

    #[test]
    fn spotlight_frozen_panes_and_page_gaps_clip_cleanly_without_bleed() {
        // Frozen row 0 (y=0..20) + body rows 50..54 (y=20..120), selection spans row 0 and rows 50..51
        let x = [uniform_strip(0, 4, 0.0, 50.0)];
        let y = [
            uniform_strip(0, 1, 0.0, 20.0),
            uniform_strip(50, 5, 20.0, 20.0),
        ];
        let sel = SpotlightSelection {
            primary: (0, 1, 51, 1),
            active_block: (0, 1, 0, 1),
            extra_index: None,
        };
        let quads = compute_spotlight_quads(&x, &y, &sel, SpotlightMode::Crosshair);
        assert_pairwise_disjoint(&quads);
        // Frozen row 0 & body rows 50..51 lit horizontally outside col 1
        assert!(point_covered(&quads, Pos2::new(25.0, 10.0)));
        assert!(point_covered(&quads, Pos2::new(125.0, 30.0)));
        assert!(point_covered(&quads, Pos2::new(125.0, 50.0)));
        // Body row 52 (y=60..80) NOT lit in col 2, ONLY in col 1
        assert!(!point_covered(&quads, Pos2::new(125.0, 70.0)));
        assert!(point_covered(&quads, Pos2::new(75.0, 70.0)));

        // Page Layout gap between row 1 (y=20..40) and row 2 (y=66..86): gap y=40..66 must stay unlit
        let paged_y = [AxisStrip {
            clip_lo: 0.0,
            clip_hi: 120.0,
            cells: vec![
                VisibleCellSpan { idx: 0, lo: 0.0, hi: 20.0 },
                VisibleCellSpan { idx: 1, lo: 20.0, hi: 40.0 },
                VisibleCellSpan { idx: 2, lo: 66.0, hi: 86.0 },
                VisibleCellSpan { idx: 3, lo: 86.0, hi: 106.0 },
            ],
        }];
        let paged_sel = SpotlightSelection {
            primary: (1, 1, 2, 1),
            active_block: (1, 1, 1, 1),
            extra_index: None,
        };
        let paged_q = compute_spotlight_quads(&x, &paged_y, &paged_sel, SpotlightMode::Rows);
        assert_pairwise_disjoint(&paged_q);
        assert!(point_covered(&paged_q, Pos2::new(125.0, 30.0))); // row 1
        assert!(point_covered(&paged_q, Pos2::new(125.0, 76.0))); // row 2
        assert!(!point_covered(&paged_q, Pos2::new(125.0, 53.0)), "inter-page gap must not be tinted");
    }

    #[test]
    fn spotlight_color_and_opacity_resolution_respects_custom_and_theme() {
        let light = theme::palette_for_accent(AppTheme::Light, theme::AppAccent::Cobalt);
        let dark = theme::palette_for_accent(AppTheme::Dark, theme::AppAccent::Cobalt);

        let mut prefs = UiPrefs::default();
        assert_eq!(resolve_spotlight_rgb(&prefs, light), [light.accent.r(), light.accent.g(), light.accent.b()]);
        assert_eq!(effective_opacity_pct(&prefs, AppTheme::Light), 13);
        assert_eq!(effective_opacity_pct(&prefs, AppTheme::Dark), 18);
        assert_eq!(effective_opacity_pct(&prefs, AppTheme::HighContrast), 22);
        assert_eq!(
            resolve_spotlight_color(&prefs, dark),
            dark.accent.gamma_multiply(0.18)
        );

        prefs.spotlight_color = Some([0x22, 0xC5, 0x5E]);
        prefs.spotlight_opacity = 30;
        assert_eq!(resolve_spotlight_rgb(&prefs, light), [0x22, 0xC5, 0x5E]);
        assert_eq!(
            resolve_spotlight_color(&prefs, light),
            Color32::from_rgb(0x22, 0xC5, 0x5E).gamma_multiply(0.30)
        );
    }
}
