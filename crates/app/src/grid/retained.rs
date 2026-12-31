//! Cached cell layout and rendering shared by the body and frozen panes.
use super::*;

pub(crate) struct CellRenderCtx<'a> {
    pub(crate) wb: &'a Workbook,
    pub(crate) sheet_idx: usize,
    pub(crate) layout_zoom: f32,
    pub(crate) font_zoom: f32,
    pub(crate) paint_scale: f32,
    pub(crate) show_formulas: bool,
    pub(crate) text_spill: bool,
    pub(crate) tabular_nums: bool,
    pub(crate) ec_bg: bool,
    pub(crate) ec_color: Color32,
    pub(crate) error_marks: &'a std::collections::HashSet<(u32, u32)>,
    pub(crate) net_site: Option<u32>,
    pub(crate) locks: &'a sheetcore::sync::LockTable,
    pub(crate) has_notes: bool,
    pub(crate) has_spanned_links: bool,
    pub(crate) cf_map: &'a std::collections::HashMap<(u32, u32), sheetcore::cf::Overlay>,
    pub(crate) grid_pal: theme::ThemePalette,
    pub(crate) painter: &'a egui::Painter,
    pub(crate) live_preview: Option<&'a crate::wps_menus::LiveStylePreview>,
    pub(crate) preview_rects: &'a [(u32, u32, u32, u32)],
    pub(crate) preview_table_rect: Option<(u32, u32, u32, u32, bool)>,
}

impl CellRenderCtx<'_> {
    #[inline]
    pub(crate) fn cell_has_live_preview(&self, r: u32, c: u32) -> bool {
        let Some(preview) = self.live_preview else {
            return false;
        };
        if preview.table_style_name.is_some() {
            self.preview_table_rect.is_some_and(|(r1, c1, r2, c2, _)| {
                r >= r1 && r <= r2 && c >= c1 && c <= c2
            })
        } else {
            self.preview_rects
                .iter()
                .any(|&(r1, c1, r2, c2)| r >= r1 && r <= r2 && c >= c1 && c <= c2)
        }
    }
}

pub(super) struct PreviewOverlay {
    pub(super) style: sheetcore::style::CellStyle,
    pub(super) table_header: Option<bool>,
    pub(super) table_total: Option<bool>,
    pub(super) table_fill: Option<Option<Color32>>,
    pub(super) clear_pattern: bool,
}

/// 表格动态视觉样式（纯渲染期按 `TableStyle` 解析，不回写单元格样式表）：
/// 表头填充与加粗、数据区隔行条纹、以及汇总行加粗与上细线 / 下双线边框。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct TableCellStyle {
    pub(super) is_header: bool,
    pub(super) is_total: bool,
    pub(super) fill: Option<Color32>,
    pub(super) borders: [Option<sheetcore::style::Border>; 4],
}

/// 表格汇总行上下边框按当前画布主题适配的颜色：
/// - 浅色 / 护眼 / 深色亮纸画布：取表格主色（`hdr_rgb`，对齐 Excel `TableStyleMedium*` 汇总线）
/// - 深色暗底画布：取较亮的表格边框色（`border_rgb`），保证深色网格底清晰可读
/// - 高对比度主题：取主题前景字色 `pal.text`
#[inline]
pub(super) fn theme_table_totals_border_rgb(
    hdr_rgb: [u8; 3],
    border_rgb: [u8; 3],
    pal: theme::ThemePalette,
) -> [u8; 3] {
    match pal.theme.resolve() {
        theme::AppTheme::HighContrast => [pal.text.r(), pal.text.g(), pal.text.b()],
        theme::AppTheme::Dark if is_dark_canvas(pal) => border_rgb,
        _ => hdr_rgb,
    }
}

/// 解析单个表格单元格在当前主题下的动态 TableStyle 视觉属性。
pub(super) fn resolve_table_cell_style(
    table: Option<&sheetcore::table::Table>,
    r: u32,
    has_explicit_fill: bool,
    pal: theme::ThemePalette,
) -> TableCellStyle {
    let Some(t) = table else {
        return TableCellStyle::default();
    };
    let is_header = t.header_row && r == t.range.0;
    let is_total = t.totals_row && r == t.range.2 && !is_header;
    let (hdr_rgb, _, stripe_even, stripe_odd, border_rgb) =
        sheetcore::table::table_style_palette(&t.style_name);
    let fill = if has_explicit_fill {
        None
    } else if is_header {
        theme_table_fill(true, Some(hdr_rgb), pal)
    } else if is_total {
        // 汇总行不套用数据区隔行条纹底色，保持干净底面以突出加粗文字与上单下双汇总线（对齐 Excel TableStyle）
        None
    } else if t.header_row {
        let row_rgb = if (r - t.range.0 - 1) % 2 == 1 {
            stripe_even
        } else {
            stripe_odd
        };
        theme_table_fill(false, row_rgb, pal)
    } else {
        None
    };
    let mut borders = [None; 4];
    if is_total {
        let color = theme_table_totals_border_rgb(hdr_rgb, border_rgb, pal);
        borders[sheetcore::style::BorderSide::Top.idx()] = Some(sheetcore::style::Border {
            style: 1,
            color,
        });
        borders[sheetcore::style::BorderSide::Bottom.idx()] = Some(sheetcore::style::Border {
            style: 4,
            color,
        });
    }
    TableCellStyle {
        is_header,
        is_total,
        fill,
        borders,
    }
}

/// Cache only the automatically inferred region. Table membership and totals
/// are read from the current model even if its cell storage has not changed.
#[derive(Clone)]
struct PreviewRegion {
    sheet_id: u64,
    cells: sheetcore::store::CellVersion,
    anchor: (u32, u32),
    rect: CellRect,
}

fn preview_region(
    ctx: &egui::Context,
    sh: &sheetcore::Sheet,
    anchor: (u32, u32),
    infer: impl FnOnce(&sheetcore::Sheet, u32, u32) -> CellRect,
) -> CellRect {
    let id = egui::Id::new("grid_table_preview_region");
    if let Some(hit) = ctx.data(|d| d.get_temp::<PreviewRegion>(id))
        && hit.sheet_id == sh.identity
        && hit.anchor == anchor
        && &hit.cells == sh.cell_version()
    {
        return hit.rect;
    }
    let rect = infer(sh, anchor.0, anchor.1);
    ctx.data_mut(|d| d.insert_temp(id, PreviewRegion {
        sheet_id: sh.identity,
        cells: sh.cell_version().clone(),
        anchor,
        rect,
    }));
    rect
}

/// 计算套用表格样式实时预览的目标矩形 `(r1, c1, r2, c2, has_totals_row)`（零模型修改）。
pub(super) fn compute_preview_table_rect(
    ctx: &egui::Context,
    sh: &sheetcore::Sheet,
    sel_rect: (u32, u32, u32, u32),
    anchor: (u32, u32),
) -> (u32, u32, u32, u32, bool) {
    if let Some(t) = crate::structural_ops::table_at_anchor(sh, anchor) {
        return (t.range.0, t.range.1, t.range.2, t.range.3, t.totals_row);
    }
    let (r1, c1, r2, c2) = sel_rect;
    if r1 == r2 && c1 == c2 {
        let reg = preview_region(ctx, sh, (r1, c1), sheetcore::sort_filter::current_region);
        if reg.2 > reg.0 && reg.3 > reg.1 {
            return (reg.0, reg.1, reg.2, reg.3, false);
        }
    }
    (r1, c1, r2, c2, false)
}

/// 纯渲染期实时样式预览叠加（绝不修改 `Workbook` / `Sheet` / `UndoStack` / `dirty` / `Net`）。
pub(super) fn apply_live_preview_to_cell(
    base_style: &sheetcore::style::CellStyle,
    preview: &crate::wps_menus::LiveStylePreview,
    preview_rects: &[(u32, u32, u32, u32)],
    preview_table_rect: Option<(u32, u32, u32, u32, bool)>,
    r: u32,
    c: u32,
    pal: theme::ThemePalette,
) -> Option<PreviewOverlay> {
    if let Some(style_name) = preview.table_style_name.as_deref() {
        let (r1, c1, r2, c2, has_totals) = preview_table_rect?;
        if !(r >= r1 && r <= r2 && c >= c1 && c <= c2) {
            return None;
        }
        let (hdr_fill, hdr_fg, stripe_even, stripe_odd, border_col) =
            sheetcore::table::table_style_palette(style_name);
        let mut st = base_style.clone();
        let is_header = r == r1;
        let is_total = has_totals && r == r2 && r2 > r1;
        let eff_table_fill = if is_header {
            st.bold = true;
            st.color = hdr_fg;
            theme_table_fill(true, Some(hdr_fill), pal)
        } else if is_total {
            st.bold = true;
            st.color = [0, 0, 0];
            None
        } else {
            st.bold = false;
            st.color = [0, 0, 0];
            let row_rgb = if (r - r1) % 2 == 1 {
                stripe_odd
            } else {
                stripe_even
            };
            theme_table_fill(false, row_rgb, pal)
        };
        st.fill = eff_table_fill.map(|c32| [c32.r(), c32.g(), c32.b()]);
        if is_total {
            let total_col = theme_table_totals_border_rgb(hdr_fill, border_col, pal);
            st.border[sheetcore::style::BorderSide::Top.idx()] = sheetcore::style::Border {
                style: 1,
                color: total_col,
            };
            st.border[sheetcore::style::BorderSide::Bottom.idx()] = sheetcore::style::Border {
                style: 4,
                color: total_col,
            };
        } else {
            let b = sheetcore::style::Border {
                style: 1,
                color: border_col,
            };
            st.border[sheetcore::style::BorderSide::Top.idx()] = b;
            st.border[sheetcore::style::BorderSide::Bottom.idx()] = b;
        }
        return Some(PreviewOverlay {
            style: st,
            table_header: Some(is_header),
            table_total: Some(is_total),
            table_fill: Some(eff_table_fill),
            clear_pattern: true,
        });
    }

    if !preview_rects
        .iter()
        .any(|&(r1, c1, r2, c2)| r >= r1 && r <= r2 && c >= c1 && c <= c2)
    {
        return None;
    }
    let mut st = base_style.clone();
    preview.apply_to_style(&mut st);
    let clear_pattern = preview.clear_fill || preview.fill.is_some();
    Some(PreviewOverlay {
        style: st,
        table_header: None,
        table_total: None,
        table_fill: None,
        clear_pattern,
    })
}

/// 当深色模式下用户启用「保留亮色表格纸张」(`paper_canvas_in_dark`) 时，
/// 返回亮色纸张画布 (`grid_bg` / `grid_line` / `default_cell_text`)，同时完整保留深色应用外壳配色；
/// 高对比度、浅色与护眼主题始终原样返回。
#[inline]
pub(crate) fn effective_grid_palette(
    pal: theme::ThemePalette,
    paper_canvas_in_dark: bool,
) -> theme::ThemePalette {
    if !paper_canvas_in_dark || pal.theme.resolve() != theme::AppTheme::Dark {
        return pal;
    }
    let light = theme::palette_for(theme::AppTheme::Light);
    theme::ThemePalette {
        grid_bg: light.grid_bg,
        grid_line: light.grid_line,
        default_cell_text: light.default_cell_text,
        ..pal
    }
}

/// 将画布行高密度档位映射为视觉行高缩放系数：
/// - `0`（紧凑 Compact）：`0.92`
/// - `1`（标准 Standard，默认）：`1.0`
/// - `2`（舒适 Comfortable）：`1.18`
#[inline]
pub(crate) fn density_row_scale(density: u8) -> f32 {
    match density {
        0 => 0.92,
        2 => 1.18,
        _ => 1.0,
    }
}

#[inline]
pub(super) fn hyperlink_color(pal: theme::ThemePalette) -> Color32 {
    match pal.theme.resolve() {
        theme::AppTheme::Light | theme::AppTheme::System => Color32::from_rgb(5, 99, 193),
        theme::AppTheme::EyeCare => Color32::from_rgb(14, 92, 168),
        theme::AppTheme::Dark => {
            if is_dark_canvas(pal) {
                Color32::from_rgb(120, 186, 255)
            } else {
                Color32::from_rgb(5, 99, 193)
            }
        }
        theme::AppTheme::HighContrast => Color32::from_rgb(120, 225, 255),
    }
}

#[inline]
pub(super) fn note_triangle_color(pal: theme::ThemePalette) -> Color32 {
    match pal.theme {
        theme::AppTheme::HighContrast => pal.err_fg,
        theme::AppTheme::Dark if is_dark_canvas(pal) => Color32::from_rgb(248, 113, 113),
        _ => Color32::from_rgb(208, 32, 32),
    }
}

#[inline]
pub(super) fn relative_luminance(col: Color32) -> f32 {
    let ch = |u: u8| {
        let s = u as f32 / 255.0;
        if s <= 0.03928 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * ch(col.r()) + 0.7152 * ch(col.g()) + 0.0722 * ch(col.b())
}

#[inline]
pub(super) fn contrast_ratio(a: Color32, b: Color32) -> f32 {
    let (la, lb) = (relative_luminance(a), relative_luminance(b));
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

#[inline]
pub(super) fn is_dark_canvas(pal: theme::ThemePalette) -> bool {
    pal.theme.is_dark() && relative_luminance(pal.grid_bg) < 0.24
}

/// 低亮度中性深灰/炭黑文字判定（如 `#333333` / `#262626` / `#1F2937` / `#595959`）：
/// 相对亮度 `< 0.14` 且通道彩度 `max - min <= 38`，与显式红/蓝/绿等语义彩色文字清晰区分。
#[inline]
fn is_dark_charcoal_rgb(rgb: [u8; 3]) -> bool {
    let fg = Color32::from_rgb(rgb[0], rgb[1], rgb[2]);
    let max_ch = rgb[0].max(rgb[1]).max(rgb[2]);
    let min_ch = rgb[0].min(rgb[1]).min(rgb[2]);
    let chroma = max_ch - min_ch;
    relative_luminance(fg) < 0.14 && chroma <= 38
}

#[inline]
pub(crate) fn resolve_cell_text_color(
    base_color: [u8; 3],
    is_link: bool,
    explicit_color: bool,
    is_cf_fill_only: bool,
    bg_fill: Option<Color32>,
    pal: theme::ThemePalette,
) -> Color32 {
    let dark_canvas = is_dark_canvas(pal);
    if is_link {
        let link = hyperlink_color(pal);
        if let Some(bg) = bg_fill
            && contrast_ratio(link, bg) < 2.6
        {
            return if relative_luminance(bg) < 0.24 {
                Color32::from_rgb(148, 210, 255)
            } else {
                Color32::from_rgb(5, 82, 168)
            };
        }
        return link;
    }
    if let Some(bg) = bg_fill {
        let fg = Color32::from_rgb(base_color[0], base_color[1], base_color[2]);
        let bg_is_dark = relative_luminance(bg) < 0.24;
        let need_contrast_adapt = (!explicit_color && base_color == [0, 0, 0])
            || (is_cf_fill_only && contrast_ratio(fg, bg) < 3.0)
            || (dark_canvas
                && bg_is_dark
                && is_dark_charcoal_rgb(base_color)
                && contrast_ratio(fg, bg) < 3.0);
        if need_contrast_adapt {
            return if bg_is_dark {
                if pal.theme == theme::AppTheme::HighContrast {
                    pal.text
                } else {
                    Color32::from_rgb(244, 246, 250)
                }
            } else {
                Color32::from_rgb(20, 24, 31)
            };
        }
        return fg;
    }
    if dark_canvas {
        if base_color == [0, 0, 0] {
            return pal.default_cell_text;
        }
        if is_dark_charcoal_rgb(base_color) {
            if pal.theme == theme::AppTheme::HighContrast {
                return pal.default_cell_text;
            }
            let lum = relative_luminance(Color32::from_rgb(
                base_color[0],
                base_color[1],
                base_color[2],
            ));
            let t = (lum / 0.14).clamp(0.0, 1.0) * 0.65;
            return pal.default_cell_text.lerp_to_gamma(pal.text_weak, t);
        }
    } else if !explicit_color && base_color == [0, 0, 0] {
        return pal.default_cell_text;
    }
    Color32::from_rgb(base_color[0], base_color[1], base_color[2])
}

#[inline]
pub(super) fn resolve_error_mark_color(raw: Color32, pal: theme::ThemePalette) -> Color32 {
    if !is_dark_canvas(pal) {
        return raw;
    }
    if pal.theme == theme::AppTheme::HighContrast {
        Color32::from_rgb(80, 255, 120)
    } else if contrast_ratio(raw, pal.grid_bg) < 4.5 {
        Color32::from_rgb(52, 211, 153)
    } else {
        raw
    }
}

/// 深色画布上把手动填充的近白底纹（白、浅灰、极淡的隔行色）换成略亮于画布的深色，返回是否换过。
///
/// 只动最暗通道不低于 217 且彩度不超过 18 的颜色。黄、红、绿、浅蓝等带含义的底色保持原样，
/// 文件里的颜色也不改。越白越接近画布，因此白底等同无底纹，浅灰仍能看出分区。
#[inline]
pub(super) fn theme_cell_fill(rgb: [u8; 3], pal: theme::ThemePalette) -> (Color32, bool) {
    let raw = Color32::from_rgb(rgb[0], rgb[1], rgb[2]);
    let max = rgb[0].max(rgb[1]).max(rgb[2]);
    let min = rgb[0].min(rgb[1]).min(rgb[2]);
    if min < 217 || max - min > 18 || !is_dark_canvas(pal) {
        return (raw, false);
    }
    let mean = (rgb[0] as f32 + rgb[1] as f32 + rgb[2] as f32) / 3.0;
    if mean >= 254.0 {
        return (pal.grid_bg, true);
    }
    let base = pal.grid_bg.lerp_to_gamma(Color32::WHITE, 0.05 + (255.0 - mean) / 38.0 * 0.10);
    let tint = |b: u8, c: u8| (b as f32 + c as f32 - mean).round().clamp(0.0, 255.0) as u8;
    (Color32::from_rgb(tint(base.r(), rgb[0]), tint(base.g(), rgb[1]), tint(base.b(), rgb[2])), true)
}

/// 底纹换成深色后，原本配浅底的深红、深蓝等文字会看不清：保留色相，提亮到至少 4.5:1。
pub(super) fn lift_text_on_dark(color: Color32, bg: Color32) -> Color32 {
    (0..=10)
        .map(|i| color.lerp_to_gamma(Color32::WHITE, i as f32 * 0.1))
        .find(|c| contrast_ratio(*c, bg) >= 4.5)
        .unwrap_or(Color32::WHITE)
}

/// 当画布处于深色/高对比模式时，将透视表自动生成的浅色主题底色（表头、小计、总计、斑马条纹、页筛选）
/// 和谐映射到深色/高对比层次表面，彻底消除“黑白斑马断裂”，同时原样保留浅色/护眼/暗色亮纸与用户自定义色。
#[inline]
pub(super) fn theme_pivot_fill(
    pivot: &sheetcore::pivot_engine::PivotTableModel,
    r: u32,
    _c: u32,
    raw_rgb: [u8; 3],
    from_dynamic_vis: bool,
    pal: theme::ThemePalette,
) -> (Color32, bool) {
    let base = Color32::from_rgb(raw_rgb[0], raw_rgb[1], raw_rgb[2]);
    if !is_dark_canvas(pal) {
        return (base, false);
    }
    let meta = &pivot.last_meta;
    let Some(rel_r) = r.checked_sub(meta.anchor.0) else {
        return (base, false);
    };
    let Some(rk) = meta.row_kinds.get(rel_r as usize).copied() else {
        return (base, false);
    };
    let rk = if pivot.is_subtotal_row(rk) {
        sheetcore::pivot_engine::PivotRowKind::Subtotal(0)
    } else {
        rk
    };
    let auto_pal = pivot.options.style_theme.palette();
    let is_auto_fill = from_dynamic_vis
        || raw_rgb == auto_pal.header_bg
        || raw_rgb == auto_pal.subtotal_bg
        || raw_rgb == auto_pal.subtotal_row_bg()
        || raw_rgb == auto_pal.grand_bg
        || raw_rgb == auto_pal.banded_bg
        || raw_rgb == auto_pal.filter_bg
        || (rk == sheetcore::pivot_engine::PivotRowKind::PageFilter && raw_rgb == [255, 255, 255]);
    if !is_auto_fill {
        return (base, false);
    }
    use sheetcore::pivot_engine::PivotRowKind;
    let mapped = match pal.theme.resolve() {
        theme::AppTheme::HighContrast => match rk {
            PivotRowKind::Header | PivotRowKind::GrandTotal => pal.header_sel,
            PivotRowKind::PageFilter => {
                if raw_rgb == [255, 255, 255] {
                    pal.surface_subtle()
                } else {
                    pal.header_sel
                }
            }
            PivotRowKind::Subtotal(_) | PivotRowKind::CalcItem => Color32::from_rgb(28, 28, 28),
            PivotRowKind::Detail | PivotRowKind::GroupHeader(_) | PivotRowKind::Blank => {
                pal.surface_subtle()
            }
        },
        theme::AppTheme::Dark => {
            let base_dark = relative_luminance(base) < 0.22;
            match rk {
                PivotRowKind::Header | PivotRowKind::GrandTotal => {
                    if base_dark {
                        base.lerp_to_gamma(pal.header_bg, 0.20)
                    } else {
                        pal.header_bg.lerp_to_gamma(base, 0.18)
                    }
                }
                PivotRowKind::PageFilter => {
                    if raw_rgb == [255, 255, 255] {
                        pal.card_bg
                    } else if base_dark {
                        base.lerp_to_gamma(pal.header_bg, 0.20)
                    } else {
                        pal.header_bg.lerp_to_gamma(base, 0.16)
                    }
                }
                PivotRowKind::Subtotal(_) | PivotRowKind::CalcItem => {
                    pal.grid_bg.lerp_to_gamma(base, 0.22)
                }
                PivotRowKind::Detail | PivotRowKind::GroupHeader(_) | PivotRowKind::Blank => {
                    if raw_rgb == auto_pal.subtotal_bg {
                        pal.grid_bg.lerp_to_gamma(base, 0.12)
                    } else {
                        pal.grid_bg.lerp_to_gamma(base, 0.07)
                    }
                }
            }
        }
        _ => base,
    };
    (mapped, true)
}

#[inline]
pub(super) fn theme_table_fill(
    is_header: bool,
    raw_rgb: Option<[u8; 3]>,
    pal: theme::ThemePalette,
) -> Option<Color32> {
    let rgb = raw_rgb?;
    let base = Color32::from_rgb(rgb[0], rgb[1], rgb[2]);
    match pal.theme.resolve() {
        theme::AppTheme::Light | theme::AppTheme::EyeCare | theme::AppTheme::System => Some(base),
        theme::AppTheme::Dark => {
            if !is_dark_canvas(pal) {
                return Some(base);
            }
            if is_header {
                Some(base.lerp_to_gamma(pal.header_bg, 0.24))
            } else {
                Some(pal.grid_bg.lerp_to_gamma(base, 0.16))
            }
        }
        theme::AppTheme::HighContrast => {
            if is_header {
                Some(pal.header_sel)
            } else {
                Some(pal.surface_subtle())
            }
        }
    }
}

/// 向 `egui::Mesh` 追加带圆角与水平线性渐变的凸扇形网格：
/// - `r_left` / `r_right` 分别控制左右两端的圆角半径（跨零轴数据条贴轴一端可设为 `0.0` 保持齐平）；
/// - 顶点色按预乘 sRGBA (`lerp_to_gamma`) 沿 x 精确插值，在 GPU 线性插值下无缝平滑、零条带断层。
fn append_rounded_gradient_rect(
    mesh: &mut egui::Mesh,
    rect: Rect,
    r_left: f32,
    r_right: f32,
    col_left: Color32,
    col_right: Color32,
) {
    let w = rect.width();
    let h = rect.height();
    if w <= 0.1 || h <= 0.1 {
        return;
    }
    let max_ry = h * 0.5;
    let mut rl = r_left.clamp(0.0, max_ry);
    let mut rr = r_right.clamp(0.0, max_ry);
    if rl + rr > w {
        let scale = w / (rl + rr).max(1e-4);
        rl *= scale;
        rr *= scale;
    }
    let (x0, y0, x1, y1) = (rect.min.x, rect.min.y, rect.max.x, rect.max.y);
    let mut pts: Vec<egui::Pos2> = Vec::with_capacity(16);
    let push_pt = |pts: &mut Vec<egui::Pos2>, p: egui::Pos2| {
        if pts.last().is_none_or(|prev| prev.distance_sq(p) > 0.0025) {
            pts.push(p);
        }
    };
    const SEG: usize = 3;
    let push_arc = |pts: &mut Vec<egui::Pos2>, cx: f32, cy: f32, r: f32, a0: f32, a1: f32| {
        for i in 0..=SEG {
            let t = i as f32 / SEG as f32;
            let a = a0 + (a1 - a0) * t;
            push_pt(pts, egui::pos2(cx + r * a.cos(), cy + r * a.sin()));
        }
    };
    // 顺时针绕行：左上 -> 右上 -> 右下 -> 左下
    if rl > 0.25 {
        push_arc(
            &mut pts,
            x0 + rl,
            y0 + rl,
            rl,
            std::f32::consts::PI,
            1.5 * std::f32::consts::PI,
        );
    } else {
        push_pt(&mut pts, egui::pos2(x0, y0));
    }
    if rr > 0.25 {
        push_arc(
            &mut pts,
            x1 - rr,
            y0 + rr,
            rr,
            1.5 * std::f32::consts::PI,
            std::f32::consts::TAU,
        );
    } else {
        push_pt(&mut pts, egui::pos2(x1, y0));
    }
    if rr > 0.25 {
        push_arc(
            &mut pts,
            x1 - rr,
            y1 - rr,
            rr,
            0.0,
            std::f32::consts::FRAC_PI_2,
        );
    } else {
        push_pt(&mut pts, egui::pos2(x1, y1));
    }
    if rl > 0.25 {
        push_arc(
            &mut pts,
            x0 + rl,
            y1 - rl,
            rl,
            std::f32::consts::FRAC_PI_2,
            std::f32::consts::PI,
        );
    } else {
        push_pt(&mut pts, egui::pos2(x0, y1));
    }
    while pts.len() > 3 && pts.first().unwrap().distance_sq(*pts.last().unwrap()) <= 0.0025 {
        pts.pop();
    }
    if pts.len() < 3 {
        return;
    }
    let color_at = |x: f32| -> Color32 {
        let t = ((x - x0) / w).clamp(0.0, 1.0);
        col_left.lerp_to_gamma(col_right, t)
    };
    let uv = egui::epaint::WHITE_UV;
    let center = rect.center();
    let center_idx = mesh.vertices.len() as u32;
    mesh.vertices.push(egui::epaint::Vertex {
        pos: center,
        uv,
        color: color_at(center.x),
    });
    for &p in &pts {
        mesh.vertices.push(egui::epaint::Vertex {
            pos: p,
            uv,
            color: color_at(p.x),
        });
    }
    let n = pts.len() as u32;
    for k in 0..n {
        let next = (k + 1) % n;
        mesh.indices
            .extend_from_slice(&[center_idx, center_idx + 1 + k, center_idx + 1 + next]);
    }
}

/// 将条件格式数据条（平滑水平渐变 + 2.0px 柔和圆角 + 双向负值条与清晰零轴线）追加进 `egui::Mesh`。
/// 返回实际绘制的数据条像素宽度（供诊断 dump 保持既有格式）。
pub(super) fn append_cf_data_bar_to_mesh(
    mesh: &mut egui::Mesh,
    rect: Rect,
    bar: sheetcore::cf::BarOverlay,
    pal: theme::ThemePalette,
) -> Option<f32> {
    let inner = if rect.width() > 6.0 && rect.height() > 6.0 {
        rect.shrink2(Vec2::new(2.0, 2.0))
    } else {
        rect.shrink(1.0)
    };
    let mut painted_w = None;
    let x0 = inner.min.x + inner.width() * bar.start.clamp(0.0, 1.0);
    let x1 = inner.min.x + inner.width() * bar.end.clamp(0.0, 1.0);
    let w = (x1 - x0).max(0.0);
    if w > 0.5 && inner.height() > 0.5 {
        let bar_rect = Rect::from_min_max(egui::pos2(x0, inner.min.y), egui::pos2(x1, inner.max.y));
        let base_rgb = Color32::from_rgb(bar.color[0], bar.color[1], bar.color[2]);
        let (rich_col, fade_col) = match pal.theme.resolve() {
            theme::AppTheme::HighContrast => (
                Color32::from_rgba_unmultiplied(bar.color[0], bar.color[1], bar.color[2], 215),
                Color32::from_rgba_unmultiplied(bar.color[0], bar.color[1], bar.color[2], 115),
            ),
            theme::AppTheme::Dark if is_dark_canvas(pal) => (
                Color32::from_rgba_unmultiplied(bar.color[0], bar.color[1], bar.color[2], 184),
                Color32::from_rgba_unmultiplied(bar.color[0], bar.color[1], bar.color[2], 58),
            ),
            _ => {
                let rich =
                    Color32::from_rgba_unmultiplied(bar.color[0], bar.color[1], bar.color[2], 190);
                let tip_tint = base_rgb.lerp_to_gamma(pal.grid_bg, 0.35);
                let fade =
                    Color32::from_rgba_unmultiplied(tip_tint.r(), tip_tint.g(), tip_tint.b(), 72);
                (rich, fade)
            }
        };
        let (col_left, col_right) = if bar.is_neg {
            (fade_col, rich_col)
        } else {
            (rich_col, fade_col)
        };
        let (r_left, r_right) = if bar.axis.is_some() {
            if bar.is_neg {
                (2.0_f32, 0.0_f32)
            } else {
                (0.0_f32, 2.0_f32)
            }
        } else {
            (2.0_f32, 2.0_f32)
        };
        append_rounded_gradient_rect(mesh, bar_rect, r_left, r_right, col_left, col_right);
        if pal.theme == theme::AppTheme::HighContrast
            && bar_rect.width() >= 2.0
            && bar_rect.height() >= 2.0
        {
            let hc_edge =
                Color32::from_rgba_unmultiplied(bar.color[0], bar.color[1], bar.color[2], 245);
            mesh.add_colored_rect(
                Rect::from_min_max(
                    bar_rect.left_top(),
                    egui::pos2(bar_rect.right(), bar_rect.top() + 1.0),
                ),
                hc_edge,
            );
            mesh.add_colored_rect(
                Rect::from_min_max(
                    egui::pos2(bar_rect.left(), bar_rect.bottom() - 1.0),
                    bar_rect.right_bottom(),
                ),
                hc_edge,
            );
        }
        painted_w = Some(w);
    }
    if let Some(ax) = bar.axis {
        let ax_x = inner.min.x + inner.width() * ax.clamp(0.0, 1.0);
        let (ax_col, half_w) = if pal.theme == theme::AppTheme::HighContrast {
            (pal.text, 0.65_f32)
        } else {
            (pal.text_weak, 0.5_f32)
        };
        mesh.add_colored_rect(
            Rect::from_min_max(
                egui::pos2(ax_x - half_w, inner.min.y),
                egui::pos2(ax_x + half_w, inner.max.y),
            ),
            ax_col,
        );
    }
    painted_w
}

#[inline]
pub(crate) fn has_filter_button_at(
    sh: &sheetcore::Sheet,
    merges: &grid_render_cache::MergeCache,
    r: u32,
    c: u32,
) -> bool {
    if sh.filter.is_none() && sh.tables.is_empty() {
        return false;
    }
    let merge_bottom = merges.at(r, c).map_or(r, |(_, _, mr2, _)| mr2);
    sh.filters().any(|f| {
        (f.range.0 == r || (r < f.range.0 && f.range.0 <= merge_bottom))
            && c >= f.range.1
            && c <= f.range.3
    })
}

/// 统一生成筛选下拉按钮的矢量图元（匹配 `ui_icons` 12–18px 清晰圆头线宽风格，
/// 在浅色/护眼/深色/高对比主题下由直接绘制与保留式缓存路径共享，零视觉分叉）。
pub(super) fn emit_filter_funnel_shapes(
    btn: Rect,
    active: bool,
    hovered: bool,
    pal: theme::ThemePalette,
    mut push: impl FnMut(egui::Shape),
) {
    let is_hc = pal.theme == theme::AppTheme::HighContrast;
    let fill = if hovered {
        if active {
            if is_hc {
                pal.accent_tint
            } else {
                pal.accent_tint.lerp_to_gamma(pal.accent, 0.22)
            }
        } else {
            pal.hover
        }
    } else if active {
        pal.accent_tint
    } else {
        pal.card_bg
    };
    let border = if hovered || active {
        pal.accent
    } else {
        pal.card_border
    };
    let radius = 3.0_f32;
    push(egui::Shape::rect_filled(btn, radius, fill));
    push(egui::Shape::rect_stroke(
        btn,
        radius,
        Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    ));
    let c = btn.center();
    if active {
        let fg = if is_hc { pal.text } else { pal.accent };
        let tl = c + Vec2::new(-3.7, -3.1);
        let tr = c + Vec2::new(3.7, -3.1);
        let nr = c + Vec2::new(0.95, 0.15);
        let br = c + Vec2::new(0.95, 3.0);
        let bl = c + Vec2::new(-0.95, 2.25);
        let nl = c + Vec2::new(-0.95, 0.15);
        // 柔和半透明内填增强 14px 尺度下已筛选漏斗的辨识度
        let tint = fg.gamma_multiply(if is_hc { 0.24 } else { 0.16 });
        push(egui::Shape::convex_polygon(
            vec![tl, tr, nr, nl],
            tint,
            Stroke::NONE,
        ));
        push(egui::Shape::convex_polygon(
            vec![nl, nr, br, bl],
            tint,
            Stroke::NONE,
        ));
        // 闭合描边 + 端点圆帽，消除旧开放折线首尾接缝缺口，对齐 Lucide 圆头视觉重量
        let sw = 1.35_f32;
        push(egui::Shape::closed_line(
            vec![tl, tr, nr, br, bl, nl],
            Stroke::new(sw, fg),
        ));
        let cap_r = sw * 0.5;
        for pt in [tl, tr, br, bl] {
            push(egui::Shape::circle_filled(pt, cap_r, fg));
        }
        // 右下角激活状态圆点（带按钮底色光环，与漏斗柄干净分离）
        let dot_c = c + Vec2::new(3.5, 2.9);
        push(egui::Shape::circle_filled(dot_c, 2.15, fill));
        push(egui::Shape::circle_filled(dot_c, 1.45, pal.accent));
    } else {
        let fg = if hovered { pal.text } else { pal.text_weak };
        let p0 = c + Vec2::new(-3.0, -1.35);
        let p1 = c + Vec2::new(0.0, 1.65);
        let p2 = c + Vec2::new(3.0, -1.35);
        let sw = 1.5_f32;
        let cap_r = sw * 0.5;
        push(egui::Shape::line(vec![p0, p1, p2], Stroke::new(sw, fg)));
        // 真正圆角端帽与柔和折角，匹配 ui_icons 12–18px Lucide chevron 风格
        for pt in [p0, p1, p2] {
            push(egui::Shape::circle_filled(pt, cap_r, fg));
        }
    }
}

impl SheetApp {
    pub(crate) fn draw_filter_funnel_styled_pal(
        painter: &egui::Painter,
        rect: Rect,
        active: bool,
        hovered: bool,
        pal: theme::ThemePalette,
    ) {
        let canvas_pal = pal.canvas_ui_palette();
        let btn = Self::filter_button(rect);
        emit_filter_funnel_shapes(btn, active, hovered, canvas_pal, |shape| {
            painter.add(shape);
        });
    }

    pub(crate) fn draw_filter_funnel_styled(
        painter: &egui::Painter,
        rect: Rect,
        active: bool,
        hovered: bool,
    ) {
        Self::draw_filter_funnel_styled_pal(painter, rect, active, hovered, theme::palette());
    }

    pub(crate) fn draw_filter_funnel_pal(
        painter: &egui::Painter,
        rect: Rect,
        active: bool,
        pal: theme::ThemePalette,
    ) {
        Self::draw_filter_funnel_styled_pal(painter, rect, active, false, pal);
    }

    #[allow(dead_code)]
    pub(crate) fn draw_filter_funnel(painter: &egui::Painter, rect: Rect, active: bool) {
        Self::draw_filter_funnel_styled(painter, rect, active, false);
    }

    pub(crate) fn record_filter_funnel_pal(
        rec: &mut grid_render_cache::BatchRecorder,
        clip: Rect,
        rect: Rect,
        active: bool,
        pal: theme::ThemePalette,
    ) {
        let canvas_pal = pal.canvas_ui_palette();
        let button = Self::filter_button(rect);
        emit_filter_funnel_shapes(button, active, false, canvas_pal, |shape| {
            rec.push_overlay(clip, shape);
        });
    }

    #[allow(dead_code)]
    pub(crate) fn record_filter_funnel(
        rec: &mut grid_render_cache::BatchRecorder,
        clip: Rect,
        rect: Rect,
        active: bool,
    ) {
        Self::record_filter_funnel_pal(rec, clip, rect, active, theme::palette());
    }

    /// 合并单元格的从格若位于合并块外沿（如 OOXML 把外框右/下边框存在从格上），
    /// 仅补充其外沿边框到去重构建器，不绘制任何合并块内部网格边。
    #[inline]
    pub(crate) fn record_merged_slave_borders(
        rc: &CellRenderCtx<'_>,
        cell_rect: Rect,
        r: u32,
        c: u32,
        merge: (u32, u32, u32, u32),
        border_builder: &mut grid_render_cache::QuadrantBorderBuilder,
    ) {
        let (mr1, mc1, mr2, mc2) = merge;
        if r > mr1 && r < mr2 && c > mc1 && c < mc2 {
            return;
        }
        let sh = rc.wb.sheet(rc.sheet_idx);
        let sid = sh.style_of(r, c);
        let ov = rc.cf_map.get(&(r, c));
        if sid == 0 && ov.and_then(|o| o.border.as_ref()).is_none() {
            return;
        }
        let mut bd = super::effective_borders(rc.wb.styles.get(sid).border, ov);
        if c != mc1 {
            bd[0].style = 0;
        }
        if c != mc2 {
            bd[1].style = 0;
        }
        if r != mr1 {
            bd[2].style = 0;
        }
        if r != mr2 {
            bd[3].style = 0;
        }
        if bd.iter().any(|b| b.style != 0) {
            border_builder.add_cell_borders(cell_rect, &bd);
        }
    }

    /// 计算单元格向左/向右可跨列溢出的额外像素跨度 `(left_extra_px, right_extra_px)`，
    /// 左右统一封顶 64 列并通过 `row_has_cell` 行内有序数组二分探测非空列，存入 `PreparedCell` 避免滚动重复扫描。
    pub(crate) fn compute_spill_lr(
        sh: &sheetcore::Sheet,
        caches: &mut grid_render_cache::Rules,
        r: u32,
        c: u32,
        align: Align2,
        zoom_scale: f32,
    ) -> (f32, f32) {
        let (mr1, mc1, mr2, mc2) = caches.merges.at(r, c).unwrap_or((r, c, r, c));
        let mut right_extra = 0.0f32;
        if align != Align2::RIGHT_CENTER {
            let max_col = mc2.saturating_add(64).min(16_383);
            let mut cc = mc2 + 1;
            while cc <= max_col {
                if sh.hidden_cols.contains(&cc) {
                    break;
                }
                if Self::spill_column_blocked(sh, caches, mr1, mc1, mr2, mc2, cc) {
                    break;
                }
                right_extra += sh.cols.size(cc) * zoom_scale;
                cc += 1;
            }
        }
        let mut left_extra = 0.0f32;
        if align == Align2::RIGHT_CENTER || align == Align2::CENTER_CENTER {
            let min_col = mc1.saturating_sub(64);
            let mut cc = mc1;
            while cc > min_col {
                let prev = cc - 1;
                if sh.hidden_cols.contains(&prev) {
                    break;
                }
                if Self::spill_column_blocked(sh, caches, mr1, mc1, mr2, mc2, prev) {
                    break;
                }
                cc = prev;
                left_extra += sh.cols.size(cc) * zoom_scale;
            }
        }
        (left_extra, right_extra)
    }

    /// 列 `cc` 在溢出源行带 `mr1..=mr2` 内是否阻挡文本溢出（任一行存在合并块或非空单元格）。
    /// 单行（非合并或单行合并）沿用 `row_occupied_cols` 行缓存二分；多行合并改为稀疏探测：
    /// 合并块走 `MergeIndex` 分页桶，单元格走 `iter_rect_views` 页位图跳过空 256 行页，
    /// 不逐行填充 `row_occupied_cols`，整列合并 `A1:A1048576` 不再触发百万次查找与常驻行缓存。
    #[inline]
    pub(crate) fn spill_column_blocked(
        sh: &sheetcore::Sheet,
        caches: &mut grid_render_cache::Rules,
        mr1: u32,
        mc1: u32,
        mr2: u32,
        mc2: u32,
        cc: u32,
    ) -> bool {
        #[cfg(test)]
        grid_render_cache::SPILL_PROBES.with(|n| n.set(n.get() + 1));
        if mr1 == mr2 {
            if let Some((_, a, _, b)) = caches.merges.at(mr1, cc) {
                if !(a == mc1 && b == mc2) {
                    return true;
                }
            }
            return caches.grid.row_has_cell(sh, mr1, cc);
        }
        // `cc` 位于 `[mc1, mc2]` 之外，任何覆盖 `cc` 的合并块的列跨度都不可能等于 `[mc1, mc2]`，
        // 故与旧逐行 `merges.at` 判定等价于「行带内任一合并块与该列相交」。
        caches.merges.any_overlap_paged(mr1, cc, mr2, cc)
            || sh.iter_rect_views((mr1, cc, mr2, cc)).next().is_some()
    }

    #[inline]
    pub(crate) fn layout_cell_galley(
        painter: &egui::Painter,
        text: String,
        font: FontId,
        color: Color32,
        italic: bool,
        vert_align: u8,
        max_w: Option<f32>,
        halign: egui::Align,
    ) -> std::sync::Arc<egui::Galley> {
        grid_render_cache::layout_cell_galley_direct(
            painter, text, font, color, italic, vert_align, max_w, halign,
        )
    }

    /// 估算单元格当前宽度能容纳的「常规」格式字符上限（综合逻辑缩放、`paint_scale` 与字号）。
    #[inline]
    pub(crate) fn estimate_general_fit_cap(
        cell_w_px: f32,
        zoom_scale: f32,
        font_pt: f32,
    ) -> usize {
        let logical_w = cell_w_px / zoom_scale.max(0.01);
        let char_w = (8.0 * (font_pt.max(6.0) / 11.0)).max(4.5);
        ((logical_w - 5.0) / char_w).floor().clamp(1.0, 20.0) as usize
    }

    /// 对标 WPS/Excel：常规格式数字的真实字形宽度超过单元格可用宽度时，自动收起多余小数位
    /// （或切科学计数）直至放入格内；仅当连最短形式也放不下时才回退为 `###`。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn fit_general_number_galley(
        painter: &egui::Painter,
        date_system: sheetcore::model::DateSystem,
        val: &Value,
        fmt: &str,
        initial_cap: usize,
        available: f32,
        font: &FontId,
        color: Color32,
        italic: bool,
        vert_align: u8,
        txt: &mut String,
        g: &mut std::sync::Arc<egui::Galley>,
    ) {
        let Value::Number(n) = *val else {
            return;
        };
        if !n.is_finite() || !sheetcore::style::format_uses_general_for_number(fmt, n) {
            return;
        }
        let cur_chars = txt.chars().count();
        let mut try_cap = initial_cap.min(cur_chars).saturating_sub(1);
        let mut steps = 0u8;
        while try_cap >= 1 && g.size().x > available && steps < 12 {
            steps += 1;
            let shrunk = sheetcore::style::format_value_in_fit(date_system, val, fmt, try_cap);
            if shrunk != *txt {
                *txt = shrunk;
                *g = Self::layout_cell_galley(
                    painter,
                    txt.clone(),
                    font.clone(),
                    color,
                    italic,
                    vert_align,
                    None,
                    egui::Align::Min,
                );
            }
            if g.size().x <= available {
                break;
            }
            let est = ((try_cap as f32) * (available / g.size().x.max(1.0))).floor() as usize;
            let next_cap = est.min(try_cap.saturating_sub(1));
            if next_cap == try_cap {
                break;
            }
            try_cap = next_cap;
        }
    }

    pub(crate) fn overflow_hashes(
        painter: &egui::Painter,
        available: f32,
        font: FontId,
        color: Color32,
        italic: bool,
        vert_align: u8,
    ) -> std::sync::Arc<egui::Galley> {
        let hash = Self::layout_cell_galley(
            painter, "#".into(), font.clone(), color, italic, vert_align, None, egui::Align::Min,
        );
        let count = (available / hash.size().x.max(1.0)).floor() as usize;
        if count <= 1 {
            return hash;
        }
        Self::layout_cell_galley(
            painter, "#".repeat(count), font, color, italic, vert_align, None, egui::Align::Min,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn fit_general_number_galley_cached(
        caches: &mut grid_render_cache::Rules,
        painter: &egui::Painter,
        date_system: sheetcore::model::DateSystem,
        val: &Value,
        fmt: &str,
        initial_cap: usize,
        available: f32,
        font: &FontId,
        color: Color32,
        italic: bool,
        vert_align: u8,
        txt: &mut String,
        g: &mut std::sync::Arc<egui::Galley>,
    ) {
        let Value::Number(n) = *val else {
            return;
        };
        if !n.is_finite() || !sheetcore::style::format_uses_general_for_number(fmt, n) {
            return;
        }
        let cur_chars = txt.chars().count();
        let mut try_cap = initial_cap.min(cur_chars).saturating_sub(1);
        let mut steps = 0u8;
        while try_cap >= 1 && g.size().x > available && steps < 12 {
            steps += 1;
            let shrunk = sheetcore::style::format_value_in_fit(date_system, val, fmt, try_cap);
            if shrunk != *txt {
                *txt = shrunk;
                *g = caches.cell_galley(painter, txt, font, color, italic, vert_align);
            }
            if g.size().x <= available {
                break;
            }
            let est = ((try_cap as f32) * (available / g.size().x.max(1.0))).floor() as usize;
            let next_cap = est.min(try_cap.saturating_sub(1));
            if next_cap == try_cap {
                break;
            }
            try_cap = next_cap;
        }
    }

    pub(crate) fn overflow_hashes_cached(
        caches: &mut grid_render_cache::Rules,
        painter: &egui::Painter,
        available: f32,
        font: &FontId,
        color: Color32,
        italic: bool,
        vert_align: u8,
    ) -> std::sync::Arc<egui::Galley> {
        let hash = caches.cell_galley(painter, "#", font, color, italic, vert_align);
        let count = (available / hash.size().x.max(1.0)).floor() as usize;
        if count <= 1 {
            return hash;
        }
        let repeated = "#".repeat(count);
        caches.cell_galley(painter, &repeated, font, color, italic, vert_align)
    }

    pub(crate) fn append_pattern_to_mesh(
        mesh: &mut egui::Mesh,
        rect: Rect,
        pat: &sheetcore::style_ext::FillPattern,
        clip: Rect,
    ) {
        use sheetcore::pattern::{diagonals, ticks};
        let visible = clip.intersect(rect);
        if !visible.is_positive() {
            return;
        }
        let kind = pat.kind.as_str();
        if kind == "solid" || kind == "none" || kind.is_empty() || rect.width() < 2.0 || rect.height() < 2.0 {
            return;
        }
        let fg = pat.fg.unwrap_or([120, 128, 138]);
        let is_dark = kind.starts_with("dark");
        let is_medium = kind.starts_with("medium");
        let alpha = if is_dark { 220 } else if is_medium { 185 } else { 170 };
        let col = Color32::from_rgba_unmultiplied(fg[0], fg[1], fg[2], alpha);
        let stroke_w = if is_dark { 1.6f32 } else { 0.85f32 };
        let step = if is_dark { 5.0f32 } else { 4.5f32 };
        let horiz = kind.contains("Horizontal") || kind.contains("Grid");
        let vert = kind.contains("Vertical") || kind.contains("Grid");
        let diag_up = kind.contains("Up") || kind.contains("Trellis");
        let diag_dn = kind.contains("Down") || kind.contains("Trellis");
        let line_style = if is_dark { 2u8 } else { 7u8 };
        let (x0, y0, x1, y1) = (visible.left(), visible.top(), visible.right(), visible.bottom());
        if horiz {
            for (_, y) in ticks(rect.top() + step * 0.5, step, y0 - stroke_w, y1) {
                mesh.add_colored_rect(
                    Rect::from_min_max(egui::pos2(x0, y.max(y0)), egui::pos2(x1, (y + stroke_w).min(y1))),
                    col,
                );
            }
        }
        if vert {
            for (_, x) in ticks(rect.left() + step * 0.5, step, x0 - stroke_w, x1) {
                mesh.add_colored_rect(
                    Rect::from_min_max(egui::pos2(x.max(x0), y0), egui::pos2((x + stroke_w).min(x1), y1)),
                    col,
                );
            }
        }
        for (enabled, mirror, base) in [(diag_up, false, rect.top()), (diag_dn, true, rect.bottom())] {
            if enabled {
                diagonals((rect.left(), base), [x0, y0, x1, y1], step * 1.4, mirror, |x, y, x2, y2| {
                    let (p1, p2) = (egui::pos2(x, y), egui::pos2(x2, y2));
                    if p1.distance_sq(p2) > 0.25 {
                        border_lines::append_to_mesh(mesh, p1, p2, line_style, col, 1.0);
                    }
                });
            }
        }
        if !horiz && !vert && !diag_up && !diag_dn {
            // 区分 5 档网点密度：darkGray (75%) / mediumGray (50%) / lightGray (25%) / gray125 (12.5%) / gray0625 (6.25%)
            let (dot_step, dot_sz) = match kind {
                "darkGray" => (2.5f32, 1.8f32),
                "mediumGray" => (3.0f32, 1.5f32),
                "lightGray" => (4.0f32, 1.2f32),
                "gray125" => (5.0f32, 1.1f32),
                "gray0625" => (6.5f32, 1.0f32),
                _ => (4.0f32, 1.1f32),
            };
            for (row, y) in ticks(rect.top() + 1., dot_step, y0 - dot_sz, y1.min(rect.bottom() - 0.5)) {
                let x_start = rect.left() + 1. + if row % 2 == 0 { 0. } else { dot_step * 0.5 };
                for (_, x) in ticks(x_start, dot_step, x0 - dot_sz, x1.min(rect.right() - 0.5)) {
                    let dot = Rect::from_min_size(egui::pos2(x, y), egui::vec2(dot_sz, dot_sz));
                    let clipped = dot.intersect(visible);
                    if clipped.width() > 0.1 && clipped.height() > 0.1 {
                        mesh.add_colored_rect(clipped, col);
                    }
                }
            }
        }
    }

    pub(crate) fn build_prepared_cell(
        rc: &CellRenderCtx<'_>,
        caches: &mut grid_render_cache::Rules,
        rect: Rect,
        r: u32,
        c: u32,
        spark_idx: Option<usize>,
    ) -> grid_render_cache::PreparedCell {
        let sh = rc.wb.sheet(rc.sheet_idx);
        let pal = rc.grid_pal;
        let ov = rc.cf_map.get(&(r, c));
        let sid = sh.style_of(r, c);
        let base_st = rc.wb.styles.for_display(sid);
        let preview_ov = rc.live_preview.and_then(|lp| {
            apply_live_preview_to_cell(
                base_st,
                lp,
                rc.preview_rects,
                rc.preview_table_rect,
                r,
                c,
                pal,
            )
        });
        let st: std::borrow::Cow<'_, sheetcore::style::CellStyle> = match &preview_ov {
            Some(p) => std::borrow::Cow::Borrowed(&p.style),
            None => std::borrow::Cow::Borrowed(base_st),
        };
        let pattern = if preview_ov.as_ref().is_some_and(|p| p.clear_pattern) {
            None
        } else {
            rc.wb
                .styles
                .display_pattern_of(sid)
                .map(std::borrow::Cow::into_owned)
        };
        let table_vis = if let Some(p) = &preview_ov
            && let (Some(th), Some(tf)) = (p.table_header, p.table_fill)
        {
            TableCellStyle {
                is_header: th,
                is_total: p.table_total.unwrap_or(false),
                fill: tf,
                borders: [None; 4],
            }
        } else if sh.tables.is_empty() {
            TableCellStyle::default()
        } else {
            let table = sh
                .tables
                .iter()
                .find(|t| r >= t.range.0 && r <= t.range.2 && c >= t.range.1 && c <= t.range.3);
            resolve_table_cell_style(table, r, st.fill.is_some(), pal)
        };
        let table_header = table_vis.is_header;
        let table_total = table_vis.is_total;
        let table_fill = table_vis.fill;
        let pivot_model = if rc.wb.pivots.is_empty() {
            None
        } else {
            rc.wb
                .pivots
                .iter()
                .find(|p| p.target_sheet == rc.sheet_idx && p.last_meta.contains(r, c))
        };
        let pivot_vis = pivot_model.and_then(|p| p.render_cell_style(r, c));
        let cell_bg = if let Some(p) = &pattern {
            if !p.kind.is_empty() && p.kind != "solid" && p.kind != "none" {
                p.bg
            } else {
                st.fill
            }
        } else {
            st.fill
        };
        let mut pivot_bg_adapted = false;
        let mut cell_bg_adapted = false;
        let bg_fill = ov
            .and_then(|o| o.fill)
            .map(|rgb| Color32::from_rgb(rgb[0], rgb[1], rgb[2]))
            .or_else(|| {
                cell_bg.map(|rgb| {
                    if let Some(pm) = pivot_model {
                        let (col, adapted) = theme_pivot_fill(pm, r, c, rgb, false, pal);
                        pivot_bg_adapted = adapted;
                        if adapted {
                            return col;
                        }
                    }
                    if pattern.as_ref().is_some_and(|p| !p.kind.is_empty() && p.kind != "solid" && p.kind != "none") {
                        return Color32::from_rgb(rgb[0], rgb[1], rgb[2]);
                    }
                    let (col, adapted) = theme_cell_fill(rgb, pal);
                    cell_bg_adapted = adapted;
                    col
                })
            })
            .or(table_fill)
            .or_else(|| {
                pivot_vis.and_then(|pv| pv.fill).map(|rgb| {
                    if let Some(pm) = pivot_model {
                        let (col, adapted) = theme_pivot_fill(pm, r, c, rgb, true, pal);
                        pivot_bg_adapted = adapted;
                        col
                    } else {
                        Color32::from_rgb(rgb[0], rgb[1], rgb[2])
                    }
                })
            });
        let cf_bar = ov.and_then(|o| {
            o.bar_ext.or_else(|| {
                o.bar.map(|(t, color)| sheetcore::cf::BarOverlay {
                    start: 0.0,
                    end: t.clamp(0.0, 1.0),
                    axis: None,
                    color,
                    is_neg: false,
                    show_value: true,
                })
            })
        });
        let diagonal = st.diagonal.as_ref().map(|d| {
            (
                sheetcore::style::Border::from_ooxml_name(&d.style),
                border_lines::resolve_border_color_for_theme(d.color, pal),
                d.up,
                d.down,
            )
        });

        let w_rect = rect.width();
        let h_rect = rect.height();
        let zoom_scale = rc.layout_zoom * rc.paint_scale;
        let underline_code = if st.underline && !st.accounting_underline {
            if st.double_underline { 2u8 } else { 1u8 }
        } else {
            0u8
        };

        let cell_opt = sh.get(r, c);
        let has_link = sheetcore::hyperlinks::lookup_with_hint(
            &sh.hyperlinks,
            r,
            c,
            rc.has_spanned_links,
        )
        .is_some();
        let has_rich = !sh.rich.is_empty() && sh.rich.contains_key(&(r, c));
        let mut depends_on_row_neighbors = false;

        let mut accounting_line = None;
        let text = if let Some(cell) = cell_opt.as_deref() {
            let cap = Self::estimate_general_fit_cap(w_rect, zoom_scale, st.size);
            let hide_for_icon = ov
                .and_then(|o| o.icon.as_ref())
                .is_some_and(|m| !m.show_value)
                || ov
                    .and_then(|o| o.bar_ext)
                    .is_some_and(|b| !b.show_value);
            let formula_hidden = sh.protection.is_some() && st.hidden;
            let showing_formula = rc.show_formulas && !formula_hidden && cell.formula.is_some();
            let mut txt = if hide_for_icon {
                String::new()
            } else if showing_formula {
                match &cell.formula {
                    Some(f) if f.starts_with('=') => f.to_string(),
                    Some(f) => format!("={f}"),
                    None => sheetcore::style::format_value_in_fit(
                        rc.wb.date_system,
                        &cell.value,
                        &st.format,
                        cap,
                    ),
                }
            } else {
                sheetcore::style::format_value_in_fit(
                    rc.wb.date_system,
                    &cell.value,
                    &st.format,
                    cap,
                )
            };
            sheetcore::display::normalize_cell_line_breaks(&mut txt, st.wrap);
            if txt.is_empty() {
                grid_render_cache::PreparedText::Empty
            } else {
                let cf_bold = ov.map(|o| o.bold).unwrap_or(false);
                let cf_italic = ov.map(|o| o.italic).unwrap_or(false);
                let fmt_color = sheetcore::style::format_color(&cell.value, &st.format);
                let mut base_color = ov.and_then(|o| o.color).or(fmt_color).unwrap_or(st.color);
                let mut explicit_color = ov.and_then(|o| o.color).is_some()
                    || fmt_color.is_some()
                    || st.color != [0, 0, 0];
                if table_header && ov.is_none() {
                    if bg_fill.is_none_or(|bg| relative_luminance(bg) < 0.35) {
                        base_color = [255, 255, 255];
                    } else {
                        base_color = [20, 24, 31];
                    }
                    explicit_color = true;
                } else if ov.and_then(|o| o.color).is_none()
                    && fmt_color.is_none()
                    && st.fill.is_none()
                    && st.color == [0, 0, 0]
                    && let Some(pfg) = pivot_vis.and_then(|pv| pv.fg)
                {
                    base_color = pfg;
                    explicit_color = true;
                }
                let font_name = ov.and_then(|o| o.font.as_deref()).unwrap_or(st.font.as_str());
                let bold = st.bold
                    || cf_bold
                    || table_header
                    || table_total
                    || pivot_vis.is_some_and(|pv| pv.bold);
                let italic = st.italic || cf_italic;
                let fs = (st.size * 4.0 / 3.0 * rc.paint_scale * rc.font_zoom).max(5.0);
                let font = cell_display_font(
                    rc.painter.ctx(), font_name, fs, bold, rc.tabular_nums, showing_formula, &txt,
                );
                let is_link = has_link;
                let is_cf_fill_only = ov.and_then(|o| o.fill).is_some() && ov.and_then(|o| o.color).is_none();
                let mut color = resolve_cell_text_color(
                    base_color,
                    is_link,
                    explicit_color,
                    is_cf_fill_only,
                    bg_fill,
                    pal,
                );
                if pivot_bg_adapted
                    && ov.and_then(|o| o.color).is_none()
                    && fmt_color.is_none()
                    && let Some(bg) = bg_fill
                    && contrast_ratio(color, bg) < 5.5
                {
                    color = if pal.theme == theme::AppTheme::HighContrast {
                        pal.text
                    } else {
                        pal.default_cell_text
                    };
                }
                if cell_bg_adapted && let Some(bg) = bg_fill {
                    color = lift_text_on_dark(color, bg);
                }
                if st.underline && st.accounting_underline {
                    accounting_line = Some((color, st.double_underline));
                }
                let align = cell_text_align(st.halign, &cell.value);
                let job_halign = match align {
                    Align2::CENTER_CENTER => egui::Align::Center,
                    Align2::RIGHT_CENTER => egui::Align::Max,
                    _ => egui::Align::Min,
                };
                let insets = CellTextInsets::new_scaled(
                    &st,
                    has_filter_button_at(sh, &caches.merges, r, c),
                    ov.and_then(|o| o.icon.as_ref()).is_some(),
                    zoom_scale,
                );
                let CellTextInsets { icon_shift, right_pad, indent_px } = insets;
                let usable_left = insets.left();
                let usable_right = (w_rect - right_pad).max(usable_left);
                let center_anchor = if icon_shift > 0.0 || right_pad > 6.0 {
                    (usable_left + usable_right) * 0.5
                } else {
                    w_rect * 0.5
                };
                let tx = match align {
                    Align2::CENTER_CENTER => center_anchor,
                    Align2::RIGHT_CENTER => insets.right_edge(w_rect),
                    _ => usable_left + indent_px,
                };
                let fit_bounds = Rect::from_min_max(
                    egui::pos2(if icon_shift > 0.0 { 18.0 } else { 1.0 }, 1.0),
                    egui::pos2((w_rect - if right_pad > 6.0 { 17.0 } else { 1.0 }).max(1.0), (h_rect - 1.0).max(1.0)),
                );
                let is_num_display = matches!(cell.value, Value::Number(_)) && !showing_formula;
                let multiline = st.wrap && (!is_num_display || txt.contains('\n'));
                let rich_runs = (has_rich && !st.vertical_text && st.rotation == 0)
                    .then(|| sh.rich.get(&(r, c)))
                    .flatten();
                // Option colored capsule pills (M7 zero-overhead fast path: skipped in O(1) when dv_pill_fp == 0).
                let pill_dv = if caches.grid.dv_pill_fp != 0
                    && !showing_formula
                    && !st.vertical_text
                    && st.rotation == 0
                    && rich_runs.is_none()
                    && !sh.dv.is_empty()
                {
                    let matched = if sh.dv.len() <= 4 {
                        sheetcore::dv::find(&sh.dv, r, c)
                    } else {
                        let (wb_epoch, doc_gen) = caches.dv_cache_epoch();
                        let key = crate::selection_index::DvIndexCacheKey::compute(
                            sh.identity,
                            wb_epoch,
                            doc_gen,
                            &sh.dv,
                        );
                        let mut guard = caches.dv_index.borrow_mut();
                        if guard.as_ref().is_none_or(|c| c.key != key) {
                            *guard = Some(crate::selection_index::DvIndexCache {
                                key,
                                index: sheetcore::dv::DvIndex::new(&sh.dv),
                            });
                        }
                        guard.as_ref().and_then(|cache| cache.index.find(&sh.dv, r, c))
                    };
                    matched.filter(|d| d.kind == sheetcore::dv::DvKind::List && d.pill_style)
                } else {
                    None
                };
                let acct_split = if !showing_formula
                    && !multiline
                    && !st.vertical_text
                    && st.rotation == 0
                    && rich_runs.is_none()
                    && pill_dv.is_none()
                    && st.format.as_bytes().contains(&b'*')
                {
                    sheetcore::style::format_accounting_split(
                        rc.wb.date_system,
                        &cell.value,
                        &st.format,
                    )
                } else {
                    None
                };

                if let Some(dv) = pill_dv {
                    let pills = crate::option_pills::layout_cell_pills(
                        rc.painter,
                        dv,
                        &txt,
                        w_rect,
                        h_rect,
                        usable_left + indent_px,
                        right_pad,
                        fs,
                        st.halign,
                        st.valign,
                        st.wrap,
                        pal,
                    );
                    if pills.is_empty() {
                        grid_render_cache::PreparedText::Empty
                    } else {
                        grid_render_cache::PreparedText::Pills(pills.into())
                    }
                } else if let Some(runs) = rich_runs {
                    let max_w = (w_rect - insets.horizontal()).max(8.0);
                    let mut job = egui::text::LayoutJob::default();
                    job.halign = job_halign;
                    job.wrap.max_width = if multiline { max_w } else { f32::INFINITY };
                    for run in runs {
                        let plain = run.is_plain();
                        let eff_va = if plain { st.vert_align } else { run.vert_align };
                        let base_rsz = (run.size.unwrap_or(st.size) * 4.0 / 3.0 * rc.paint_scale * rc.font_zoom).max(5.0);
                        let rsz = if eff_va != 0 {
                            (base_rsz * 0.70).max(5.0)
                        } else {
                            base_rsz
                        };
                        let run_name = run.font.as_deref().filter(|f| !f.is_empty()).unwrap_or(font_name);
                        let rb = (if plain { st.bold } else { run.bold })
                            || cf_bold
                            || table_header
                            || table_total
                            || pivot_vis.is_some_and(|pv| pv.bold);
                        let ri = (if plain { st.italic } else { run.italic }) || cf_italic;
                        let ru = if plain {
                            st.underline && !st.accounting_underline
                        } else {
                            run.underline
                        };
                        let rstrike = if plain {
                            st.strikethrough
                        } else {
                            run.strikethrough
                        };
                        let (rfam, rfsz, _) = if rb { bold_font(run_name, rsz) } else { (cell_family(run_name), rsz, false) };
                        let rc_col = run
                            .color
                            .map(|c| {
                                let col =
                                    resolve_cell_text_color(c, false, c != [0, 0, 0], false, bg_fill, pal);
                                match bg_fill {
                                    Some(bg) if cell_bg_adapted => lift_text_on_dark(col, bg),
                                    _ => col,
                                }
                            })
                            .unwrap_or(color);
                        job.append(
                            &run.text,
                            0.0,
                            egui::TextFormat {
                                font_id: FontId::new(rfsz, rfam),
                                color: rc_col,
                                italics: ri,
                                underline: if ru {
                                    Stroke::new(1.0_f32, rc_col)
                                } else {
                                    Stroke::NONE
                                },
                                strikethrough: if rstrike {
                                    Stroke::new(1.0_f32, rc_col)
                                } else {
                                    Stroke::NONE
                                },
                                valign: match eff_va {
                                    1 => egui::Align::TOP,
                                    2 => egui::Align::BOTTOM,
                                    _ => egui::Align::Center,
                                },
                                ..Default::default()
                            },
                        );
                    }
                    // CR, LF, and space are one byte, so run ranges stay valid.
                    sheetcore::display::normalize_cell_line_breaks(&mut job.text, st.wrap);
                    let galley = rc.painter.layout_job(job);
                    let gh = galley.size().y;
                    let grect = galley.rect;
                    let x = match align {
                        Align2::CENTER_CENTER => {
                            let raw = center_anchor - (grect.min.x + grect.width() * 0.5);
                            if icon_shift > 0.0 { raw.max(usable_left - grect.min.x) } else { raw }
                        }
                        Align2::RIGHT_CENTER => insets.right_edge(w_rect) - grect.max.x,
                        _ => usable_left + indent_px - grect.min.x,
                    };
                    let y = if st.valign == 1 {
                        3.0
                    } else if st.valign == 3 {
                        (h_rect - 3.0 - gh).max(if multiline { 2.0 } else { -1e4 })
                    } else {
                        let c_y = h_rect * 0.5 - gh * 0.5;
                        if multiline { c_y.max(2.0) } else { c_y }
                    };
                    let fits = fit_bounds
                        .contains_rect(galley.mesh_bounds.translate(egui::vec2(x, y)));
                    let spill_lr = if !multiline && !fits && rc.text_spill {
                        depends_on_row_neighbors = true;
                        Self::compute_spill_lr(sh, caches, r, c, align, zoom_scale)
                    } else {
                        (0.0, 0.0)
                    };
                    grid_render_cache::PreparedText::Rich {
                        galley,
                        offset: egui::vec2(x, y),
                        color,
                        fits,
                        spill_lr,
                        underline: 0,
                        strikethrough: false,
                        multiline,
                    }
                } else if let Some((left_txt, rep_ch, right_txt)) = acct_split {
                    let mut eff_font = font.clone();
                    let left_x = usable_left + indent_px;
                    let available = (w_rect - insets.horizontal()).max(0.0);
                    let mut left_g = (!left_txt.is_empty()).then(|| {
                        caches.cell_galley(rc.painter, &left_txt, &eff_font, color, italic, st.vert_align)
                    });
                    let mut right_g = (!right_txt.is_empty()).then(|| {
                        caches.cell_galley(rc.painter, &right_txt, &eff_font, color, italic, st.vert_align)
                    });
                    let width = |g: &Option<std::sync::Arc<egui::Galley>>| g.as_ref().map_or(0.0, |g| g.size().x);
                    let required = width(&left_g) + width(&right_g);
                    if st.shrink_to_fit && required > available {
                        eff_font.size = (font.size * available / required).max(5.0);
                        left_g = (!left_txt.is_empty()).then(|| {
                            caches.cell_galley(rc.painter, &left_txt, &eff_font, color, italic, st.vert_align)
                        });
                        right_g = (!right_txt.is_empty()).then(|| {
                            caches.cell_galley(rc.painter, &right_txt, &eff_font, color, italic, st.vert_align)
                        });
                    }
                    let overflow = is_num_display && width(&left_g) + width(&right_g) > available;
                    if overflow {
                        left_g = None;
                        right_g = Some(Self::overflow_hashes_cached(
                            caches, rc.painter, available, &eff_font, color, italic, st.vert_align,
                        ));
                    }
                    let lw = width(&left_g);
                    let rw = width(&right_g);
                    let gh = left_g
                        .as_ref()
                        .map_or(0.0, |g| g.size().y)
                        .max(right_g.as_ref().map_or(0.0, |g| g.size().y));
                    let right_x = (w_rect - right_pad - rw).max(left_x + lw);
                    let fill_g = if !overflow && rep_ch != ' ' {
                        let gap = (right_x - (left_x + lw)).max(0.0);
                        let mut rep_buf = [0u8; 4];
                        let rep_str = rep_ch.encode_utf8(&mut rep_buf);
                        let rep_w = caches
                            .cell_galley(rc.painter, rep_str, &eff_font, color, italic, st.vert_align)
                            .size()
                            .x
                            .max(2.0);
                        let cnt = (gap / rep_w).floor() as usize;
                        (cnt > 0).then(|| {
                            let s: String = std::iter::repeat_n(rep_ch, cnt.min(256)).collect();
                            (
                                left_x + lw,
                                caches.cell_galley(rc.painter, &s, &eff_font, color, italic, st.vert_align),
                            )
                        })
                    } else {
                        None
                    };
                    let vpad = ((h_rect - gh) * 0.5).clamp(1.0, 4.0);
                    let y = if st.valign == 1 {
                        vpad
                    } else if st.valign == 3 {
                        h_rect - vpad - gh
                    } else {
                        h_rect * 0.5 - gh * 0.5
                    };
                    let clip_bounds = fit_bounds;
                    let mut fits = !overflow;
                    if fits {
                        if let Some(g) = &left_g {
                            if !clip_bounds
                                .contains_rect(g.mesh_bounds.translate(egui::vec2(left_x, y)))
                            {
                                fits = false;
                            }
                        }
                    }
                    if fits {
                        if let Some((fx, g)) = &fill_g {
                            if !clip_bounds
                                .contains_rect(g.mesh_bounds.translate(egui::vec2(*fx, y)))
                            {
                                fits = false;
                            }
                        }
                    }
                    if fits {
                        if let Some(g) = &right_g {
                            if !clip_bounds
                                .contains_rect(g.mesh_bounds.translate(egui::vec2(right_x, y)))
                            {
                                fits = false;
                            }
                        }
                    }
                    if fits && underline_code > 0 {
                        let uy = y + gh - 1.0;
                        let u_bottom = if underline_code == 2 { uy + 2.5 } else { uy + 0.5 };
                        if left_x < clip_bounds.min.x
                            || right_x + rw > clip_bounds.max.x
                            || uy - 0.5 < clip_bounds.min.y
                            || u_bottom > clip_bounds.max.y
                        {
                            fits = false;
                        }
                    }
                    if fits && st.strikethrough {
                        let sy = y + gh * 0.52;
                        if left_x < clip_bounds.min.x
                            || right_x + rw > clip_bounds.max.x
                            || sy - 0.5 < clip_bounds.min.y
                            || sy + 0.5 > clip_bounds.max.y
                        {
                            fits = false;
                        }
                    }
                    grid_render_cache::PreparedText::Accounting {
                        left: left_g,
                        fill: fill_g,
                        right: right_g,
                        left_x,
                        right_x,
                        y,
                        color,
                        fits,
                        underline: underline_code,
                        strikethrough: st.strikethrough,
                    }
                } else if multiline && !st.vertical_text && st.rotation == 0 {
                    let max_w = (w_rect - insets.horizontal()).max(8.0);
                    let galley = grid_render_cache::layout_cell_galley_decorated(
                        rc.painter,
                        txt,
                        font,
                        color,
                        italic,
                        st.vert_align,
                        Some(max_w),
                        job_halign,
                        underline_code > 0,
                        st.strikethrough,
                    );
                    let gh = galley.size().y;
                    let grect = galley.rect;
                    let top = if st.valign == 1 {
                        3.0
                    } else if st.valign == 3 {
                        (h_rect - 3.0 - gh).max(2.0)
                    } else {
                        (h_rect * 0.5 - gh * 0.5).max(2.0)
                    };
                    let x = match align {
                        Align2::CENTER_CENTER => {
                            let raw = center_anchor - (grect.min.x + grect.width() * 0.5);
                            if icon_shift > 0.0 { raw.max(usable_left - grect.min.x) } else { raw }
                        }
                        Align2::RIGHT_CENTER => insets.right_edge(w_rect) - grect.max.x,
                        _ => usable_left + indent_px - grect.min.x,
                    };
                    let fits = underline_code != 2
                        && fit_bounds.contains_rect(galley.mesh_bounds.translate(egui::vec2(x, top)));
                    grid_render_cache::PreparedText::Multiline {
                        galley,
                        offset: egui::vec2(x, top),
                        color,
                        fits,
                        // Single underline and strikethrough are tessellated per-row inside the galley;
                        // only double underline needs a second per-row stroke in the paint pass.
                        underline: if underline_code == 2 { 2 } else { 0 },
                        strikethrough: false,
                    }
                } else {
                    let mut eff_font = font;
                    let mut g = caches.cell_galley(
                        rc.painter,
                        &txt,
                        &eff_font,
                        color,
                        italic,
                        st.vert_align,
                    );
                    if st.shrink_to_fit && !st.vertical_text && st.rotation == 0 && w_rect > 8.0 {
                        let avail_w = if icon_shift > 0.0 || right_pad > 6.0 {
                            (w_rect - insets.horizontal()).max(4.0)
                        } else {
                            (w_rect - 8.0).max(4.0)
                        };
                        if g.size().x > avail_w && g.size().x > 1.0 {
                            eff_font.size = (eff_font.size * avail_w / g.size().x).max(5.0);
                            g = caches.cell_galley(
                                rc.painter,
                                &txt,
                                &eff_font,
                                color,
                                italic,
                                st.vert_align,
                            );
                        }
                    }
                    let mut numeric_overflowed = false;
                    if is_num_display && !st.vertical_text && st.rotation == 0 && st.halign != 4 {
                        let available = insets.numeric_available(w_rect);
                        if g.size().x > available {
                            Self::fit_general_number_galley_cached(
                                caches,
                                rc.painter,
                                rc.wb.date_system,
                                &cell.value,
                                &st.format,
                                cap,
                                available,
                                &eff_font,
                                color,
                                italic,
                                st.vert_align,
                                &mut txt,
                                &mut g,
                            );
                        }
                        if g.size().x > available {
                            g = Self::overflow_hashes_cached(
                                caches, rc.painter, available, &eff_font, color, italic, st.vert_align,
                            );
                            numeric_overflowed = true;
                        }
                    }
                    let gw = g.size().x;
                    let gh = g.size().y;
                    let mut span_extra_w = 0.0f32;
                    if st.halign == 4 {
                        depends_on_row_neighbors = true;
                        let col_limit = 16_383;
                        for nc in (c + 1)..=col_limit {
                            let blank = !caches.grid.row_has_cell(sh, r, nc);
                            let nst = rc.wb.styles.get(sh.style_of(r, nc));
                            if blank && nst.halign == 4 {
                                if !sh.hidden_cols.contains(&nc) {
                                    span_extra_w += sh.cols.size(nc) * zoom_scale;
                                }
                            } else {
                                break;
                            }
                        }
                    }
                    let x0 = if st.halign == 4 {
                        (w_rect + span_extra_w) * 0.5 - gw * 0.5
                    } else {
                        match align {
                            Align2::CENTER_CENTER => {
                                let raw = center_anchor - gw * 0.5;
                                if icon_shift > 0.0 { raw.max(usable_left) } else { raw }
                            }
                            Align2::RIGHT_CENTER => {
                                let raw = insets.right_edge(w_rect) - gw;
                                if numeric_overflowed { raw.max(icon_shift) } else { raw }
                            }
                            _ => tx,
                        }
                    };
                    let dy_va = match st.vert_align {
                        1 => -eff_font.size * 0.16,
                        2 => eff_font.size * 0.16,
                        _ => 0.0,
                    };
                    let vpad = ((h_rect - gh) * 0.5).clamp(1.0, 4.0);
                    let y0 = (if st.valign == 1 {
                        vpad
                    } else if st.valign == 3 {
                        h_rect - vpad - gh
                    } else {
                        h_rect * 0.5 - gh * 0.5
                    }) + dy_va;
                    if st.vertical_text {
                        let char_count = txt.chars().count();
                        let line_h = eff_font.size * 1.35;
                        let total = line_h * char_count as f32;
                        let mut yy = (h_rect * 0.5 - total * 0.5).max(1.0);
                        let mut out_chars = Vec::with_capacity(char_count);
                        for (idx, ch) in txt.char_indices() {
                            let slice = &txt[idx..idx + ch.len_utf8()];
                            let cg = caches.cell_galley(
                                rc.painter, slice, &eff_font, color, italic, st.vert_align,
                            );
                            let xx = center_anchor - cg.size().x * 0.5;
                            out_chars.push((xx, yy, cg));
                            yy += line_h;
                        }
                        let spill_lr = if rc.text_spill {
                            depends_on_row_neighbors = true;
                            Self::compute_spill_lr(sh, caches, r, c, align, zoom_scale)
                        } else {
                            (0.0, 0.0)
                        };
                        grid_render_cache::PreparedText::Vertical {
                            chars: out_chars.into(),
                            color,
                            spill_lr,
                        }
                    } else if st.rotation == 0 && st.halign == 5 && gw < (w_rect - 6.0 - right_pad - icon_shift) && g.job.text.chars().nth(1).is_some() {
                        let mut cg_list = Vec::new();
                        let mut sum_w = 0.0f32;
                        for (idx, ch) in g.job.text.char_indices() {
                            let slice = &g.job.text[idx..idx + ch.len_utf8()];
                            let cg = caches.cell_galley(
                                rc.painter, slice, &eff_font, color, italic, st.vert_align,
                            );
                            sum_w += cg.size().x;
                            cg_list.push(cg);
                        }
                        let gap = ((w_rect - 6.0 - right_pad - icon_shift - sum_w) / (cg_list.len() - 1) as f32).max(0.0);
                        let mut dx = usable_left;
                        let mut out_chars = Vec::with_capacity(cg_list.len());
                        for cg in cg_list {
                            let cw_g = cg.size().x;
                            out_chars.push((dx, y0, cg));
                            dx += cw_g + gap;
                        }
                        let dist_x0 = out_chars.first().map_or(x0, |(fx, _, _)| *fx);
                        let dist_w = out_chars
                            .last()
                            .map_or(gw, |(lx, _, lg)| (*lx + lg.size().x - dist_x0).max(0.0));
                        let spill_lr = if rc.text_spill {
                            depends_on_row_neighbors = true;
                            Self::compute_spill_lr(sh, caches, r, c, align, zoom_scale)
                        } else {
                            (0.0, 0.0)
                        };
                        grid_render_cache::PreparedText::Distributed {
                            chars: out_chars.into(),
                            color,
                            spill_lr,
                            underline: underline_code,
                            strikethrough: st.strikethrough,
                            text_x0: dist_x0,
                            text_y0: y0,
                            text_w: dist_w,
                            text_h: gh,
                        }
                    } else {
                        let fits = st.rotation == 0
                            && st.halign < 4
                            && underline_code == 0
                            && !st.strikethrough
                            && !is_link
                            && fit_bounds.contains_rect(g.mesh_bounds.translate(egui::vec2(x0, y0)));
                        let spill_lr = if !fits && st.halign != 4 && rc.text_spill && !is_num_display {
                            depends_on_row_neighbors = true;
                            Self::compute_spill_lr(sh, caches, r, c, align, zoom_scale)
                        } else {
                            (0.0, 0.0)
                        };
                        let link_underline = is_link.then(|| (x0, y0 + gh - 2.0, gw));
                        grid_render_cache::PreparedText::Single {
                            galley: g,
                            offset: egui::vec2(x0, y0),
                            color,
                            fits,
                            spill_lr,
                            halign: st.halign,
                            span_extra_w,
                            underline: underline_code,
                            strikethrough: st.strikethrough,
                            link_underline,
                            rotation: st.rotation,
                        }
                    }
                }
            }
        } else {
            grid_render_cache::PreparedText::Empty
        };

        let cf_icon = ov.and_then(|o| o.icon.clone());

        let mut base_borders = st.border;
        for (edge, tb) in base_borders.iter_mut().zip(table_vis.borders) {
            if edge.style == 0
                && let Some(b) = tb
            {
                *edge = b;
            }
        }
        if let Some(pv) = pivot_vis {
            for (edge, pb) in base_borders.iter_mut().zip(pv.borders) {
                if edge.style == 0
                    && let Some(b) = pb
                {
                    *edge = b;
                }
            }
        }

        let has_cell_image = cell_opt
            .as_deref()
            .is_some_and(|c| {
                c.formula.as_deref().is_some_and(|f| {
                    sheetcore::cell_images::may_show_image(f, &c.value, !rc.wb.cell_images.is_empty())
                })
            });

        grid_render_cache::PreparedCell {
            width_bits: w_rect.to_bits(),
            height_bits: h_rect.to_bits(),
            verified_rev: caches.grid.content_rev,
            style_id: sid,
            cf_overlay: ov.cloned(),
            cell_snap: cell_opt.map(|c| c.into_owned()),
            has_link,
            has_rich,
            depends_on_row_neighbors,
            bg_fill,
            pattern,
            cf_bar,
            diagonal,
            borders: super::effective_borders(base_borders, ov),
            cf_icon,
            accounting_line,
            spark_idx,
            has_cell_image,
            text,
        }
    }

    pub(crate) fn record_quadrant_cell(
        rc: &CellRenderCtx<'_>,
        caches: &mut grid_render_cache::Rules,
        quad_clip: Rect,
        spill_pane_clip: Rect,
        rect: Rect,
        r: u32,
        c: u32,
        fills_mesh: &mut egui::Mesh,
        text_rec: &mut grid_render_cache::BatchRecorder,
        border_builder: &mut grid_render_cache::QuadrantBorderBuilder,
        extra_sparks: &mut Vec<(Rect, Rect, usize)>,
        extra_icons: &mut Vec<(Rect, Rect, sheetcore::cf::IconMark)>,
    ) {
        enum ReuseAction {
            Hit,
            RefreshSpill { align: Align2 },
            Rebuild,
        }

        let wh = (rect.width().to_bits(), rect.height().to_bits());
        let cur_rev = caches.grid.content_rev;
        let sh = rc.wb.sheet(rc.sheet_idx);
        let spark_idx = caches.grid.spark_index(sh, r, c);
        if rc.cell_has_live_preview(r, c) {
            let built = Self::build_prepared_cell(rc, caches, rect, r, c, spark_idx);
            if built.has_cell_image {
                caches.grid.viewport.cell_image_candidates.push((r, c));
            }
            Self::emit_prepared_cell(
                rc,
                &built,
                quad_clip,
                spill_pane_clip,
                rect,
                r,
                c,
                fills_mesh,
                text_rec,
                border_builder,
                extra_sparks,
                extra_icons,
            );
            return;
        }
        // 快速路径：单次哈希查找命中并按 `content_rev` 增量校验，未改动单元格零重建、零二次查找；
        // 对未受影响行的溢出格与富文本格保留 `Arc<Galley>`，必要时仅原地重算 `spill_lr`！
        let action = if let Some(entry) = caches.grid.cells.get_mut(&(r, c)) {
            if (entry.width_bits, entry.height_bits) != wh {
                ReuseAction::Rebuild
            } else if entry.verified_rev == cur_rev {
                ReuseAction::Hit
            } else {
                let rich_ok = if sh.rich.is_empty() {
                    !entry.has_rich
                } else {
                    let cur_rich = sh.rich.get(&(r, c)).map(Vec::as_slice);
                    entry.has_rich == cur_rich.is_some()
                        && (!entry.has_rich
                            || caches.grid.rich_fps.get(&(r, c)).copied()
                                == grid_render_cache::rich_runs_fingerprint(cur_rich))
                };
                let core_valid = entry.style_id == sh.style_of(r, c)
                    && entry.spark_idx == spark_idx
                    && rich_ok
                    && entry.has_link
                        == sheetcore::hyperlinks::lookup_with_hint(
                            &sh.hyperlinks,
                            r,
                            c,
                            rc.has_spanned_links,
                        )
                        .is_some()
                    && grid_render_cache::cf_overlay_opt_eq(
                        entry.cf_overlay.as_ref(),
                        rc.cf_map.get(&(r, c)),
                    )
                    && grid_render_cache::cell_eq_fast(
                        entry.cell_snap.as_ref(),
                        sh.get(r, c).as_deref(),
                    );
                if !core_valid {
                    ReuseAction::Rebuild
                } else if !entry.depends_on_row_neighbors {
                    entry.verified_rev = cur_rev;
                    ReuseAction::Hit
                } else {
                    let (mr1, _, mr2, _) = caches.merges.at(r, c).unwrap_or((r, c, r, c));
                    let is_center_across = matches!(
                        entry.text,
                        grid_render_cache::PreparedText::Single { halign: 4, .. }
                    );
                    if grid_render_cache::RetainedGridCache::is_row_neighbors_clean(
                        caches.grid.row_neighbors_dirty_rev,
                        caches.grid.row_styles_dirty_rev,
                        &caches.grid.row_dirty_rev,
                        entry.verified_rev,
                        mr1,
                        mr2,
                        is_center_across,
                    ) {
                        entry.verified_rev = cur_rev;
                        ReuseAction::Hit
                    } else if !is_center_across {
                        let st = rc.wb.styles.get(entry.style_id);
                        let val = entry
                            .cell_snap
                            .as_ref()
                            .map_or(&Value::Empty, |cell| &cell.value);
                        ReuseAction::RefreshSpill {
                            align: cell_text_align(st.halign, val),
                        }
                    } else {
                        ReuseAction::Rebuild
                    }
                }
            }
        } else {
            ReuseAction::Rebuild
        };

        match action {
            ReuseAction::Hit => {
                if let Some(entry) = caches.grid.cells.get(&(r, c)) {
                    let has_cell_image = entry.has_cell_image;
                    Self::emit_prepared_cell(
                        rc,
                        entry,
                        quad_clip,
                        spill_pane_clip,
                        rect,
                        r,
                        c,
                        fills_mesh,
                        text_rec,
                        border_builder,
                        extra_sparks,
                        extra_icons,
                    );
                    if has_cell_image {
                        caches.grid.viewport.cell_image_candidates.push((r, c));
                    }
                    return;
                }
            }
            ReuseAction::RefreshSpill { align } => {
                let new_spill = Self::compute_spill_lr(
                    sh,
                    caches,
                    r,
                    c,
                    align,
                    rc.layout_zoom * rc.paint_scale,
                );
                if let Some(entry) = caches.grid.cells.get_mut(&(r, c)) {
                    match &mut entry.text {
                        grid_render_cache::PreparedText::Single { spill_lr, .. }
                        | grid_render_cache::PreparedText::Rich { spill_lr, .. }
                        | grid_render_cache::PreparedText::Vertical { spill_lr, .. }
                        | grid_render_cache::PreparedText::Distributed { spill_lr, .. } => {
                            *spill_lr = new_spill;
                        }
                        _ => {}
                    }
                    entry.verified_rev = cur_rev;
                }
                if let Some(entry) = caches.grid.cells.get(&(r, c)) {
                    let has_cell_image = entry.has_cell_image;
                    Self::emit_prepared_cell(
                        rc,
                        entry,
                        quad_clip,
                        spill_pane_clip,
                        rect,
                        r,
                        c,
                        fills_mesh,
                        text_rec,
                        border_builder,
                        extra_sparks,
                        extra_icons,
                    );
                    if has_cell_image {
                        caches.grid.viewport.cell_image_candidates.push((r, c));
                    }
                    return;
                }
            }
            ReuseAction::Rebuild => {}
        }

        let built = Self::build_prepared_cell(rc, caches, rect, r, c, spark_idx);
        if built.has_cell_image {
            caches.grid.viewport.cell_image_candidates.push((r, c));
        }
        Self::emit_prepared_cell(
            rc,
            &built,
            quad_clip,
            spill_pane_clip,
            rect,
            r,
            c,
            fills_mesh,
            text_rec,
            border_builder,
            extra_sparks,
            extra_icons,
        );
        if built.has_rich {
            if let Some(fp) =
                grid_render_cache::rich_runs_fingerprint(sh.rich.get(&(r, c)).map(Vec::as_slice))
            {
                caches.grid.rich_fps.insert((r, c), fp);
            }
        } else {
            caches.grid.rich_fps.remove(&(r, c));
        }
        caches.grid.cells.insert((r, c), built);
    }

    #[inline]
    pub(crate) fn emit_prepared_cell(
        rc: &CellRenderCtx<'_>,
        entry: &grid_render_cache::PreparedCell,
        quad_clip: Rect,
        spill_pane_clip: Rect,
        rect: Rect,
        r: u32,
        c: u32,
        fills_mesh: &mut egui::Mesh,
        text_rec: &mut grid_render_cache::BatchRecorder,
        border_builder: &mut grid_render_cache::QuadrantBorderBuilder,
        extra_sparks: &mut Vec<(Rect, Rect, usize)>,
        extra_icons: &mut Vec<(Rect, Rect, sheetcore::cf::IconMark)>,
    ) {
        if let Some(fill) = entry.bg_fill {
            fills_mesh.add_colored_rect(rect, fill);
        }
        if let Some(pat) = &entry.pattern {
            Self::append_pattern_to_mesh(fills_mesh, rect, pat, quad_clip);
        }
        if let Some(bar) = entry.cf_bar {
            let _ = append_cf_data_bar_to_mesh(fills_mesh, rect, bar, rc.grid_pal);
        }
        if let Some((kind, col, up, down)) = entry.diagonal {
            if up {
                border_lines::append_to_mesh(fills_mesh, rect.left_bottom(), rect.right_top(), kind, col, 1.0);
            }
            if down {
                border_lines::append_to_mesh(fills_mesh, rect.left_top(), rect.right_bottom(), kind, col, 1.0);
            }
        }

        let text_cell_rect = if entry.cf_icon.is_some() {
            Rect::from_min_max(
                egui::pos2((rect.min.x + 18.0).min(rect.max.x), rect.min.y),
                rect.max,
            )
        } else {
            rect
        };
        let spill_rect = |lr: (f32, f32)| -> Rect {
            let left = if entry.cf_icon.is_some() {
                text_cell_rect.min.x
            } else {
                (rect.min.x - lr.0).max(spill_pane_clip.min.x).min(rect.min.x)
            };
            let right = (rect.max.x + lr.1).min(spill_pane_clip.max.x).max(rect.max.x);
            Rect::from_min_max(egui::pos2(left, rect.min.y), egui::pos2(right, rect.max.y)).intersect(quad_clip)
        };

        match &entry.text {
            grid_render_cache::PreparedText::Empty => {}
            grid_render_cache::PreparedText::Single {
                galley,
                offset,
                color,
                fits,
                spill_lr,
                halign,
                span_extra_w,
                underline,
                strikethrough,
                link_underline,
                rotation,
            } => {
                let tclip = if *fits {
                    quad_clip
                } else if *halign == 4 {
                    Rect::from_min_max(rect.min, egui::pos2(rect.max.x + *span_extra_w, rect.max.y)).intersect(quad_clip)
                } else if rc.text_spill {
                    spill_rect(*spill_lr)
                } else {
                    text_cell_rect.intersect(quad_clip)
                };
                if *rotation != 0 {
                    let angle = -(*rotation as f32).to_radians();
                    let (sa, ca) = angle.sin_cos();
                    let hx = galley.size().x * 0.5;
                    let hy = galley.size().y * 0.5;
                    let ctr = rect.center();
                    let px = ctr.x - (hx * ca - hy * sa);
                    let py = ctr.y - (hx * sa + hy * ca);
                    text_rec.push_quadrant(
                        quad_clip,
                        tclip,
                        egui::Shape::Text(
                            egui::epaint::TextShape::new(egui::pos2(px, py), galley.clone(), *color)
                                .with_angle(angle),
                        ),
                    );
                } else {
                    let pos = rect.min + *offset;
                    let gsize = galley.size();
                    let eff_clip = if tclip != quad_clip
                        && tclip.contains_rect(Rect::from_min_size(pos, gsize))
                    {
                        quad_clip
                    } else {
                        tclip
                    };
                    text_rec.push_quadrant(
                        quad_clip,
                        eff_clip,
                        egui::Shape::galley(pos, galley.clone(), *color),
                    );
                    let w = gsize.x;
                    let gh = gsize.y;
                    if *underline > 0 {
                        let uy = pos.y + gh - 1.0;
                        text_rec.push_quadrant(
                            quad_clip,
                            eff_clip,
                            egui::Shape::line_segment(
                                [egui::pos2(pos.x, uy), egui::pos2(pos.x + w, uy)],
                                Stroke::new(1.0_f32, *color),
                            ),
                        );
                        if *underline == 2 {
                            text_rec.push_quadrant(
                                quad_clip,
                                eff_clip,
                                egui::Shape::line_segment(
                                    [egui::pos2(pos.x, uy + 2.0), egui::pos2(pos.x + w, uy + 2.0)],
                                    Stroke::new(1.0_f32, *color),
                                ),
                            );
                        }
                    }
                    if *strikethrough {
                        let sy = pos.y + gh * 0.52;
                        text_rec.push_quadrant(
                            quad_clip,
                            eff_clip,
                            egui::Shape::line_segment(
                                [egui::pos2(pos.x, sy), egui::pos2(pos.x + w, sy)],
                                Stroke::new(1.0_f32, *color),
                            ),
                        );
                    }
                }
                if let Some((lx0, ly, lw)) = *link_underline {
                    let x0 = rect.min.x + lx0;
                    let y = rect.min.y + ly;
                    let lclip = if *fits
                        || (x0 >= rect.min.x
                            && x0 + lw <= rect.max.x
                            && quad_clip.contains(egui::pos2(x0, y))
                            && quad_clip.contains(egui::pos2(x0 + lw, y)))
                    {
                        quad_clip
                    } else {
                        rect.intersect(quad_clip)
                    };
                    text_rec.push_quadrant(
                        quad_clip,
                        lclip,
                        egui::Shape::line_segment(
                            [egui::pos2(x0, y), egui::pos2(x0 + lw, y)],
                            Stroke::new(1.0_f32, *color),
                        ),
                    );
                }
            }
            grid_render_cache::PreparedText::Multiline {
                galley,
                offset,
                color,
                fits,
                underline,
                strikethrough,
            } => {
                let pos = rect.min + *offset;
                let gbounds = galley.rect.union(galley.mesh_bounds).translate(pos.to_vec2());
                let raw_clip = if *fits { quad_clip } else { text_cell_rect.intersect(quad_clip) };
                let tclip = if raw_clip != quad_clip
                    && *underline == 0
                    && !*strikethrough
                    && raw_clip.contains_rect(gbounds)
                {
                    quad_clip
                } else {
                    raw_clip
                };
                text_rec.push_quadrant(
                    quad_clip,
                    tclip,
                    egui::Shape::galley(pos, galley.clone(), *color),
                );
                if *underline > 0 || *strikethrough {
                    for row in &galley.rows {
                        if row.glyphs.is_empty() {
                            continue;
                        }
                        let x1 = pos.x + row.rect.min.x;
                        let x2 = pos.x + row.rect.max.x;
                        if *underline == 1 {
                            let uy = pos.y + row.rect.max.y - 1.0;
                            text_rec.push_quadrant(
                                quad_clip,
                                tclip,
                                egui::Shape::line_segment(
                                    [egui::pos2(x1, uy), egui::pos2(x2, uy)],
                                    Stroke::new(1.0_f32, *color),
                                ),
                            );
                        } else if *underline == 2 {
                            // First line is already tessellated per-row by TextFormat::underline;
                            // draw the matching second stroke 2px lower per visual line.
                            let uy2 = pos.y + row.rect.max.y + 1.5;
                            text_rec.push_quadrant(
                                quad_clip,
                                tclip,
                                egui::Shape::line_segment(
                                    [egui::pos2(x1, uy2), egui::pos2(x2, uy2)],
                                    Stroke::new(1.0_f32, *color),
                                ),
                            );
                        }
                        if *strikethrough {
                            let sy = pos.y + row.rect.center().y;
                            text_rec.push_quadrant(
                                quad_clip,
                                tclip,
                                egui::Shape::line_segment(
                                    [egui::pos2(x1, sy), egui::pos2(x2, sy)],
                                    Stroke::new(1.0_f32, *color),
                                ),
                            );
                        }
                    }
                }
            }
            grid_render_cache::PreparedText::Rich {
                galley,
                offset,
                color,
                fits,
                spill_lr,
                underline,
                strikethrough,
                multiline,
            } => {
                let pos = rect.min + *offset;
                let gbounds = galley.rect.union(galley.mesh_bounds).translate(pos.to_vec2());
                let raw_clip = if *fits {
                    quad_clip
                } else if !*multiline && rc.text_spill {
                    spill_rect(*spill_lr)
                } else {
                    text_cell_rect.intersect(quad_clip)
                };
                let tclip = if raw_clip != quad_clip
                    && *underline == 0
                    && !*strikethrough
                    && raw_clip.contains_rect(gbounds)
                {
                    quad_clip
                } else {
                    raw_clip
                };
                text_rec.push_quadrant(
                    quad_clip,
                    tclip,
                    egui::Shape::galley(pos, galley.clone(), *color),
                );
                if *underline > 0 || *strikethrough {
                    for placed in &galley.rows {
                        let rr = placed.rect.translate(pos.to_vec2());
                        if rr.width() <= 0.0 {
                            continue;
                        }
                        if *underline > 0 {
                            let uy = rr.max.y - 1.0;
                            text_rec.push_quadrant(
                                quad_clip,
                                tclip,
                                egui::Shape::line_segment(
                                    [egui::pos2(rr.min.x, uy), egui::pos2(rr.max.x, uy)],
                                    Stroke::new(1.0_f32, *color),
                                ),
                            );
                            if *underline == 2 {
                                text_rec.push_quadrant(
                                    quad_clip,
                                    tclip,
                                    egui::Shape::line_segment(
                                        [
                                            egui::pos2(rr.min.x, uy + 2.0),
                                            egui::pos2(rr.max.x, uy + 2.0),
                                        ],
                                        Stroke::new(1.0_f32, *color),
                                    ),
                                );
                            }
                        }
                        if *strikethrough {
                            let sy = rr.min.y + rr.height() * 0.52;
                            text_rec.push_quadrant(
                                quad_clip,
                                tclip,
                                egui::Shape::line_segment(
                                    [egui::pos2(rr.min.x, sy), egui::pos2(rr.max.x, sy)],
                                    Stroke::new(1.0_f32, *color),
                                ),
                            );
                        }
                    }
                }
            }
            grid_render_cache::PreparedText::Accounting {
                left,
                fill,
                right,
                left_x,
                right_x,
                y,
                color,
                fits,
                underline,
                strikethrough,
            } => {
                let tclip = if *fits {
                    quad_clip
                } else {
                    text_cell_rect.intersect(quad_clip)
                };
                let mut gh = 0.0f32;
                if let Some(g) = left {
                    gh = gh.max(g.size().y);
                    text_rec.push_quadrant(
                        quad_clip,
                        tclip,
                        egui::Shape::galley(egui::pos2(rect.min.x + *left_x, rect.min.y + *y), g.clone(), *color),
                    );
                }
                if let Some((fx, g)) = fill {
                    gh = gh.max(g.size().y);
                    text_rec.push_quadrant(
                        quad_clip,
                        tclip,
                        egui::Shape::galley(egui::pos2(rect.min.x + *fx, rect.min.y + *y), g.clone(), *color),
                    );
                }
                if let Some(g) = right {
                    gh = gh.max(g.size().y);
                    text_rec.push_quadrant(
                        quad_clip,
                        tclip,
                        egui::Shape::galley(egui::pos2(rect.min.x + *right_x, rect.min.y + *y), g.clone(), *color),
                    );
                }
                let x0 = rect.min.x + *left_x;
                let x1 = rect.min.x + *right_x + right.as_ref().map_or(0.0, |g| g.size().x);
                if *underline > 0 && x1 > x0 {
                    let uy = rect.min.y + *y + gh - 1.0;
                    text_rec.push_quadrant(
                        quad_clip,
                        tclip,
                        egui::Shape::line_segment([egui::pos2(x0, uy), egui::pos2(x1, uy)], Stroke::new(1.0_f32, *color)),
                    );
                    if *underline == 2 {
                        text_rec.push_quadrant(
                            quad_clip,
                            tclip,
                            egui::Shape::line_segment(
                                [egui::pos2(x0, uy + 2.0), egui::pos2(x1, uy + 2.0)],
                                Stroke::new(1.0_f32, *color),
                            ),
                        );
                    }
                }
                if *strikethrough && x1 > x0 {
                    let sy = rect.min.y + *y + gh * 0.52;
                    text_rec.push_quadrant(
                        quad_clip,
                        tclip,
                        egui::Shape::line_segment([egui::pos2(x0, sy), egui::pos2(x1, sy)], Stroke::new(1.0_f32, *color)),
                    );
                }
            }
            grid_render_cache::PreparedText::Vertical {
                chars,
                color,
                spill_lr,
            } => {
                let tclip = if rc.text_spill { spill_rect(*spill_lr) } else { rect.intersect(quad_clip) };
                for (dx, dy, cg) in chars.iter() {
                    let pos = rect.min + egui::vec2(*dx, *dy);
                    let cclip = if tclip != quad_clip
                        && tclip.contains_rect(Rect::from_min_size(pos, cg.size()))
                    {
                        quad_clip
                    } else {
                        tclip
                    };
                    text_rec.push_quadrant(quad_clip, cclip, egui::Shape::galley(pos, cg.clone(), *color));
                }
            }
            grid_render_cache::PreparedText::Distributed {
                chars,
                color,
                spill_lr,
                underline,
                strikethrough,
                text_x0,
                text_y0,
                text_w,
                text_h,
            } => {
                let tclip = if rc.text_spill { spill_rect(*spill_lr) } else { rect.intersect(quad_clip) };
                for (dx, dy, cg) in chars.iter() {
                    let pos = rect.min + egui::vec2(*dx, *dy);
                    let cclip = if tclip != quad_clip
                        && tclip.contains_rect(Rect::from_min_size(pos, cg.size()))
                    {
                        quad_clip
                    } else {
                        tclip
                    };
                    text_rec.push_quadrant(quad_clip, cclip, egui::Shape::galley(pos, cg.clone(), *color));
                }
                let x0 = rect.min.x + *text_x0;
                let y0 = rect.min.y + *text_y0;
                if *underline > 0 {
                    let uy = y0 + *text_h - 1.0;
                    text_rec.push_quadrant(quad_clip, tclip, egui::Shape::line_segment([egui::pos2(x0, uy), egui::pos2(x0 + *text_w, uy)], Stroke::new(1.0_f32, *color)));
                    if *underline == 2 {
                        text_rec.push_quadrant(quad_clip, tclip, egui::Shape::line_segment([egui::pos2(x0, uy + 2.0), egui::pos2(x0 + *text_w, uy + 2.0)], Stroke::new(1.0_f32, *color)));
                    }
                }
                if *strikethrough {
                    let sy = y0 + *text_h * 0.52;
                    text_rec.push_quadrant(quad_clip, tclip, egui::Shape::line_segment([egui::pos2(x0, sy), egui::pos2(x0 + *text_w, sy)], Stroke::new(1.0_f32, *color)));
                }
            }
            grid_render_cache::PreparedText::Pills(pills) => {
                let tclip = text_cell_rect.intersect(quad_clip);
                for pill in pills.iter() {
                    let pr = Rect::from_min_size(rect.min + pill.offset, pill.size);
                    let radius = (pill.size.y * 0.45).clamp(3.0, 10.0);
                    text_rec.push_quadrant(
                        quad_clip,
                        tclip,
                        egui::Shape::rect_filled(pr, radius, pill.visual.fill),
                    );
                    text_rec.push_quadrant(
                        quad_clip,
                        tclip,
                        egui::Shape::rect_stroke(
                            pr,
                            radius,
                            Stroke::new(1.0_f32, pill.visual.border),
                            egui::StrokeKind::Inside,
                        ),
                    );
                    text_rec.push_quadrant(
                        quad_clip,
                        tclip,
                        egui::Shape::galley(
                            pr.min + pill.text_offset,
                            std::sync::Arc::clone(&pill.galley),
                            pill.visual.text,
                        ),
                    );
                }
            }
        }

        if let Some((color, double)) = entry.accounting_line {
            for line in accounting_underlines(rect, double, color) {
                text_rec.push_quadrant(quad_clip, rect.intersect(quad_clip), line);
            }
        }
        if let Some(si) = entry.spark_idx {
            extra_sparks.push((rect, quad_clip, si));
        }
        if let Some(mark) = &entry.cf_icon {
            extra_icons.push((rect, quad_clip, mark.clone()));
        }
        if rc.has_notes && rc.wb.sheet(rc.sheet_idx).notes.contains_key(&sheetcore::model::CellRef::new(r, c)) {
            let (rx, ry) = (rect.right(), rect.top());
            text_rec.push_quadrant(
                quad_clip,
                quad_clip,
                egui::Shape::convex_polygon(
                    vec![egui::pos2(rx - 7.0, ry), egui::pos2(rx, ry), egui::pos2(rx, ry + 7.0)],
                    note_triangle_color(rc.grid_pal),
                    Stroke::NONE,
                ),
            );
        }
        if entry.borders.iter().any(|b| b.style != 0) {
            border_builder.add_cell_borders(rect, &entry.borders);
        }
        if rc.ec_bg && rc.error_marks.contains(&(r, c)) {
            let s = 5.0;
            text_rec.push_quadrant(
                quad_clip,
                quad_clip,
                egui::Shape::convex_polygon(
                    vec![rect.left_top(), rect.left_top() + egui::vec2(s, 0.0), rect.left_top() + egui::vec2(0.0, s)],
                    resolve_error_mark_color(rc.ec_color, rc.grid_pal),
                    Stroke::NONE,
                ),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_preview_reuses_region_and_invalidates_on_anchor_or_fork() {
        let _env = crate::test_env::TestEnv::new("table-preview-region");
        let ctx = egui::Context::default();
        let mut sh = sheetcore::Sheet::new("data");
        let value = || sheetcore::Cell { value: sheetcore::Value::Number(1.0), formula: None };
        for r in 0..1000 {
            sh.set(r, 0, value());
            sh.set(r, 1, value());
        }
        let anchor = (0, 0, 0, 0);
        assert_eq!(compute_preview_table_rect(&ctx, &sh, anchor, (0, 0)), (0, 0, 999, 1, false));
        let unexpected = |_: &sheetcore::Sheet, _, _| -> CellRect { panic!("repeat region scan") };
        assert_eq!(preview_region(&ctx, &sh, (0, 0), unexpected), (0, 0, 999, 1));
        assert_eq!(compute_preview_table_rect(&ctx, &sh, (0, 0, 2, 1), (0, 0)), (0, 0, 2, 1, false));
        assert_eq!(compute_preview_table_rect(&ctx, &sh, (0, 9, 0, 9), (0, 9)), (0, 9, 0, 9, false));
        let mut fork = sh.clone();
        sh.set(1000, 0, value());
        fork.set(0, 2, value());
        assert_eq!(sh.cell_revision(), fork.cell_revision());
        assert_eq!(compute_preview_table_rect(&ctx, &sh, anchor, (0, 0)), (0, 0, 1000, 1, false));
        assert_eq!(compute_preview_table_rect(&ctx, &fork, anchor, (0, 0)), (0, 0, 999, 2, false));
    }

    #[test]
    fn dark_mode_adapts_charcoal_text_and_preserves_colors_and_explicit_fills() {
        let light = theme::palette_for(theme::AppTheme::Light);
        let eyecare = theme::palette_for(theme::AppTheme::EyeCare);
        let dark = theme::palette_for(theme::AppTheme::Dark);
        let hc = theme::palette_for(theme::AppTheme::HighContrast);
        let dark_paper = effective_grid_palette(dark, true);

        // 1) 深色与高对比画布下：纯黑及常见财务模板深炭灰文字 (#333333 / #262626 / #1F2937 / #595959) 自动提亮保持高可读性
        assert_eq!(
            resolve_cell_text_color([0, 0, 0], false, false, false, None, dark),
            dark.default_cell_text
        );
        for rgb in [[51, 51, 51], [38, 38, 38], [31, 41, 55], [89, 89, 89]] {
            let col_dark = resolve_cell_text_color(rgb, false, true, false, None, dark);
            assert!(
                contrast_ratio(col_dark, dark.grid_bg) >= 7.0,
                "dark mode charcoal {rgb:?} should meet >=7:1 contrast on grid_bg, got {:.2} ({col_dark:?})",
                contrast_ratio(col_dark, dark.grid_bg)
            );
            assert_eq!(
                resolve_cell_text_color(rgb, false, true, false, None, hc),
                hc.default_cell_text,
                "high contrast charcoal {rgb:?} should map to hc.default_cell_text"
            );
            // 浅色、护眼与深色亮纸画布下保持原始深灰文字
            assert_eq!(
                resolve_cell_text_color(rgb, false, true, false, None, light),
                Color32::from_rgb(rgb[0], rgb[1], rgb[2])
            );
            assert_eq!(
                resolve_cell_text_color(rgb, false, true, false, None, eyecare),
                Color32::from_rgb(rgb[0], rgb[1], rgb[2])
            );
            assert_eq!(
                resolve_cell_text_color(rgb, false, true, false, None, dark_paper),
                Color32::from_rgb(rgb[0], rgb[1], rgb[2])
            );
        }

        // 2) 显式语义彩色文字（红/蓝/绿）在深色模式下原样保留
        for rgb in [
            [200, 30, 30],
            [192, 0, 0],
            [0, 112, 192],
            [0, 0, 255],
            [0, 128, 0],
            [0, 97, 0],
        ] {
            assert_eq!(
                resolve_cell_text_color(rgb, false, true, false, None, dark),
                Color32::from_rgb(rgb[0], rgb[1], rgb[2]),
                "explicit colorful text {rgb:?} must be preserved in dark mode"
            );
        }

        // 3) 单元格存在显式浅色填充底色时，深炭灰文字保持深色以维持清晰对比度
        let bright_yellow = Color32::from_rgb(255, 242, 204);
        assert_eq!(
            resolve_cell_text_color([51, 51, 51], false, true, false, Some(bright_yellow), dark),
            Color32::from_rgb(51, 51, 51)
        );
        let default_on_yellow =
            resolve_cell_text_color([0, 0, 0], false, false, false, Some(bright_yellow), dark);
        assert!(
            contrast_ratio(default_on_yellow, bright_yellow) >= 12.0,
            "default black on bright yellow fill must stay dark"
        );

        // 4) 深色模式下经主题适配后的深色表格条纹行上，#333333 炭灰文字仍自动翻亮
        let dark_stripe = theme_table_fill(false, Some([217, 225, 242]), dark).unwrap();
        let on_stripe =
            resolve_cell_text_color([51, 51, 51], false, true, false, Some(dark_stripe), dark);
        assert!(
            contrast_ratio(on_stripe, dark_stripe) >= 7.0,
            "charcoal text on dark-adapted table stripe must stay readable"
        );

        // 5) 护眼模式与深色亮纸模式下默认无色文字采用主题 default_cell_text，超链接保持亮底可读蓝
        assert_eq!(
            resolve_cell_text_color([0, 0, 0], false, false, false, None, eyecare),
            eyecare.default_cell_text
        );
        assert_eq!(
            resolve_cell_text_color([0, 0, 0], false, false, false, None, dark_paper),
            dark_paper.default_cell_text
        );
        let paper_link = resolve_cell_text_color([0, 0, 0], true, false, false, None, dark_paper);
        assert!(
            contrast_ratio(paper_link, dark_paper.grid_bg) >= 5.0,
            "hyperlink on paper canvas in dark mode must have >=5:1 contrast"
        );
        assert_eq!(
            theme_table_fill(false, Some([217, 225, 242]), dark_paper),
            Some(Color32::from_rgb(217, 225, 242))
        );
    }

    #[test]
    fn dark_mode_mutes_near_white_manual_fills_and_keeps_meaningful_colors() {
        let dark = theme::palette_for(theme::AppTheme::Dark);
        let hc = theme::palette_for(theme::AppTheme::HighContrast);
        // 白、浅灰、极淡隔行色：换成深色，且与画布仍可区分（纯白等同无底纹）
        assert_eq!(theme_cell_fill([255, 255, 255], dark), (dark.grid_bg, true));
        for rgb in [[250, 250, 250], [242, 242, 242], [217, 217, 217], [247, 250, 253], [238, 243, 250]] {
            for pal in [dark, hc] {
                let (bg, adapted) = theme_cell_fill(rgb, pal);
                assert!(adapted && relative_luminance(bg) < 0.12, "{rgb:?} -> {bg:?}");
                assert_ne!(bg, pal.grid_bg, "{rgb:?} 仍应看得出分区");
                // 默认黑字、炭灰字、深红、深蓝和链接都要看得清
                for (fg, link) in [([0, 0, 0], false), ([51, 51, 51], false), ([192, 0, 0], false),
                    ([31, 78, 121], false), ([0, 0, 0], true)] {
                    let text = lift_text_on_dark(
                        resolve_cell_text_color(fg, link, fg != [0, 0, 0], false, Some(bg), pal), bg);
                    assert!(contrast_ratio(text, bg) >= 4.5, "{fg:?} on {rgb:?}: {text:?}");
                }
            }
        }
        let red = lift_text_on_dark(Color32::from_rgb(192, 0, 0), dark.grid_bg);
        assert!(red.r() > red.g() && red.r() > red.b(), "提亮后仍是红色: {red:?}");
        // 带含义的底色、浅色主题和深色亮纸都保持原样
        for rgb in [[255, 242, 204], [255, 255, 0], [255, 199, 206], [198, 239, 206], [221, 235, 247], [191, 191, 191]] {
            assert_eq!(theme_cell_fill(rgb, dark), (Color32::from_rgb(rgb[0], rgb[1], rgb[2]), false));
        }
        for pal in [
            theme::palette_for(theme::AppTheme::Light),
            theme::palette_for(theme::AppTheme::EyeCare),
            effective_grid_palette(dark, true),
        ] {
            assert_eq!(theme_cell_fill([242, 242, 242], pal), (Color32::from_rgb(242, 242, 242), false));
        }
    }

    #[test]
    fn effective_grid_palette_preserves_dark_chrome_and_protects_non_dark_themes() {
        let light = theme::palette_for(theme::AppTheme::Light);
        let eyecare = theme::palette_for(theme::AppTheme::EyeCare);
        let dark = theme::palette_for(theme::AppTheme::Dark);
        let hc = theme::palette_for(theme::AppTheme::HighContrast);

        // 开关关闭时所有主题原样透传
        for pal in [light, eyecare, dark, hc] {
            let same = effective_grid_palette(pal, false);
            assert_eq!(same.theme, pal.theme);
            assert_eq!(same.grid_bg, pal.grid_bg);
            assert_eq!(same.grid_line, pal.grid_line);
            assert_eq!(same.default_cell_text, pal.default_cell_text);
            assert_eq!(same.ribbon_bg, pal.ribbon_bg);
        }

        // 深色模式开启纸张画布：网格区切换为亮纸色，外围深色界面 chrome 完整保留
        let paper = effective_grid_palette(dark, true);
        assert_eq!(paper.theme, theme::AppTheme::Dark);
        assert_eq!(paper.grid_bg, light.grid_bg);
        assert_eq!(paper.grid_line, light.grid_line);
        assert_eq!(paper.default_cell_text, light.default_cell_text);
        assert_eq!(paper.ribbon_bg, dark.ribbon_bg);
        assert_eq!(paper.page_bg, dark.page_bg);
        assert_eq!(paper.card_bg, dark.card_bg);
        assert_eq!(paper.card_border, dark.card_border);
        assert_eq!(paper.title_bg, dark.title_bg);
        assert_eq!(paper.status_bg, dark.status_bg);
        assert_eq!(paper.header_bg, dark.header_bg);
        assert_eq!(paper.header_sel, dark.header_sel);
        assert_eq!(paper.header_text, dark.header_text);
        assert_eq!(paper.accent, dark.accent);
        assert_eq!(paper.text, dark.text);
        assert_eq!(paper.dialog_bg, dark.dialog_bg);

        // 高对比度、护眼、浅色模式不受 paper_canvas_in_dark 影响
        let hc_same = effective_grid_palette(hc, true);
        assert_eq!(hc_same.grid_bg, hc.grid_bg);
        assert_eq!(hc_same.grid_line, hc.grid_line);
        assert_eq!(hc_same.default_cell_text, hc.default_cell_text);

        let eye_same = effective_grid_palette(eyecare, true);
        assert_eq!(eye_same.grid_bg, eyecare.grid_bg);
        assert_eq!(eye_same.grid_line, eyecare.grid_line);
        assert_eq!(eye_same.default_cell_text, eyecare.default_cell_text);

        let light_same = effective_grid_palette(light, true);
        assert_eq!(light_same.grid_bg, light.grid_bg);
    }

    #[test]
    fn density_row_scale_maps_all_tiers_and_falls_back_safely() {
        assert!((density_row_scale(0) - 0.92).abs() < 1e-6);
        assert!((density_row_scale(1) - 1.0).abs() < 1e-6);
        assert!((density_row_scale(2) - 1.18).abs() < 1e-6);
        assert!((density_row_scale(3) - 1.0).abs() < 1e-6);
        assert!((density_row_scale(255) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn cf_data_bar_mesh_emits_rounded_horizontal_gradient_negative_bars_and_crisp_axis() {
        let cell = Rect::from_min_size(egui::pos2(10.0, 20.0), Vec2::new(100.0, 22.0));
        let pos_bar = sheetcore::cf::BarOverlay {
            start: 0.0,
            end: 0.75,
            axis: None,
            color: [99, 142, 198],
            is_neg: false,
            show_value: true,
        };
        for theme in theme::AppTheme::ALL {
            let pal = theme::palette_for(theme);
            let mut mesh = egui::Mesh::default();
            let painted_w = append_cf_data_bar_to_mesh(&mut mesh, cell, pos_bar, pal);
            assert!(painted_w.is_some_and(|w| w > 60.0));
            assert_eq!(mesh.indices.len() % 3, 0);
            // 圆角扇形顶点数远高于旧的 4 顶点扁平矩形
            assert!(mesh.vertices.len() > 10, "{theme:?} expected rounded gradient mesh");
            for v in &mesh.vertices {
                assert!(v.pos.x.is_finite() && v.pos.y.is_finite());
                assert!(
                    cell.expand(0.5).contains(v.pos),
                    "vertex {:?} out of cell bounds {:?}",
                    v.pos,
                    cell
                );
            }
            // 正值条左端 alpha 高于右端（由浓到淡水平渐变）
            let min_x = mesh.vertices.iter().map(|v| v.pos.x).fold(f32::INFINITY, f32::min);
            let max_x = mesh.vertices.iter().map(|v| v.pos.x).fold(f32::NEG_INFINITY, f32::max);
            let left_alpha = mesh
                .vertices
                .iter()
                .filter(|v| (v.pos.x - min_x).abs() < 0.25)
                .map(|v| v.color.a())
                .min()
                .unwrap();
            let right_alpha = mesh
                .vertices
                .iter()
                .filter(|v| (v.pos.x - max_x).abs() < 0.25)
                .map(|v| v.color.a())
                .min()
                .unwrap();
            assert!(
                left_alpha > right_alpha,
                "{theme:?} positive bar should fade left->right ({left_alpha} vs {right_alpha})"
            );
        }

        // 跨零双向负值条：零轴在 0.5，负值向左延伸，右侧贴轴浓、左端渐淡，同时绘制清晰零轴线
        let neg_bar = sheetcore::cf::BarOverlay {
            start: 0.15,
            end: 0.5,
            axis: Some(0.5),
            color: [220, 53, 69],
            is_neg: true,
            show_value: true,
        };
        let dark = theme::palette_for(theme::AppTheme::Dark);
        let mut neg_mesh = egui::Mesh::default();
        assert!(append_cf_data_bar_to_mesh(&mut neg_mesh, cell, neg_bar, dark).is_some());
        let has_axis = neg_mesh.vertices.iter().any(|v| v.color == dark.text_weak);
        assert!(has_axis, "bidirectional data bar must emit crisp zero axis line");
        let bar_verts: Vec<_> = neg_mesh
            .vertices
            .iter()
            .filter(|v| v.color != dark.text_weak)
            .collect();
        let min_x = bar_verts.iter().map(|v| v.pos.x).fold(f32::INFINITY, f32::min);
        let max_x = bar_verts.iter().map(|v| v.pos.x).fold(f32::NEG_INFINITY, f32::max);
        let left_alpha = bar_verts
            .iter()
            .filter(|v| (v.pos.x - min_x).abs() < 0.25)
            .map(|v| v.color.a())
            .max()
            .unwrap();
        let right_alpha = bar_verts
            .iter()
            .filter(|v| (v.pos.x - max_x).abs() < 0.25)
            .map(|v| v.color.a())
            .max()
            .unwrap();
        assert!(
            right_alpha > left_alpha,
            "negative bar should fade from axis right -> tip left ({right_alpha} vs {left_alpha})"
        );

        // 极窄条与零宽条安全无 NaN
        let tiny_bar = sheetcore::cf::BarOverlay {
            start: 0.0,
            end: 0.015,
            axis: None,
            color: [45, 178, 160],
            is_neg: false,
            show_value: true,
        };
        let mut tiny_mesh = egui::Mesh::default();
        assert!(append_cf_data_bar_to_mesh(&mut tiny_mesh, cell, tiny_bar, dark).is_some());
        assert!(tiny_mesh.vertices.iter().all(|v| v.pos.x.is_finite() && v.pos.y.is_finite()));
    }

    #[test]
    fn filter_funnel_shapes_match_rounded_cap_weight_across_all_themes() {
        let btn = Rect::from_center_size(egui::pos2(80.0, 30.0), Vec2::splat(14.0));
        for theme in theme::AppTheme::ALL {
            let pal = theme::palette_for(theme);
            for hovered in [false, true] {
                let mut idle_shapes = Vec::new();
                emit_filter_funnel_shapes(btn, false, hovered, pal, |s| idle_shapes.push(s));
                let idle_caps = idle_shapes
                    .iter()
                    .filter(|s| matches!(s, egui::Shape::Circle(_)))
                    .count();
                assert_eq!(idle_caps, 3, "{theme:?} idle chevron should have 3 round caps/join");

                let mut active_shapes = Vec::new();
                emit_filter_funnel_shapes(btn, true, hovered, pal, |s| active_shapes.push(s));
                let has_closed = active_shapes.iter().any(|s| {
                    matches!(s, egui::Shape::Path(p) if p.closed && p.stroke.width >= 1.2)
                });
                assert!(has_closed, "{theme:?} active funnel must emit crisp closed outline");
            }
        }
    }

    #[test]
    fn theme_pivot_fill_adapts_for_dark_and_high_contrast_preserving_light_and_paper() {
        use sheetcore::pivot_multi::{PivotLayout, PivotSpec2};
        use sheetcore::pivot_engine::{PivotRowKind, PivotTableModel};
        let light = theme::palette_for(theme::AppTheme::Light);
        let dark = theme::palette_for(theme::AppTheme::Dark);
        let dark_paper = effective_grid_palette(dark, true);
        let hc = theme::palette_for(theme::AppTheme::HighContrast);
        let mut pivot = PivotTableModel::new(
            "Pivot1".into(),
            "Sheet1".into(),
            None,
            0,
            (0, 0),
            PivotSpec2 {
                source: (0, 0, 4, 2),
                rows: Vec::new(),
                cols: Vec::new(),
                values: Vec::new(),
                filters: Vec::new(),
                layout: PivotLayout::default(),
            },
        );
        pivot.last_meta.anchor = (0, 0);
        pivot.last_meta.row_kinds = vec![PivotRowKind::Header, PivotRowKind::Detail];
        let auto_pal = pivot.options.style_theme.palette();
        let pastel_hdr = auto_pal.header_bg;
        let pastel_stripe = auto_pal.banded_bg;
        let vivid_user = [255u8, 199, 206];

        // Light and Dark+Paper preserve original pastel pivot zebra fills verbatim.
        assert_eq!(
            theme_pivot_fill(&pivot, 1, 0, pastel_stripe, false, light),
            (Color32::from_rgb(pastel_stripe[0], pastel_stripe[1], pastel_stripe[2]), false)
        );
        assert_eq!(
            theme_pivot_fill(&pivot, 1, 0, pastel_stripe, false, dark_paper),
            (Color32::from_rgb(pastel_stripe[0], pastel_stripe[1], pastel_stripe[2]), false)
        );

        // Dark and HighContrast transform pastel pivot fills into dark surfaces readable with light text.
        for pal in [dark, hc] {
            for (r, rgb) in [(0u32, pastel_hdr), (1u32, pastel_stripe)] {
                let (adapted, did_adapt) = theme_pivot_fill(&pivot, r, 0, rgb, false, pal);
                assert!(did_adapt, "{:?} row {r} should adapt auto pivot fill", pal.theme);
                assert!(
                    relative_luminance(adapted) < 0.20,
                    "{:?} adapted pivot fill {adapted:?} must stay dark",
                    pal.theme
                );
                let cr = contrast_ratio(pal.default_cell_text, adapted);
                assert!(
                    cr >= 4.5,
                    "{:?} default text vs adapted pivot fill {adapted:?} must meet WCAG AA >= 4.5, got {cr:.2}",
                    pal.theme
                );
            }
            // 分类汇总行在深色画布上同样要与隔行底纹、普通行拉开。
            pivot.last_meta.row_kinds.push(PivotRowKind::Subtotal(0));
            let (subtotal, adapted) =
                theme_pivot_fill(&pivot, 2, 0, auto_pal.subtotal_row_bg(), false, pal);
            assert!(adapted);
            assert!(contrast_ratio(pal.default_cell_text, subtotal) >= 4.5);
            for other in [theme_pivot_fill(&pivot, 1, 0, pastel_stripe, false, pal).0, pal.grid_bg] {
                assert!(
                    subtotal.r().abs_diff(other.r()) >= 10,
                    "{:?} subtotal {subtotal:?} too close to {other:?}",
                    pal.theme
                );
            }
            pivot.last_meta.row_kinds.pop();
            // User custom vivid fill (not in auto theme palette) is preserved untouched.
            assert_eq!(
                theme_pivot_fill(&pivot, 1, 0, vivid_user, false, pal),
                (Color32::from_rgb(vivid_user[0], vivid_user[1], vivid_user[2]), false)
            );
        }
    }

    #[test]
    fn multiline_wrap_decorations_alignment_clip_and_rotation_guard() {
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let _ = ctx.run(Default::default(), |_| {});
        let painter = ctx.layer_painter(egui::LayerId::background());

        // 1) Wrapped galley with underline + strikethrough + RIGHT alignment:
        //    - Every wrapped row gets TextFormat underline/strikethrough.
        //    - `galley.rect.min.x < 0` for Align::RIGHT so `pos.x + row.rect.min.x..pos.x + row.rect.max.x`
        //      stays inside the cell instead of projecting rightward past `pos.x`.
        let galley = grid_render_cache::layout_cell_galley_decorated(
            &painter,
            "Alpha Beta Gamma Delta Epsilon Zeta".into(),
            egui::FontId::proportional(14.0),
            Color32::BLACK,
            false,
            0,
            Some(70.0),
            egui::Align::RIGHT,
            true,
            true,
        );
        assert!(galley.rows.len() >= 2, "must wrap into multiple lines");
        assert!(galley.rect.min.x < -1.0, "right-aligned galley.rect.min.x must be negative, got {:?}", galley.rect);
        for sec in &galley.job.sections {
            assert!(sec.format.underline.width > 0.0, "per-line underline must be set in TextFormat");
            assert!(sec.format.strikethrough.width > 0.0, "per-line strikethrough must be set in TextFormat");
        }
        let w_rect = 82.0f32;
        let right_pad = 6.0f32;
        let grect = galley.rect;
        let x = w_rect - right_pad - grect.max.x;
        let text_bounds = grect.translate(egui::vec2(x, 2.0));
        assert!(
            text_bounds.min.x >= 0.0 && text_bounds.max.x <= w_rect - right_pad + 1.0,
            "right-aligned visible text rect must align cleanly to right edge, got {text_bounds:?}"
        );
        let full_bounds = grect.union(galley.mesh_bounds).translate(egui::vec2(x, 2.0));
        assert!(
            full_bounds.contains_rect(text_bounds),
            "clip bounds must enclose both logical text rect and tessellated decoration mesh, got {full_bounds:?}"
        );
        for row in &galley.rows {
            if !row.glyphs.is_empty() {
                let x1 = x + row.rect.min.x;
                let x2 = x + row.rect.max.x;
                assert!(
                    x1 >= 0.0 && x2 <= w_rect - right_pad + 1.0 && x2 > x1,
                    "per-row double-underline coords [{x1}, {x2}] must align inside cell [0, {}]",
                    w_rect - right_pad
                );
            }
        }

        // 2) CellTextInsets::new_scaled scales indent_px with zoom_scale.
        let mut st = sheetcore::style::CellStyle::default();
        st.indent = 2;
        st.size = 11.0;
        let i1 = CellTextInsets::new_scaled(&st, false, false, 1.0);
        let i2 = CellTextInsets::new_scaled(&st, false, false, 2.0);
        let ih = CellTextInsets::new_scaled(&st, false, false, 0.5);
        assert!((i2.indent_px - i1.indent_px * 2.0).abs() < 0.01);
        assert!((ih.indent_px - i1.indent_px * 0.5).abs() < 0.01);
    }

    #[test]
    fn table_totals_row_dynamic_style_and_theme_adaptation() {
        use sheetcore::style::{Border, BorderSide};
        use sheetcore::table::{Table, table_style_palette};

        let light = theme::palette_for(theme::AppTheme::Light);
        let eyecare = theme::palette_for(theme::AppTheme::EyeCare);
        let dark = theme::palette_for(theme::AppTheme::Dark);
        let dark_paper = effective_grid_palette(dark, true);
        let hc = theme::palette_for(theme::AppTheme::HighContrast);

        let mut table = Table {
            name: "Orders".into(),
            display: "Orders".into(),
            range: (4, 0, 8, 3),
            columns: vec!["A".into(), "B".into(), "C".into(), "D".into()],
            header_row: true,
            totals_row: true,
            style_name: "TableStyleMedium2".into(),
            ..Table::default()
        };
        let (hdr_rgb, _, stripe_even, stripe_odd, border_rgb) =
            table_style_palette(&table.style_name);

        // 1) Header, alternating body rows, and totals row in light theme.
        let hdr = resolve_table_cell_style(Some(&table), 4, false, light);
        assert!(hdr.is_header && !hdr.is_total);
        assert_eq!(hdr.fill, Some(Color32::from_rgb(hdr_rgb[0], hdr_rgb[1], hdr_rgb[2])));
        assert_eq!(hdr.borders, [None; 4]);

        let odd_body = resolve_table_cell_style(Some(&table), 5, false, light);
        assert!(!odd_body.is_header && !odd_body.is_total);
        assert_eq!(
            odd_body.fill,
            stripe_odd.map(|c| Color32::from_rgb(c[0], c[1], c[2]))
        );
        assert_eq!(odd_body.borders, [None; 4]);

        let even_body = resolve_table_cell_style(Some(&table), 6, false, light);
        assert!(!even_body.is_header && !even_body.is_total);
        assert_eq!(
            even_body.fill,
            stripe_even.map(|c| Color32::from_rgb(c[0], c[1], c[2]))
        );
        assert_eq!(even_body.borders, [None; 4]);

        let tot_light = resolve_table_cell_style(Some(&table), 8, false, light);
        assert!(!tot_light.is_header && tot_light.is_total);
        assert_eq!(tot_light.fill, None, "totals row must not inherit zebra stripe fill");
        assert_eq!(tot_light.borders[BorderSide::Left.idx()], None);
        assert_eq!(tot_light.borders[BorderSide::Right.idx()], None);
        assert_eq!(
            tot_light.borders[BorderSide::Top.idx()],
            Some(Border { style: 1, color: hdr_rgb })
        );
        assert_eq!(
            tot_light.borders[BorderSide::Bottom.idx()],
            Some(Border { style: 4, color: hdr_rgb })
        );

        // 2) Theme adaptation: EyeCare and Dark+Paper keep hdr_rgb; Dark uses border_rgb; HC uses pal.text.
        assert_eq!(
            resolve_table_cell_style(Some(&table), 8, false, eyecare).borders[BorderSide::Top.idx()],
            Some(Border { style: 1, color: hdr_rgb })
        );
        assert_eq!(
            resolve_table_cell_style(Some(&table), 8, false, dark_paper).borders[BorderSide::Bottom.idx()],
            Some(Border { style: 4, color: hdr_rgb })
        );
        let tot_dark = resolve_table_cell_style(Some(&table), 8, false, dark);
        assert_eq!(
            tot_dark.borders[BorderSide::Top.idx()],
            Some(Border { style: 1, color: border_rgb })
        );
        assert_eq!(
            tot_dark.borders[BorderSide::Bottom.idx()],
            Some(Border { style: 4, color: border_rgb })
        );
        let dark_border_c32 = Color32::from_rgb(border_rgb[0], border_rgb[1], border_rgb[2]);
        assert!(
            contrast_ratio(dark_border_c32, dark.grid_bg) >= 4.5,
            "dark-mode totals border must maintain strong contrast on dark grid_bg"
        );
        let tot_hc = resolve_table_cell_style(Some(&table), 8, false, hc);
        let hc_rgb = [hc.text.r(), hc.text.g(), hc.text.b()];
        assert_eq!(
            tot_hc.borders[BorderSide::Bottom.idx()],
            Some(Border { style: 4, color: hc_rgb })
        );

        // 3) Live style preview matches dynamic totals row styling (bold + clean fill + thin top + double bottom).
        let preview = crate::wps_menus::LiveStylePreview {
            table_style_name: Some("TableStyleMedium7".into()),
            ..Default::default()
        };
        let (green_hdr, _, _, _, _) = table_style_palette("TableStyleMedium7");
        let ov = apply_live_preview_to_cell(
            &sheetcore::style::CellStyle::default(),
            &preview,
            &[],
            Some((4, 0, 8, 3, true)),
            8,
            1,
            light,
        )
        .expect("live preview must apply to totals row");
        assert_eq!(ov.table_header, Some(false));
        assert_eq!(ov.table_total, Some(true));
        assert_eq!(ov.table_fill, Some(None));
        assert!(ov.style.bold);
        assert_eq!(ov.style.border[BorderSide::Top.idx()], Border { style: 1, color: green_hdr });
        assert_eq!(ov.style.border[BorderSide::Bottom.idx()], Border { style: 4, color: green_hdr });

        // 4) Headerless table with totals_row still styles its bottom row as totals;
        //    degenerate 1-row table prioritizes header; totals_row=false restores normal stripe & no borders.
        let headerless = Table { header_row: false, ..table.clone() };
        assert!(resolve_table_cell_style(Some(&headerless), 8, false, light).is_total);

        let degenerate = Table { range: (4, 0, 4, 3), ..table.clone() };
        let deg_vis = resolve_table_cell_style(Some(&degenerate), 4, false, light);
        assert!(deg_vis.is_header && !deg_vis.is_total);
        assert_eq!(deg_vis.borders, [None; 4]);

        let fp_with_totals = grid_render_cache::tables_fingerprint(std::slice::from_ref(&table));
        table.totals_row = false;
        let fp_without_totals = grid_render_cache::tables_fingerprint(std::slice::from_ref(&table));
        assert_ne!(
            fp_with_totals, fp_without_totals,
            "toggling totals_row must invalidate retained grid cell cache via tables_fingerprint"
        );
        let last_plain = resolve_table_cell_style(Some(&table), 8, false, light);
        assert!(!last_plain.is_total);
        assert_eq!(last_plain.borders, [None; 4]);
    }

    #[test]
    fn table_totals_row_renders_bold_and_top_double_bottom_borders_in_retained_and_dump_paths() {
        use sheetcore::cf::{DxfBorder, Overlay};
        use sheetcore::model::{Cell, Value};
        use sheetcore::richtext::RichRun;
        use sheetcore::style::{Border, BorderSide, CellStyle};
        use sheetcore::table::{Table, table_style_palette};

        let _env = crate::test_env::TestEnv::new("table-totals-row-dynamic-style");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let _ = ctx.run(Default::default(), |_| {});
        let painter = ctx.layer_painter(egui::LayerId::background());
        let mut app = crate::SheetApp::new_with_context(&ctx, None);

        let (hdr_rgb, _, _, _, _) = table_style_palette("TableStyleMedium2");
        let explicit_top = Border { style: 2, color: [192, 0, 0] };
        let explicit_fill = [255, 242, 204];
        let custom_sid = app.wb.styles.intern(CellStyle {
            fill: Some(explicit_fill),
            border: [
                Border::default(),
                Border::default(),
                explicit_top,
                Border::default(),
            ],
            ..CellStyle::default()
        });

        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::text("订单"), formula: None });
            sh.set(1, 0, Cell { value: Value::text("ORD-1"), formula: None });
            sh.set(2, 0, Cell { value: Value::text("ORD-2"), formula: None });
            // Row 3 is the Table totals row:
            // col 0: plain unstyled text (like 02_rendering_layout.xlsx row 5005)
            // col 1: completely empty totals cell (must still get top/bottom borders)
            // col 2: cell with explicit fill + explicit top medium border
            // col 3: rich-text totals cell (runs must also become bold)
            sh.set(3, 0, Cell { value: Value::text("总计"), formula: None });
            sh.set(3, 2, Cell { value: Value::Number(1234.0), formula: None });
            sh.set_style(3, 2, custom_sid);
            sh.set(3, 3, Cell { value: Value::text("含税合计"), formula: None });
            sh.rich.insert(
                (3, 3),
                vec![
                    RichRun::plain("含税"),
                    RichRun {
                        bold: false,
                        ..RichRun::plain("合计")
                    },
                ],
            );
            sh.tables.push(Table {
                name: "RenderingOrders".into(),
                display: "RenderingOrders".into(),
                range: (0, 0, 3, 3),
                columns: vec!["订单".into(), "备注".into(), "金额".into(), "说明".into()],
                header_row: true,
                totals_row: true,
                style_name: "TableStyleMedium2".into(),
                ..Table::default()
            });
        }

        let mut cf_map = std::collections::HashMap::new();
        cf_map.insert(
            (3, 2),
            Overlay {
                border: Some(DxfBorder {
                    sides: [None, None, None, Some(("thick".into(), [0, 128, 0]))],
                }),
                ..Overlay::default()
            },
        );

        let light = theme::palette_for(theme::AppTheme::Light);
        let error_marks = std::collections::HashSet::new();
        let locks = sheetcore::sync::LockTable::new(30_000);
        let rc = CellRenderCtx {
            wb: &app.wb,
            sheet_idx: 0,
            layout_zoom: 1.0,
            font_zoom: 1.0,
            paint_scale: 1.0,
            show_formulas: false,
            text_spill: true,
            tabular_nums: false,
            ec_bg: false,
            ec_color: Color32::GREEN,
            error_marks: &error_marks,
            net_site: None,
            locks: &locks,
            has_notes: false,
            has_spanned_links: false,
            cf_map: &cf_map,
            grid_pal: light,
            painter: &painter,
            live_preview: None,
            preview_rects: &[],
            preview_table_rect: None,
        };
        let rect = Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(100.0, 22.0));
        let mut caches = grid_render_cache::Rules::default();

        // Data row (2, 0) is NOT bold and has NO dynamic borders.
        let body_cell = SheetApp::build_prepared_cell(&rc, &mut caches, rect, 2, 0, None);
        assert_eq!(body_cell.borders, [Border::default(); 4]);
        let body_font = match &body_cell.text {
            grid_render_cache::PreparedText::Single { galley, .. } => {
                galley.job.sections[0].format.font_id.clone()
            }
            _ => panic!("expected Single text for body row"),
        };

        // Totals row (3, 0): bold font, clean non-striped background, thin top + double bottom border.
        let tot_text_cell = SheetApp::build_prepared_cell(&rc, &mut caches, rect, 3, 0, None);
        assert_eq!(tot_text_cell.bg_fill, None);
        assert_eq!(tot_text_cell.borders[BorderSide::Left.idx()].style, 0);
        assert_eq!(tot_text_cell.borders[BorderSide::Right.idx()].style, 0);
        assert_eq!(
            tot_text_cell.borders[BorderSide::Top.idx()],
            Border { style: 1, color: hdr_rgb }
        );
        assert_eq!(
            tot_text_cell.borders[BorderSide::Bottom.idx()],
            Border { style: 4, color: hdr_rgb }
        );
        let expected_bold_font = cell_display_font(&ctx, "", 11.0 * 4.0 / 3.0, true, false, false, "总计");
        let tot_font = match &tot_text_cell.text {
            grid_render_cache::PreparedText::Single { galley, .. } => {
                galley.job.sections[0].format.font_id.clone()
            }
            _ => panic!("expected Single text for totals row"),
        };
        assert_eq!(tot_font, expected_bold_font, "totals row cell must use bold display font");
        assert_ne!(tot_font.family, body_font.family, "totals row bold family must differ from body row regular family");

        // Empty totals row cell (3, 1): still gets top thin + bottom double borders across the table.
        let tot_empty_cell = SheetApp::build_prepared_cell(&rc, &mut caches, rect, 3, 1, None);
        assert_eq!(tot_empty_cell.bg_fill, None);
        assert_eq!(
            tot_empty_cell.borders[BorderSide::Top.idx()],
            Border { style: 1, color: hdr_rgb }
        );
        assert_eq!(
            tot_empty_cell.borders[BorderSide::Bottom.idx()],
            Border { style: 4, color: hdr_rgb }
        );

        // Precedence on (3, 2): explicit fill kept, explicit Top border (style 2) kept,
        // CF Bottom border (thick = style 3) overrides dynamic double border.
        let tot_override = SheetApp::build_prepared_cell(&rc, &mut caches, rect, 3, 2, None);
        assert_eq!(
            tot_override.bg_fill,
            Some(Color32::from_rgb(explicit_fill[0], explicit_fill[1], explicit_fill[2]))
        );
        assert_eq!(tot_override.borders[BorderSide::Top.idx()], explicit_top);
        assert_eq!(
            tot_override.borders[BorderSide::Bottom.idx()],
            Border { style: Border::from_ooxml_name("thick"), color: [0, 128, 0] }
        );

        // Rich-text totals cell (3, 3): every run inherits totals-row bold font.
        let tot_rich = SheetApp::build_prepared_cell(&rc, &mut caches, rect, 3, 3, None);
        let (expected_rich_bold_fam, _, _) = bold_font("", 11.0 * 4.0 / 3.0);
        match &tot_rich.text {
            grid_render_cache::PreparedText::Rich { galley, .. } => {
                assert_eq!(galley.job.sections.len(), 2);
                for sec in &galley.job.sections {
                    assert_eq!(
                        sec.format.font_id.family, expected_rich_bold_fam,
                        "every rich run on totals row must render bold"
                    );
                }
            }
            _ => panic!("expected Rich text for (3,3)"),
        }

        // Immediate/dump paint path (`paint_cell`) matches retained path on borders.
        let mut dump = Vec::new();
        app.paint_cell(&painter, rect, 3, 0, None, None, true, &mut dump);
        assert!(
            dump.iter().any(|line| line.starts_with("border (3,0)") && line.contains("上1 下4")),
            "paint_cell dump must emit thin top (1) + double bottom (4) borders, got: {dump:?}"
        );
        let mut dump_empty = Vec::new();
        app.paint_cell(&painter, rect, 3, 1, None, None, true, &mut dump_empty);
        assert!(
            dump_empty.iter().any(|line| line.starts_with("border (3,1)") && line.contains("上1 下4")),
            "paint_cell dump must emit borders even on empty totals row cells, got: {dump_empty:?}"
        );
    }

    #[test]
    fn dv_index_shared_key_avoids_thrashing_and_invalidates_on_non_pill_precedence_change() {
        let _env = crate::test_env::TestEnv::new("retained-dv-index-m18");
        let ctx = egui::Context::default();
        let _ = ctx.run(egui::RawInput::default(), |_| {});
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.wb_epoch = 7;
        app.doc_gen = 42;
        {
            let sh = app.wb.sheet_mut(0);
            for r in 0..4u32 {
                sh.set(
                    r,
                    0,
                    sheetcore::Cell {
                        value: sheetcore::Value::Text("通过".into()),
                        formula: None,
                    },
                );
            }
            // > 4 DV rules so both `dv_find_cached` and `retained.rs` use `caches.dv_index`.
            // Rule 0 (higher priority, non-pill) initially covers only (0, 0).
            sh.dv.push(sheetcore::dv::DataValidation {
                ranges: vec![(0, 0, 0, 0)],
                kind: sheetcore::dv::DvKind::Whole,
                ..Default::default()
            });
            for col in 10..14u32 {
                sh.dv.push(sheetcore::dv::DataValidation {
                    ranges: vec![(0, col, 0, col)],
                    kind: sheetcore::dv::DvKind::Whole,
                    ..Default::default()
                });
            }
            // Rule 5 (lower priority, pill_style = true) covers (0, 0)..=(3, 0).
            sh.dv.push(sheetcore::dv::DataValidation {
                ranges: vec![(0, 0, 3, 0)],
                kind: sheetcore::dv::DvKind::List,
                f1: "\"通过,驳回\"".into(),
                pill_style: true,
                ..Default::default()
            });
        }

        let sh_id = app.wb.sheet(0).identity;
        let sh_ver = app.wb.sheet(0).cell_version().clone();
        app.caches.cf_inputs.activate_sheet_for_doc(
            sh_id,
            app.workspace.wb_epoch,
            app.doc_uid,
            app.doc_gen,
            app.wb.coord_epoch(),
            &sh_ver,
            app.wb.date_system,
            &mut app.caches.cf_stats,
            &mut app.caches.cf_cache,
            &mut app.caches.cf_stats_gen,
        );
        let mut epoch = grid_render_cache::CellCacheEpoch {
            sheet_id: sh_id,
            doc_uid: app.doc_uid,
            coord_epoch: app.wb.coord_epoch(),
            doc_gen: app.doc_gen,
            cells: sh_ver.clone(),
            style_rev: app.wb.sheet(0).display_style_revision(),
            styles_len: app.wb.styles.len(),
            cf_gen: app.caches.cf_inputs.generation,
            cols_rev: app.wb.sheet(0).cols.revision(),
            rows_rev: app.wb.sheet(0).rows.revision(),
            hidden_cols_rev: app.wb.sheet(0).hidden_cols.revision(),
            font_zoom_bits: 1.0f32.to_bits(),
            layout_zoom_bits: 1.0f32.to_bits(),
            paint_scale_bits: 1.0f32.to_bits(),
            show_formulas: false,
            protected: false,
            date_system: app.wb.date_system,
            text_spill: true,
            fonts_gen: 0,
            font_atlas: grid_render_cache::FontAtlasId::current(&ctx),
            tables_fp: 0,
            pivots_fp: 0,
            sparklines_len: 0,
            theme: 0,
            tabular_nums: false,
            filter_fp: None,
        };
        app.caches
            .cf_inputs
            .grid
            .ensure_epoch_with_sheet(&epoch, Some(app.wb.sheet(0)));

        // Populate `caches.cf_inputs.dv_index` via `main.rs::dv_find_cached` first.
        assert!(app.dv_find_cached(app.wb.sheet(0), 1, 0).is_some_and(|d| d.pill_style));
        let key_after_main = app
            .caches
            .cf_inputs
            .dv_index
            .borrow()
            .as_ref()
            .expect("dv_index populated")
            .key;

        // Render via `retained.rs::build_prepared_cell` -> MUST hit the exact same DvIndexCacheKey!
        let painter = ctx.layer_painter(egui::LayerId::background());
        let cf_map = std::collections::HashMap::new();
        let error_marks = std::collections::HashSet::new();
        let locks = sheetcore::sync::LockTable::new(30_000);
        let light = theme::palette_for(theme::AppTheme::Light);
        let rect = Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(100.0, 22.0));
        {
            let rc = CellRenderCtx {
                wb: &app.wb,
                sheet_idx: 0,
                layout_zoom: 1.0,
                font_zoom: 1.0,
                paint_scale: 1.0,
                show_formulas: false,
                text_spill: true,
                tabular_nums: false,
                ec_bg: false,
                ec_color: Color32::GREEN,
                error_marks: &error_marks,
                net_site: None,
                locks: &locks,
                has_notes: false,
                has_spanned_links: false,
                cf_map: &cf_map,
                grid_pal: light,
                painter: &painter,
                live_preview: None,
                preview_rects: &[],
                preview_table_rect: None,
            };
            let cell_row0 =
                SheetApp::build_prepared_cell(&rc, &mut app.caches.cf_inputs, rect, 0, 0, None);
            assert!(
                !matches!(cell_row0.text, grid_render_cache::PreparedText::Pills(_)),
                "row 0 shadowed by higher-priority non-pill rule 0 must not render pills"
            );
            let cell_row1 =
                SheetApp::build_prepared_cell(&rc, &mut app.caches.cf_inputs, rect, 1, 0, None);
            assert!(
                matches!(cell_row1.text, grid_render_cache::PreparedText::Pills(_)),
                "row 1 covered by pill rule 5 must render pills"
            );
        }
        let key_after_retained = app
            .caches
            .cf_inputs
            .dv_index
            .borrow()
            .as_ref()
            .expect("dv_index present")
            .key;
        assert_eq!(
            key_after_retained, key_after_main,
            "M18: retained.rs and main.rs must share identical DvIndexCacheKey without thrashing"
        );

        // Now expand higher-priority non-pill rule 0 to cover rows 0..=2 (shadowing row 1)!
        let fp_before = crate::option_pills::dv_pill_fingerprint(&app.wb.sheet(0).dv);
        app.wb.sheet_mut(0).dv[0].ranges = vec![(0, 0, 2, 0)];
        app.doc_gen += 1;
        let fp_after = crate::option_pills::dv_pill_fingerprint(&app.wb.sheet(0).dv);
        assert_ne!(
            fp_before, fp_after,
            "M18: modifying higher-priority non-pill DV range must change dv_pill_fingerprint"
        );

        epoch.doc_gen = app.doc_gen;
        app.caches.cf_inputs.activate_sheet_for_doc(
            sh_id,
            app.workspace.wb_epoch,
            app.doc_uid,
            app.doc_gen,
            app.wb.coord_epoch(),
            &sh_ver,
            app.wb.date_system,
            &mut app.caches.cf_stats,
            &mut app.caches.cf_cache,
            &mut app.caches.cf_stats_gen,
        );
        app.caches
            .cf_inputs
            .grid
            .ensure_epoch_with_sheet(&epoch, Some(app.wb.sheet(0)));
        assert!(
            app.caches.cf_inputs.grid.cells.is_empty(),
            "M18: RetainedGridCache must clear cached pill cells when non-pill DV precedence changes"
        );

        let rc2 = CellRenderCtx {
            wb: &app.wb,
            sheet_idx: 0,
            layout_zoom: 1.0,
            font_zoom: 1.0,
            paint_scale: 1.0,
            show_formulas: false,
            text_spill: true,
            tabular_nums: false,
            ec_bg: false,
            ec_color: Color32::GREEN,
            error_marks: &error_marks,
            net_site: None,
            locks: &locks,
            has_notes: false,
            has_spanned_links: false,
            cf_map: &cf_map,
            grid_pal: light,
            painter: &painter,
            live_preview: None,
            preview_rects: &[],
            preview_table_rect: None,
        };
        let cell_row1_shadowed =
            SheetApp::build_prepared_cell(&rc2, &mut app.caches.cf_inputs, rect, 1, 0, None);
        assert!(
            !matches!(
                cell_row1_shadowed.text,
                grid_render_cache::PreparedText::Pills(_)
            ),
            "M18: row 1 must stop rendering pills once higher-priority non-pill rule 0 shadows it"
        );
    }
}

#[cfg(test)]
#[test]
fn table_theme_preview_and_commit_pick_the_same_table_for_both_directions() {
    let env = crate::test_env::TestEnv::new("qccross-tables");
    let ctx = egui::Context::default();
    for (case, start, end) in [
        ("reverse", 3, 1),
        ("forward", 1, 3),
        ("one", 4, 3),
        ("blank", 1, 2),
    ] {
        let mut a = crate::SheetApp::new_with_context(&ctx, None);
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        for (first, n) in [(0, "Orders"), (3, "Income")] {
            let table = sheetcore::table::Table {
                name: n.into(),
                display: n.into(),
                range: (0, first, 4, first + 1),
                columns: vec!["Item".into(), "Amount".into()],
                header_row: true,
                totals_row: true,
                style_name: "TableStyleMedium2".into(),
                ..Default::default()
            };
            a.wb.sheets[0].tables.push(table);
            for r in 0..=4 {
                for c in 0..2 {
                    a.wb.sheets[0].set(
                        r,
                        first + c,
                        sheetcore::Cell {
                            value: if r == 0 {
                                sheetcore::Value::Text(
                                    if c == 0 { "Item" } else { "Amount" }.into(),
                                )
                            } else {
                                sheetcore::Value::Number(r as f64)
                            },
                            formula: None,
                        },
                    );
                }
            }
        }
        a.sel = (1, start);
        a.sel_end = (1, end);

        let area = compute_preview_table_rect(&ctx, a.wb.sheet(0), a.sel_rect(), a.sel);
        let before = a.undo.depth();
        let target = if start >= 3 { 1 } else { 0 };
        let r = a.wb.sheet(0).tables[target].range;
        a.apply_table_theme("TableThemeGreen");
        assert_eq!(a.undo.depth().0, before.0 + 1);
        let path = env.path(&format!("{case}.xlsx"));
        sheetcore::xlsx::save_atomic(&path, &a.wb).unwrap();
        let disk = sheetcore::xlsx::load(&path).unwrap();
        for w in [&a.wb, &disk] {
            let ts = &w.sheet(0).tables;
            assert_eq!(ts.len(), 2);
            assert_eq!(ts[target].style_name, "TableStyleMedium7");
            assert_eq!(ts[1 - target].style_name, "TableStyleMedium2");
        }
        assert_eq!(area, (r.0, r.1, r.2, r.3, true), "{case}");
        a.do_undo(false);
        assert!(
            a.wb.sheet(0)
                .tables
                .iter()
                .all(|t| t.style_name == "TableStyleMedium2")
        );
    }
}

#[cfg(test)]
mod m5p2c_q;
