//! WPS 风格顶栏（38px 文档标签整合标题栏）、轻量「文件」下拉菜单、
//! 锚定调色盘、以及底栏（工作表标签 + 可拖动分割条 + 横向滚动条 32px 单行合一）。

use eframe::egui::{self, Align2, Color32, FontId, Key, Rect, Sense, Stroke, Vec2};
use std::path::PathBuf;

use crate::ui_icons::{self, Icon};
#[allow(unused_imports)]
pub(crate) use crate::wps_menus::{
    active_live_style_preview, clear_live_style_preview,
    request_live_style_preview_expire_if_stale, set_live_style_preview, LiveStylePreview,
};
use crate::{tokens, ui_kit, CtxKind, CtxMenuState, SheetApp, TabSlot, SB};

/// WPS 标准 10 个主题基色（浅→深自动插值生成 6×10 矩阵）
const WPS_THEME_BASES: [[u8; 3]; 10] = [
    [255, 255, 255], // 白
    [0, 0, 0],       // 黑
    [231, 230, 230], // 浅灰
    [68, 84, 106],   // 深蓝灰
    [68, 114, 196],  // 主题蓝
    [237, 125, 49],  // 橙
    [165, 165, 165], // 灰
    [255, 192, 0],   // 金黄
    [91, 155, 213],  // 浅蓝
    [112, 173, 71],  // 绿
];

/// WPS 10 个标准色（底排固定）
const WPS_STANDARD_COLORS: [[u8; 3]; 10] = [
    [192, 0, 0],     // 深红
    [255, 0, 0],     // 红
    [255, 192, 0],   // 橙黄
    [255, 255, 0],   // 黄
    [146, 208, 80],  // 浅绿
    [0, 176, 80],    // 绿
    [0, 176, 240],   // 浅蓝
    [0, 112, 192],   // 蓝
    [0, 32, 96],     // 深蓝
    [112, 48, 160],  // 紫
];

fn lerp_rgb(a: [u8; 3], b: [u8; 3], t: f32) -> [u8; 3] {
    [
        (a[0] as f32 + (b[0] as f32 - a[0] as f32) * t).round() as u8,
        (a[1] as f32 + (b[1] as f32 - a[1] as f32) * t).round() as u8,
        (a[2] as f32 + (b[2] as f32 - a[2] as f32) * t).round() as u8,
    ]
}

/// 生成 WPS 6×10 主题色调色矩阵
pub(crate) fn wps_theme_matrix() -> [[[u8; 3]; 10]; 6] {
    let mut out = [[[0u8; 3]; 10]; 6];
    // 第 0 行：基色；1..=3：与白混色变浅；4..=5：与黑混色变深
    // 第 0 列（白）和第 1 列（黑）用经典灰度梯度
    let white_col = [[255, 255, 255], [242, 242, 242], [217, 217, 217], [191, 191, 191], [166, 166, 166], [128, 128, 128]];
    let black_col = [[0, 0, 0], [128, 128, 128], [89, 89, 89], [64, 64, 64], [38, 38, 38], [13, 13, 13]];
    for col in 0..10 {
        for row in 0..6 {
            out[row][col] = if col == 0 {
                white_col[row]
            } else if col == 1 {
                black_col[row]
            } else {
                let base = WPS_THEME_BASES[col];
                match row {
                    0 => base,
                    1 => lerp_rgb(base, [255, 255, 255], 0.80),
                    2 => lerp_rgb(base, [255, 255, 255], 0.60),
                    3 => lerp_rgb(base, [255, 255, 255], 0.40),
                    4 => lerp_rgb(base, [0, 0, 0], 0.25),
                    _ => lerp_rgb(base, [0, 0, 0], 0.50),
                }
            };
        }
    }
    out
}

/// 调色板中的“无填充”或“自动颜色”按钮。
pub(crate) fn palette_reset(ui: &mut egui::Ui, lbl: &str, selected: bool) -> egui::Response {
    let pal = crate::theme::palette();
    let (r, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width().min(216.0), 24.0), Sense::click());
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let hov_t = ui_kit::anim_hover(ui.ctx(), resp.id.with("pal_reset_hov"), resp.hovered());
    let bg = if resp.is_pointer_button_down_on() {
        pal.pressed
    } else {
        ui_kit::lerp_color(Color32::TRANSPARENT, pal.hover, hov_t)
    };
    if bg != Color32::TRANSPARENT {
        ui.painter().rect_filled(r, 4.0, bg);
    }
    let sw = Rect::from_min_size(egui::pos2(r.left() + 6.0, r.center().y - 7.0), Vec2::splat(14.0));
    let is_none = lbl.contains("无") || lbl.contains("No ");
    ui.painter().rect(
        sw,
        2.0,
        if is_none { pal.card_bg } else { pal.grid_bg },
        Stroke::new(1.0_f32, pal.card_border),
        egui::StrokeKind::Inside,
    );
    if is_none {
        ui.painter().line_segment(
            [sw.left_bottom(), sw.right_top()],
            Stroke::new(1.2_f32, pal.err_fg),
        );
    } else {
        ui.painter().rect_filled(sw.shrink(2.0), 1.0, pal.text);
    }
    ui.painter().text(
        egui::pos2(sw.right() + 8.0, r.center().y),
        Align2::LEFT_CENTER,
        lbl,
        FontId::proportional(12.0),
        pal.text,
    );
    if selected {
        ui.painter().rect_stroke(r, 4.0, Stroke::new(1.0_f32, pal.accent), egui::StrokeKind::Inside);
    }
    ui_kit::focus_ring(ui, &resp, r, 4.0);
    ui_kit::a11y_name(&resp, lbl, ui.is_enabled(), Some(selected));
    resp
}

/// Hover event emitted by [`paint_wps_color_palette_with_hover`] when the pointer rests
/// over either the reset ("No Fill" / "Automatic") row or a concrete color swatch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ColorPaletteHover {
    Reset,
    Color([u8; 3]),
}

/// 绘制可复用的 WPS 主题色、标准色与最近使用颜色。
pub(crate) fn paint_wps_color_palette(
    ui: &mut egui::Ui,
    selected: Option<[u8; 3]>,
    recent: &[[u8; 3]],
    none_label: Option<&str>,
    clear_clicked: &mut bool,
    picked: &mut Option<[u8; 3]>,
) {
    paint_wps_color_palette_with_hover(ui, selected, recent, none_label, clear_clicked, picked, None);
}

/// 绘制可复用的 WPS 主题色、标准色与最近使用颜色，并在悬停色块/重置项时回调通知调用方（用于实时预览）。
#[allow(clippy::too_many_arguments)]
pub(crate) fn paint_wps_color_palette_with_hover(
    ui: &mut egui::Ui,
    selected: Option<[u8; 3]>,
    recent: &[[u8; 3]],
    none_label: Option<&str>,
    clear_clicked: &mut bool,
    picked: &mut Option<[u8; 3]>,
    mut on_hover: Option<&mut dyn FnMut(ColorPaletteHover)>,
) {
    if let Some(label) = none_label {
        let selected_reset = (label.contains("无") || label.contains("No ")) && selected.is_none();
        let reset_resp = palette_reset(ui, label, selected_reset);
        if reset_resp.hovered() {
            if let Some(cb) = on_hover.as_deref_mut() {
                cb(ColorPaletteHover::Reset);
            }
        }
        if reset_resp.clicked() {
            *clear_clicked = true;
        }
        ui.add_space(4.0);
    }
    let pal = crate::theme::palette();
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.y = 3.0;
        ui.spacing_mut().interact_size.y = 17.0;
        let accessible = ui_kit::is_accesskit_active(ui.ctx());
        let mut color_row = |ui: &mut egui::Ui, colors: &[[u8; 3]]| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 3.0;
                for &rgb in colors.iter().take(10) {
                    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(18.0), Sense::click());
                    let color = Color32::from_rgb(rgb[0], rgb[1], rgb[2]);
                    let current = selected == Some(rgb);
                    if resp.hovered() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        if let Some(cb) = on_hover.as_deref_mut() {
                            cb(ColorPaletteHover::Color(rgb));
                        }
                    }
                    let border = if current || resp.has_focus() || resp.hovered() {
                        pal.accent
                    } else {
                        pal.card_border
                    };
                    let stroke_w = if resp.hovered() || current { 1.4_f32 } else { 1.0_f32 };
                    ui.painter().rect(
                        rect,
                        2.5,
                        color,
                        Stroke::new(stroke_w, border),
                        egui::StrokeKind::Inside,
                    );
                    if current {
                        let mark = if egui::Rgba::from(color).intensity() > 0.18 { Color32::BLACK } else { Color32::WHITE };
                        let mid = rect.center();
                        ui.painter().add(egui::Shape::line(vec![
                            mid + egui::vec2(-4.0, 0.0), mid + egui::vec2(-1.0, 3.0), mid + egui::vec2(4.0, -3.0),
                        ], Stroke::new(1.6_f32, mark)));
                    }
                    if resp.has_focus() {
                        ui.painter().rect_stroke(rect.expand(1.0), 3.0, Stroke::new(1.5_f32, pal.accent), egui::StrokeKind::Outside);
                    }
                    if resp.clicked() {
                        *picked = Some(rgb);
                    }
                    if resp.hovered() || accessible {
                        let label = format!("#{:02X}{:02X}{:02X}", rgb[0], rgb[1], rgb[2]);
                        ui_kit::a11y_name(&resp, &label, ui.is_enabled(), Some(current));
                        resp.on_hover_text(label);
                    }
                }
            });
        };
        ui.label(
            egui::RichText::new(crate::i18n::pick("主题颜色", "Theme Colors"))
                .size(ui_kit::T_SMALL)
                .color(pal.text_weak),
        );
        for (i, row) in wps_theme_matrix().iter().enumerate() {
            if i == 1 { ui.add_space(3.0); }
            color_row(ui, row);
        }
        ui.add_space(5.0);
        ui.label(
            egui::RichText::new(crate::i18n::pick("标准色", "Standard Colors"))
                .size(ui_kit::T_SMALL)
                .color(pal.text_weak),
        );
        color_row(ui, &WPS_STANDARD_COLORS);
        if !recent.is_empty() {
            ui.add_space(5.0);
            ui.label(
                egui::RichText::new(crate::i18n::pick("最近使用", "Recent Colors"))
                    .size(ui_kit::T_SMALL)
                    .color(pal.text_weak),
            );
            color_row(ui, recent);
        }
    });
}

/// Emit or expire a transient `LiveStylePreview` from a color-palette hover event.
pub(crate) fn sync_color_palette_live_preview(
    ctx: &egui::Context,
    for_font: bool,
    hovered: Option<ColorPaletteHover>,
) {
    if let Some(ev) = hovered {
        let pass = ctx.cumulative_pass_nr();
        let preview = match (for_font, ev) {
            (true, ColorPaletteHover::Reset) => LiveStylePreview::for_font_color([0, 0, 0], pass),
            (true, ColorPaletteHover::Color(rgb)) => LiveStylePreview::for_font_color(rgb, pass),
            (false, ColorPaletteHover::Reset) => LiveStylePreview::for_clear_fill(pass),
            (false, ColorPaletteHover::Color(rgb)) => LiveStylePreview::for_fill(rgb, pass),
        };
        set_live_style_preview(ctx, preview);
    } else {
        request_live_style_preview_expire_if_stale(ctx);
    }
}

fn titlebar_mica_active_id() -> egui::Id {
    egui::Id::new("cellan_titlebar_mica_active")
}

/// Record whether Win11 Mica translucency is active for the title bar in `ctx` temp data
/// (zero `SheetApp` fields).
pub(crate) fn set_title_bar_mica_active(ctx: &egui::Context, active: bool) {
    ctx.data_mut(|d| d.insert_temp(titlebar_mica_active_id(), active));
}

/// Query the explicit per-context Mica active override if `frame_pipeline` has synced it.
pub(crate) fn title_bar_mica_active_opt(ctx: &egui::Context) -> Option<bool> {
    ctx.data(|d| d.get_temp::<bool>(titlebar_mica_active_id()))
}

/// Query whether Win11 Mica translucency is currently active for the title bar.
pub(crate) fn is_title_bar_mica_active(ctx: &egui::Context) -> bool {
    title_bar_mica_active_opt(ctx).unwrap_or(false)
}

/// Compute the title bar fill color for the current palette and Mica state.
///
/// - When `mica_active == false` OR `pal.theme.resolve() == AppTheme::HighContrast`, returns
///   the exact opaque `pal.title_bg` (preserving full opaque fallback & HighContrast invariance).
/// - When `mica_active == true` on Light / EyeCare / Dark, returns a translucent tinted surface
///   that lets the Win11 DWM Mica backdrop shine through while keeping tab/caption contrast crisp.
pub(crate) fn title_bar_bg_for_mica(pal: crate::theme::ThemePalette, mica_active: bool) -> Color32 {
    pal.title_bg_mica(mica_active)
}

/// Compute the title bar button hover fill, adapting cleanly for Mica translucency while
/// remaining opaque when Mica is inactive or in HighContrast mode.
pub(crate) fn title_bar_hover_for_mica(pal: crate::theme::ThemePalette, mica_active: bool) -> Color32 {
    let resolved = pal.theme.resolve();
    let opaque = match resolved {
        crate::theme::AppTheme::Light | crate::theme::AppTheme::System => {
            Color32::from_rgb(208, 216, 228)
        }
        crate::theme::AppTheme::EyeCare => Color32::from_rgb(190, 211, 193),
        crate::theme::AppTheme::Dark => Color32::from_rgb(31, 36, 46),
        crate::theme::AppTheme::HighContrast => pal.hover_on_page,
    };
    if !mica_active || resolved == crate::theme::AppTheme::HighContrast {
        return opaque;
    }
    let [r, g, b, _] = opaque.to_srgba_unmultiplied();
    let alpha = match resolved {
        crate::theme::AppTheme::Dark => 168,
        _ => 172,
    };
    Color32::from_rgba_unmultiplied(r, g, b, alpha)
}

fn check_outside_dismiss(ctx: &egui::Context, pass_id: egui::Id, rects: &[Rect]) -> bool {
    ui_kit::should_dismiss_popup(ctx, pass_id, rects)
}

fn clear_popup_pass(ctx: &egui::Context, pass_id: egui::Id) {
    ui_kit::clear_popup_dismiss_pass(ctx, pass_id);
}

enum FileMenuAction {
    NewBlank,
    NewWindow,
    Open,
    OpenPath(PathBuf),
    SetRecentPin(PathBuf, bool),
    RemoveRecent(PathBuf),
    PruneRecent,
    Save,
    SaveAs,
    SaveCopy,
    BackupCenter,
    BackupNow,
    PrintPreview,
    ExportPdf,
    ExportCleanCopy,
    AuditLog,
    Encrypt,
    Protect,
    Share,
    BackstageInfo,
    GoHome,
    CloseDoc,
    Options,
    CheckUpdate,
    DefaultApp,
    Exit,
}

fn menu_sep_line(ui: &mut egui::Ui) {
    let pal = crate::theme::palette();
    let (r, _) = ui.allocate_exact_size(Vec2::new(ui.available_width().max(16.0), 7.0), Sense::hover());
    ui.painter().line_segment(
        [egui::pos2(r.left() + 6.0, r.center().y), egui::pos2(r.right() - 6.0, r.center().y)],
        Stroke::new(1.0_f32, pal.card_border),
    );
}

fn scrollable_file_menu(ui: &mut egui::Ui, width: f32, max_height: f32, content: impl FnOnce(&mut egui::Ui)) {
    let frame = ui_kit::popup_frame(ui.style());
    let margin = frame.total_margin().sum();
    frame.show(ui, |ui| {
        ui.set_width(width - margin.x);
        egui::ScrollArea::vertical()
            .max_height((max_height - margin.y).max(28.0))
            .auto_shrink([false, true])
            .show(ui, content);
    });
}

const DOC_TAB_MIN: f32 = 84.0;
const DOC_TAB_GAP: f32 = 4.0;
const DOC_ACTION_SLOT: f32 = 28.0;
const TAB_SPRING_OMEGA: f32 = 26.0;
const TAB_SPRING_ZETA: f32 = 0.86;

#[derive(Clone, Copy, Default)]
struct TabSpring {
    x: f32,
    v: f32,
}

#[derive(Clone, Default)]
struct DocTabAnimState {
    dragged_uid: Option<u64>,
    elevated_uid: Option<u64>,
    grab_offset_x: f32,
    drag_x: f32,
    origin_idx: usize,
    springs: std::collections::HashMap<u64, TabSpring>,
}

#[derive(Clone, Default)]
struct SheetTabAnimState {
    doc_uid: u64,
    dragged_sheet_id: Option<u64>,
    grab_offset_x: f32,
    pill_x: f32,
    offsets: std::collections::HashMap<u64, TabSpring>,
    pending_settle_x: std::collections::HashMap<u64, f32>,
}

struct SheetTabDrag {
    doc_uid: u64,
    sheet_id: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SheetTabDropAction {
    Move { from: usize, to: usize },
    Copy { from: usize, target: usize },
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct SheetTabDropTarget {
    action: SheetTabDropAction,
    /// 可见落点插入边界在内容坐标系（相对 `scroll_rect.left() - tab_scroll`）中的 X 坐标。
    indicator_local_x: f32,
    /// 仅移动模式下用于驱动兄弟标签弹簧让位的悬停可见标签序号。
    hover_vis: Option<usize>,
}

fn compute_sheet_tab_drop_impl(
    len: usize,
    span: impl Fn(usize) -> (usize, f32, f32),
    wb_sheet_len: usize,
    from_vis: usize,
    local_x: f32,
    ctrl_copy: bool,
) -> Option<SheetTabDropTarget> {
    if len == 0 || from_vis >= len {
        return None;
    }
    let (from, _, _) = span(from_vis);
    if ctrl_copy {
        // 按每个可见标签的水平中点划分 `0..=len` 个插入缝隙，对齐 WPS/Excel Ctrl+拖拽复制落点语义
        let mut lo = 0usize;
        let mut hi = len;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let (_, start, width) = span(mid);
            if start + width * 0.5 < local_x {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let insert_vis = lo;
        let (target, indicator_local_x) = if insert_vis < len {
            let (idx, start, _) = span(insert_vis);
            (idx, start)
        } else {
            let (_, last_start, last_w) = span(len - 1);
            (wb_sheet_len, last_start + last_w)
        };
        return Some(SheetTabDropTarget {
            action: SheetTabDropAction::Copy { from, target },
            indicator_local_x,
            hover_vis: None,
        });
    }

    for vis_i in 0..len {
        let (to, start, width) = span(vis_i);
        if local_x >= start && local_x <= start + width {
            if vis_i == from_vis {
                return None;
            }
            let indicator_local_x = if from < to {
                start + width - 1.0
            } else {
                start + 1.0
            };
            return Some(SheetTabDropTarget {
                action: SheetTabDropAction::Move { from, to },
                indicator_local_x,
                hover_vis: Some(vis_i),
            });
        }
    }
    let (last_idx, last_start, last_w) = span(len - 1);
    if local_x > last_start + last_w && from_vis + 1 < len {
        return Some(SheetTabDropTarget {
            action: SheetTabDropAction::Move {
                from,
                to: last_idx,
            },
            indicator_local_x: last_start + last_w - 1.0,
            hover_vis: Some(len - 1),
        });
    }
    let (first_idx, first_start, _) = span(0);
    if local_x < first_start && from_vis > 0 {
        return Some(SheetTabDropTarget {
            action: SheetTabDropAction::Move {
                from,
                to: first_idx,
            },
            indicator_local_x: first_start + 1.0,
            hover_vis: Some(0),
        });
    }
    None
}

fn compute_sheet_tab_drop(
    tabs: &[SheetTabLayout],
    wb_sheet_len: usize,
    from_vis: usize,
    local_x: f32,
    ctrl_copy: bool,
) -> Option<SheetTabDropTarget> {
    compute_sheet_tab_drop_impl(
        tabs.len(),
        |i| (tabs[i].index, tabs[i].start, tabs[i].width()),
        wb_sheet_len,
        from_vis,
        local_x,
        ctrl_copy,
    )
}

struct SheetTabLayout {
    index: usize,
    label: std::sync::Arc<egui::Galley>,
    start: f32,
    extra: f32,
}

impl SheetTabLayout {
    fn width(&self) -> f32 {
        self.label.size().x + tokens::size::SHEET_TAB_PAD + self.extra
    }
}

#[derive(Clone, Default)]
struct SheetTabScrollState {
    doc_uid: u64,
    /// 平滑滚动目标偏移（`None` 表示静止）。
    target: Option<f32>,
    /// 上一帧末尾生效的 `tab_scroll`；用于感知外部写入（切表、测试设值、键盘焦点滚动）并立即清空过期目标。
    last_scroll: f32,
    /// 连续同向物理刻度滚轮的时间戳、方向与连击计数，用于长表快速拨轮时的温和动量提速。
    last_line_wheel_time: f64,
    line_wheel_dir: i8,
    line_wheel_streak: u8,
    /// `<` / `>` 翻页按钮长按连续滚动状态（`|<` / `>|` 单击直达端点，不参与长按）：(按钮序号 0=左/1=右, 按下时间, 是否已进入连续滚动)。
    nav_hold: Option<(usize, f64, bool)>,
}

/// 将底栏区域（工作表标签栏 / 横向滚动条）上的滚轮增量转换为横向偏移增量：
/// - 横向滚轮或 Shift+滚轮优先使用 `-d.x`；
/// - 常规纵向滚轮向下（`d.y < 0`）向右滚动（正增量），向上（`d.y > 0`）向左滚动（负增量），与 WPS 横向滚动条一致。
fn bottom_bar_wheel_scroll_delta(d: Vec2) -> Option<f32> {
    if d.x.abs() <= 0.1 && d.y.abs() <= 0.1 {
        return None;
    }
    Some(if d.x.abs() > d.y.abs() {
        -d.x
    } else {
        -d.y * 1.8
    })
}

/// 解析工作表标签栏上的滚轮输入为 `(横向偏移增量, 是否走平滑缓动, 是否物理刻度滚轮)`：
/// - 物理刻度滚轮（`MouseWheelUnit::Line`，含纵向、横向拨轮与 `Shift+滚轮`）：按系统滚轮行数换算单格步进（默认 3 行约 `120px`），走平滑缓动并支持连拨动量提速；
/// - 翻页滚轮（`MouseWheelUnit::Page`）：按标签可视区 85% 平滑翻页；
/// - 精密触控板细粒度像素手势（`MouseWheelUnit::Point` 且单事件幅度 `< 12px`）：`1:1` 零延迟直跟手指；
/// - 离散大步 `Point` 事件（幅度 `>= 12px`）：按横向/`Shift` `-x` 或纵向 `-y * 1.8` 走平滑缓动。
fn sheet_tab_wheel_step(
    events: &[egui::Event],
    raw_scroll_delta: Vec2,
    global_ctrl: bool,
    wheel_scroll_lines: u32,
    viewport_w: f32,
) -> Option<(f32, bool, bool)> {
    if global_ctrl {
        return None;
    }
    let line_px = if wheel_scroll_lines == u32::MAX {
        (viewport_w * 0.75).clamp(160.0, 480.0)
    } else {
        ((wheel_scroll_lines.clamp(1, 10) as f32) / 3.0).clamp(0.6, 2.0) * 120.0
    };
    let mut sum_delta = 0.0_f32;
    let mut saw_wheel_event = false;
    let mut any_discrete = false;
    let mut any_line = false;
    for ev in events {
        let egui::Event::MouseWheel { unit, delta, modifiers } = ev else {
            continue;
        };
        if modifiers.command || modifiers.ctrl || modifiers.mac_cmd {
            return None;
        }
        saw_wheel_event = true;
        let shifted = if modifiers.shift {
            Vec2::new(delta.x + delta.y, 0.0)
        } else {
            *delta
        };
        let (step, discrete, is_line) = match unit {
            egui::MouseWheelUnit::Line => {
                let axis = if shifted.x.abs() > shifted.y.abs() { shifted.x } else { shifted.y };
                (-axis * line_px, true, true)
            }
            egui::MouseWheelUnit::Page => {
                let axis = if shifted.x.abs() > shifted.y.abs() { shifted.x } else { shifted.y };
                (-axis * (viewport_w * 0.85).max(160.0), true, true)
            }
            egui::MouseWheelUnit::Point => {
                let mag = shifted.x.abs().max(shifted.y.abs());
                if mag < 12.0 {
                    let axis = if shifted.x.abs() > shifted.y.abs() { shifted.x } else { shifted.y };
                    (-axis, false, false)
                } else if shifted.x.abs() > shifted.y.abs() {
                    (-shifted.x, true, false)
                } else {
                    (-shifted.y * 1.8, true, false)
                }
            }
        };
        sum_delta += step;
        any_discrete |= discrete;
        any_line |= is_line;
    }
    if saw_wheel_event {
        return (sum_delta.abs() > 0.05).then_some((sum_delta, any_discrete, any_line));
    }
    bottom_bar_wheel_scroll_delta(raw_scroll_delta).map(|d| (d, d.abs() >= 12.0, false))
}

/// 将单次标签栏滚轮输入写入目标偏移（支持连续拨轮提速、反向即时折返与精密触控板 1:1 直跟）。
#[allow(clippy::too_many_arguments)]
fn apply_tab_scroll_impulse(
    current: &mut f32,
    state: &mut SheetTabScrollState,
    raw_delta: f32,
    discrete: bool,
    is_line_wheel: bool,
    smooth_enabled: bool,
    now: f64,
    max_scroll: f32,
) -> bool {
    let limit = max_scroll.max(0.0);
    *current = current.clamp(0.0, limit);
    if raw_delta.abs() <= 0.05 || limit <= 0.0 {
        return false;
    }
    if !discrete || !smooth_enabled {
        state.target = None;
        state.line_wheel_streak = 0;
        let next = (*current + raw_delta).clamp(0.0, limit);
        if (next - *current).abs() > 0.01 {
            *current = next;
            return true;
        }
        return false;
    }
    let mut delta = raw_delta;
    if is_line_wheel && now > 0.0 {
        let dir = if raw_delta > 0.0 { 1i8 } else { -1i8 };
        let gap = now - state.last_line_wheel_time;
        // 仅对标准机械刻度连拨（单次幅度 >= 60px 且间隔 25..=160ms）温和提速，
        // 防止高分辨率无极滚轮（8..16ms 连续小增量）误触发加速过冲。
        if state.line_wheel_dir == dir && raw_delta.abs() >= 60.0 && gap >= 0.025 && gap <= 0.16 {
            state.line_wheel_streak = state.line_wheel_streak.saturating_add(1).min(4);
        } else if state.line_wheel_dir != dir || gap > 0.16 {
            state.line_wheel_streak = 0;
        }
        state.line_wheel_dir = dir;
        state.last_line_wheel_time = now;
        delta *= 1.0 + 0.2 * state.line_wheel_streak as f32;
    } else {
        state.line_wheel_streak = 0;
    }
    // 反向滚轮立即从当前视觉位置折返，不与残留前向惯性对抗
    let base = match state.target {
        Some(t) if (t - *current) * delta >= 0.0 => t.clamp(0.0, limit),
        _ => *current,
    };
    let next_target = (base + delta).clamp(0.0, limit);
    if (next_target - *current).abs() <= 0.35 {
        state.target = None;
        return false;
    }
    state.target = Some(next_target);
    true
}

/// 帧率无关的指数缓动单步推进（与主网格 `advance_smooth_scroll` 同一数学口径，零过冲、边界立即收敛）。
fn advance_tab_smooth_scroll(
    current: &mut f32,
    target: &mut Option<f32>,
    max_scroll: f32,
    dt: f32,
) -> bool {
    let limit = max_scroll.max(0.0);
    *current = current.clamp(0.0, limit);
    let Some(raw_dest) = *target else {
        return false;
    };
    let dest = raw_dest.clamp(0.0, limit);
    if !dt.is_finite() || dt <= 0.0 {
        return (dest - *current).abs() > 0.35;
    }
    let alpha = 1.0 - (-16.0 * dt.clamp(0.001, 0.05)).exp();
    let next = *current + (dest - *current) * alpha;
    if (dest - *current).abs() <= 0.35 || next == *current {
        *current = dest;
        *target = None;
        false
    } else {
        *current = next;
        *target = Some(dest);
        true
    }
}

/// Use one description in the tab, overflow list and accessibility tree.
fn document_state(saving: bool, editing: bool, dirty: bool) -> Option<&'static str> {
    if saving {
        Some(crate::i18n::pick("保存中", "Saving"))
    } else if editing {
        Some(crate::i18n::pick("编辑中", "Editing"))
    } else if dirty {
        Some(crate::i18n::pick("未保存", "Unsaved"))
    } else {
        None
    }
}

fn document_description(title: &str, state: Option<&str>) -> String {
    match state {
        Some(label) => format!("{title} · {label}"),
        None => title.to_owned(),
    }
}

/// Reserve the new-document button and, when needed, the document switcher.
/// Keep the active tab in the visible run even when it is the last of many.
fn document_tab_layout(count: usize, active: usize, available: f32) -> (std::ops::Range<usize>, f32) {
    let mut budget = (available - DOC_ACTION_SLOT).max(0.0);
    if count as f32 * (DOC_TAB_MIN + DOC_TAB_GAP) > budget {
        budget = (budget - DOC_ACTION_SLOT).max(0.0);
    }
    let slots = count.min((budget / (DOC_TAB_MIN + DOC_TAB_GAP)) as usize);
    if slots == 0 {
        return (0..0, DOC_TAB_MIN);
    }
    let end = (active.saturating_add(1)).clamp(slots, count);
    let max_width = if count <= 2 { 210.0 } else { 180.0 };
    (end - slots..end, (budget / slots as f32 - DOC_TAB_GAP).clamp(DOC_TAB_MIN, max_width))
}

#[cfg(test)]
#[test]
fn document_state_distinguishes_saving_editing_and_unsaved() {
    let _env = crate::test_env::TestEnv::new("document-tab-state");
    crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
    assert_eq!(document_state(true, true, true), Some("保存中"));
    assert_eq!(document_state(false, true, true), Some("编辑中"));
    assert_eq!(document_state(false, false, true), Some("未保存"));
    assert_eq!(document_description("账簿", document_state(false, false, false)), "账簿");
    assert_eq!(document_description("账簿", document_state(true, false, false)), "账簿 · 保存中");
}

#[cfg(test)]
#[test]
fn document_tabs_keep_active_workbook_and_actions_in_bounds() {
    for count in 1..=16 {
        for active in 0..count {
            for available in [90.0, 160.0, 260.0, 430.0, 960.0] {
                let (visible, width) = document_tab_layout(count, active, available);
                assert!(visible.is_empty() || visible.contains(&active));
                let actions = if visible.len() < count { 2.0 } else { 1.0 };
                let used = visible.len() as f32 * (width + DOC_TAB_GAP) + actions * DOC_ACTION_SLOT;
                assert!(used <= available + 0.01);
                if count as f32 * (DOC_TAB_MIN + DOC_TAB_GAP) + DOC_ACTION_SLOT <= available {
                    assert_eq!(visible, 0..count);
                }
            }
        }
    }
}

#[cfg(test)]
mod sheet_tab_tests {
    use super::*;

    fn frame(ctx: &egui::Context, app: &mut SheetApp, events: Vec<egui::Event>) -> egui::FullOutput {
        ctx.run(egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(760.0, 420.0))),
            events, ..Default::default()
        }, |ctx| app.draw_wps_bottom_bar(ctx))
    }

    fn button_event(pos: egui::Pos2, pressed: bool) -> Vec<egui::Event> {
        vec![egui::Event::PointerMoved(pos), egui::Event::PointerButton {
            pos, pressed, button: egui::PointerButton::Primary, modifiers: egui::Modifiers::NONE,
        }]
    }

    #[test]
    fn title_search_opens_from_its_icon_and_keyboard_without_stealing_tab_focus() {
        let _env = crate::test_env::TestEnv::new("title-command-search");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        let draw = |app: &mut SheetApp, events| {
            let _ = ctx.run(egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1024.0, 690.0))),
                events, ..Default::default()
            }, |ctx| app.draw_wps_title_bar(ctx));
        };
        draw(&mut app, vec![]);
        let id = egui::Id::new("title_command_search");
        let rect = ctx.read_response(id).unwrap().rect;
        for pos in [rect.left_center() + Vec2::new(15.0, 0.0), rect.right_center() - Vec2::new(9.0, 0.0)] {
            draw(&mut app, button_event(pos, true));
            draw(&mut app, button_event(pos, false));
            assert!(app.chrome.palette_open);
            app.chrome.palette_open = false;
        }
        ctx.memory_mut(|m| m.request_focus(id));
        draw(&mut app, vec![]);
        assert!(!app.chrome.palette_open);
        draw(&mut app, vec![egui::Event::Key {
            key: Key::Enter, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE,
        }]);
        assert!(app.chrome.palette_open);
    }

    fn text_rect(out: &egui::FullOutput, label: &str) -> Option<(Rect, Rect, bool)> {
        out.shapes.iter().find_map(|clipped| match &clipped.shape {
            egui::Shape::Text(t) if t.galley.job.text == label => {
                Some((Rect::from_min_size(t.pos, t.galley.size()), clipped.clip_rect, t.galley.elided))
            }
            _ => None,
        })
    }

    #[test]
    fn sheet_tab_strip_reveals_active_sheet_and_keeps_overflow_controls_reachable() {
        let _env = crate::test_env::TestEnv::new("sheet-tab-strip");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.new_document();
        let first = frame(&ctx, &mut app, Vec::new());
        let name = &app.wb.sheets[0].name;
        let (first_text, _, _) = text_rect(&first, name).unwrap();
        let plus = ctx.read_response(egui::Id::new("newsheet")).unwrap().rect;
        assert!((0.0..=20.0).contains(&(plus.left() - first_text.right())));
        let list_initial = ctx.read_response(egui::Id::new("sheet_list_button")).expect("sheet list button must stay visible even without overflow");
        assert!(ctx.read_response(egui::Id::new(("tabscroll", 0usize))).is_some());
        assert!(ctx.read_response(egui::Id::new(("tabscroll", 1usize))).is_some());
        assert!(list_initial.rect.right() <= first_text.left(), "left nav/list controls must sit cleanly to the left of the first sheet tab");

        for i in 1..12 {
            app.wb.sheets.push(sheetcore::Sheet::new(&format!("长表名用于核对不同地区每月收入与支出明细归档工作表{i}")));
        }
        app.wb.sheets[10].hidden = true;
        app.switch_sheet_relative(-1);
        assert_eq!(app.sheet_idx, 11);
        let last = frame(&ctx, &mut app, Vec::new());
        let (text, clip, elided) = text_rect(&last, &app.wb.sheets[11].name).unwrap();
        assert!(elided && clip.contains_rect(text));
        assert!(app.doc.view.tab_scroll > 0.0);
        assert!(text_rect(&last, &app.wb.sheets[10].name).is_none());
        let list = ctx.read_response(egui::Id::new("sheet_list_button")).unwrap().rect;
        let left = ctx.read_response(egui::Id::new(("tabscroll", 0usize))).unwrap().rect.center();
        let old_offset = app.doc.view.tab_scroll;
        frame(&ctx, &mut app, button_event(left, true));
        frame(&ctx, &mut app, button_event(left, false));
        frame(&ctx, &mut app, Vec::new());
        assert!(app.doc.view.tab_scroll < old_offset, "manual browsing must survive the next frame");
        assert_eq!(app.sheet_idx, 11);
        frame(&ctx, &mut app, button_event(list.center(), true));
        frame(&ctx, &mut app, button_event(list.center(), false));
        assert!(app.dialogs.cell_sheet.sheet_list_open);
        app.dialogs.cell_sheet.sheet_list_open = false;
        app.switch_sheet_relative(1);
        let home = frame(&ctx, &mut app, Vec::new());
        let (text, clip, _) = text_rect(&home, &app.wb.sheets[0].name).unwrap();
        assert!(clip.contains_rect(text));
        assert_eq!(app.doc.view.tab_scroll, 0.0);
        let count = app.wb.sheets.len();
        let plus = ctx.read_response(egui::Id::new("newsheet")).unwrap().rect.center();
        frame(&ctx, &mut app, button_event(plus, true));
        frame(&ctx, &mut app, button_event(plus, false));
        assert_eq!(app.wb.sheets.len(), count + 1);
    }

    #[test]
    fn sheet_tab_left_controls_stay_visible_when_dragging_splitter_and_hsb() {
        let env = crate::test_env::TestEnv::new("sheet-tab-left-controls-pinned");
        env.sc("SC_AUTO_SHARE", "0");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.new_document();
        app.wb.sheets = ["按客户", "按供应商", "销售价格指导", "自营柜", "客户清单", "Sheet1"]
            .map(sheetcore::Sheet::new)
            .into();
        app.wb.sheets[2].tab_color = Some([0xE6, 0xA8, 0x00]);
        let mut kframe = eframe::Frame::_new_kittest();
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1280.0, 720.0));
        let mut run = |app: &mut SheetApp, events: Vec<egui::Event>| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| eframe::App::update(app, ctx, &mut kframe),
            )
        };
        let assert_left_controls_pinned = |out: &egui::FullOutput, expected: &(Rect, Rect, Rect), label: &str| {
            let first = ctx.read_response(egui::Id::new(("tabscroll", 2usize))).expect("first nav button missing").rect;
            let last = ctx.read_response(egui::Id::new(("tabscroll", 3usize))).expect("last nav button missing").rect;
            assert!(
                first.right() <= expected.0.left() && expected.1.right() <= last.left() && last.right() <= expected.2.left(),
                "控件须按 |< < > >| ... 排列且互不重叠 ({label})"
            );
            let l = ctx.read_response(egui::Id::new(("tabscroll", 0usize))).expect("left nav button missing").rect;
            let r = ctx.read_response(egui::Id::new(("tabscroll", 1usize))).expect("right nav button missing").rect;
            let list = ctx.read_response(egui::Id::new("sheet_list_button")).expect("sheet list button missing").rect;
            assert_eq!((l, r, list), *expected, "左侧 < > ... 控件位置不得消失或跳动 ({label})");
            let (first_tab, _, _) = text_rect(out, "按客户").expect("first sheet tab visible");
            assert!(
                first_tab.left() >= list.right(),
                "首张工作表标签不得覆盖左侧 < > ... 控件 ({label}): tab={first_tab:?}, list={list:?}"
            );
        };

        let init = run(&mut app, vec![]);
        let expected = (
            ctx.read_response(egui::Id::new(("tabscroll", 0usize))).unwrap().rect,
            ctx.read_response(egui::Id::new(("tabscroll", 1usize))).unwrap().rect,
            ctx.read_response(egui::Id::new("sheet_list_button")).unwrap().rect,
        );
        let first_tab_x0 = text_rect(&init, "按客户").unwrap().0.left();
        assert_left_controls_pinned(&init, &expected, "initial wide non-overflow");

        // 1) 拖动中间分割条向左压缩至最小宽度（触发溢出）再向右拉宽（退出溢出）：左侧 < > ... 全程常驻且零跳变
        let splitter = ctx.read_response(egui::Id::new("sheet_tab_splitter")).unwrap().rect.center();
        run(&mut app, button_event(splitter, true));
        let _ = run(&mut app, vec![egui::Event::PointerMoved(egui::pos2(190.0, splitter.y))]);
        assert!(app.app.sheet_tab_split_ratio <= 0.21, "拖向左端应更新分割比");
        let narrow = run(&mut app, vec![]);
        assert_left_controls_pinned(&narrow, &expected, "splitter dragged far left (overflow)");
        let plus_narrow = ctx.read_response(egui::Id::new("newsheet")).unwrap().rect;
        let (_, clip_narrow, _) = text_rect(&narrow, "按客户").unwrap();
        assert!(
            clip_narrow.right() <= plus_narrow.left() + 0.5,
            "窄分割位下标签滚动区不得侵入 + 按钮: clip={clip_narrow:?}, plus={plus_narrow:?}"
        );

        let _ = run(&mut app, vec![egui::Event::PointerMoved(egui::pos2(1040.0, splitter.y))]);
        assert!(app.app.sheet_tab_split_ratio >= 0.79, "拖向右端应更新分割比");
        let wide = run(&mut app, button_event(egui::pos2(1040.0, splitter.y), false));
        let settled = run(&mut app, vec![]);
        assert_left_controls_pinned(&wide, &expected, "splitter dragged far right (no overflow)");
        assert_left_controls_pinned(&settled, &expected, "splitter released far right");
        assert!(
            (text_rect(&settled, "按客户").unwrap().0.left() - first_tab_x0).abs() < 0.5,
            "跨越溢出阈值拖动分割条时首张工作表不得左右跳动"
        );

        // 2) 非溢出状态下点击 ... 仍可正常打开工作表列表弹窗
        run(&mut app, button_event(expected.2.center(), true));
        run(&mut app, button_event(expected.2.center(), false));
        assert!(app.dialogs.cell_sheet.sheet_list_open, "非溢出状态下 ... 工作表列表按钮仍应可点击");
        app.dialogs.cell_sheet.sheet_list_open = false;
        run(&mut app, vec![]);

        // 3) 拖动并滚轮滑动右侧横向滚动条：左侧 < > ... 始终常驻不变
        let hsb = ctx.read_response(egui::Id::new(("scrollbar", "hsb"))).unwrap().rect;
        run(&mut app, button_event(hsb.center(), true));
        let after_drag = run(&mut app, vec![egui::Event::PointerMoved(egui::pos2(hsb.right() - 18.0, hsb.center().y))]);
        run(&mut app, button_event(egui::pos2(hsb.right() - 18.0, hsb.center().y), false));
        assert!(app.doc.view.scroll.x > 0.0, "拖动右侧横向滚动条应推动网格横向滚动");
        assert_left_controls_pinned(&after_drag, &expected, "after dragging right horizontal scrollbar");

        let after_wheel = run(
            &mut app,
            vec![
                egui::Event::PointerMoved(hsb.center()),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: Vec2::new(0.0, -80.0),
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        assert_left_controls_pinned(&after_wheel, &expected, "after wheel scrolling right horizontal scrollbar");
    }

    #[test]
    fn sheet_tab_wheel_scrolls_overflowing_tabs_without_grid_bleed_or_double_scroll() {
        let env = crate::test_env::TestEnv::new("sheet-tab-wheel-scroll");
        env.sc("SC_AUTO_SHARE", "0");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.app.prefs.smooth_scroll = false;
        app.new_document();
        let mut kframe = eframe::Frame::_new_kittest();
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1280.0, 720.0));
        let mut run = |app: &mut SheetApp, events: Vec<egui::Event>, modifiers: egui::Modifiers| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    modifiers,
                    ..Default::default()
                },
                |ctx| eframe::App::update(app, ctx, &mut kframe),
            )
        };
        let wheel = |pos: egui::Pos2, delta: Vec2, modifiers: egui::Modifiers| {
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta,
                    modifiers,
                },
            ]
        };

        // 1) 未溢出时，在工作表标签上滚轮不应改变 tab_scroll 或推动网格滚动
        let init = run(&mut app, vec![], egui::Modifiers::NONE);
        let (first_tab, _, _) = text_rect(&init, &app.wb.sheets[0].name).expect("Sheet1 tab visible");
        run(&mut app, wheel(first_tab.center(), Vec2::new(0.0, -80.0), egui::Modifiers::NONE), egui::Modifiers::NONE);
        assert_eq!(app.doc.view.tab_scroll, 0.0);
        assert_eq!(app.doc.view.scroll, Vec2::ZERO);

        // 2) 创建大量工作表（含自定义标签底色，确保额外色块宽度计入滚动上限）
        app.wb.sheets[0].name = "总表00".into();
        for i in 1..=18 {
            let mut sh = sheetcore::Sheet::new(&format!("财务明细工作表{i:02}"));
            if i % 3 == 0 {
                sh.tab_color = Some([0x21, 0x73, 0x46]);
            }
            app.wb.sheets.push(sh);
        }
        let before = run(&mut app, vec![], egui::Modifiers::NONE);
        let (tab0_rect, tab0_clip, _) = text_rect(&before, "总表00").expect("first tab visible");
        assert!(tab0_clip.contains_rect(tab0_rect));
        assert_eq!(app.doc.view.tab_scroll, 0.0);
        assert_eq!(app.sheet_idx, 0);

        // 3) 鼠标悬停在工作表标签上向下滚轮：当帧向右滚动标签条，不切换活动表，不滚动网格
        let tab_hover = tab0_rect.center();
        let after_down = run(&mut app, wheel(tab_hover, Vec2::new(0.0, -80.0), egui::Modifiers::NONE), egui::Modifiers::NONE);
        let expected_after_down = 80.0 * 1.8;
        assert!(
            (app.doc.view.tab_scroll - expected_after_down).abs() < 0.5,
            "向下滚轮应按横向滚动条同等步进右移标签条: got={}, expected={expected_after_down}",
            app.doc.view.tab_scroll
        );
        assert_eq!(app.sheet_idx, 0, "滚轮浏览标签不应切换当前活动表");
        assert_eq!(app.doc.view.scroll, Vec2::ZERO, "标签栏滚轮不得穿透滚动表格网格");
        let (tab0_after, _, _) = text_rect(&after_down, "总表00").expect("tab0 still laid out");
        assert!(
            tab0_after.left() < tab0_rect.left() - 100.0,
            "当帧绘制的标签位置必须同步左移: before={}, after={}",
            tab0_rect.left(),
            tab0_after.left()
        );

        // 下一空闲帧保留手动滚动位置，不回弹也不漂移
        let pinned = app.doc.view.tab_scroll;
        run(&mut app, vec![], egui::Modifiers::NONE);
        assert_eq!(app.doc.view.tab_scroll, pinned, "手动滚轮浏览结果应在后续帧保留");

        // 4) 悬停在左侧翻页箭头区域滚轮同样生效
        let nav_pos = ctx.read_response(egui::Id::new(("tabscroll", 0usize))).unwrap().rect.center();
        run(&mut app, wheel(nav_pos, Vec2::new(0.0, -40.0), egui::Modifiers::NONE), egui::Modifiers::NONE);
        assert!(
            app.doc.view.tab_scroll > pinned + 50.0,
            "悬停在左右翻页区滚轮也应推动标签条滚动: before={pinned}, after={}",
            app.doc.view.tab_scroll
        );

        // 5) Shift+滚轮 / 横向滚轮只应用单倍步进，不得被 ScrollArea 双重叠加或在后续帧继续漂移
        let before_shift = app.doc.view.tab_scroll;
        run(&mut app, wheel(tab_hover, Vec2::new(0.0, -60.0), egui::Modifiers::SHIFT), egui::Modifiers::SHIFT);
        let after_shift = app.doc.view.tab_scroll;
        assert!(
            ((after_shift - before_shift) - 60.0).abs() < 0.5,
            "Shift+滚轮应仅移动单倍增量 60.0，避免双倍滚动: delta={}",
            after_shift - before_shift
        );
        for _ in 0..5 {
            run(&mut app, vec![], egui::Modifiers::NONE);
            assert_eq!(
                app.doc.view.tab_scroll, after_shift,
                "横向/Shift 滚轮后不得因 ScrollArea 残留平滑增量继续漂移"
            );
        }

        // 6) Ctrl+滚轮留给缩放，不得滚动标签条
        let before_ctrl = app.doc.view.tab_scroll;
        let zoom_before = app.doc.view.zoom;
        run(&mut app, wheel(tab_hover, Vec2::new(0.0, -80.0), egui::Modifiers::COMMAND), egui::Modifiers::COMMAND);
        assert_eq!(app.doc.view.tab_scroll, before_ctrl, "Ctrl+滚轮不得滚动工作表标签条");
        assert!(app.doc.view.zoom < zoom_before, "Ctrl+滚轮应继续触发视图缩放");

        // 7) 滚到底部：最后一张带底色工作表必须完整落入可见裁剪区，且继续向下滚轮保持钳位
        let at_end = run(&mut app, wheel(tab_hover, Vec2::new(0.0, -5000.0), egui::Modifiers::NONE), egui::Modifiers::NONE);
        let max_scroll = app.doc.view.tab_scroll;
        assert!(max_scroll > before_ctrl);
        let last_name = app.wb.sheets.last().unwrap().name.clone();
        let (last_rect, last_clip, _) = text_rect(&at_end, &last_name).expect("last colored tab visible");
        assert!(
            last_clip.contains_rect(last_rect),
            "滚到最右端时最后一张带底色表必须完整可见: text={last_rect:?}, clip={last_clip:?}"
        );
        run(&mut app, wheel(tab_hover, Vec2::new(0.0, -500.0), egui::Modifiers::NONE), egui::Modifiers::NONE);
        assert_eq!(app.doc.view.tab_scroll, max_scroll, "右端越界滚轮应钳位在最大偏移");

        // 8) 反向向上滚轮回到最左端 0.0
        let back_home = run(&mut app, wheel(tab_hover, Vec2::new(0.0, 5000.0), egui::Modifiers::NONE), egui::Modifiers::NONE);
        assert_eq!(app.doc.view.tab_scroll, 0.0);
        let (home_rect, home_clip, _) = text_rect(&back_home, "总表00").expect("first tab visible again");
        assert!(home_clip.contains_rect(home_rect));

        // 9) 悬停右侧横向滚动条滚轮只推动网格 scroll.x，不干扰 tab_scroll
        let hsb_pos = egui::pos2(screen.right() - 180.0, tab_hover.y);
        run(&mut app, wheel(hsb_pos, Vec2::new(0.0, -80.0), egui::Modifiers::NONE), egui::Modifiers::NONE);
        assert!(app.doc.view.scroll.x > 100.0, "右侧横向滚动条滚轮仍应推动网格横向滚动");
        assert_eq!(app.doc.view.tab_scroll, 0.0, "右侧横向滚动条滚轮不得影响工作表标签条");
    }

    #[test]
    fn switching_sheet_tabs_restores_each_sheets_own_horizontal_scroll() {
        let env = crate::test_env::TestEnv::new("sheet-tab-switch-scroll");
        env.sc("SC_AUTO_SHARE", "0");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.new_document();
        app.wb.sheets = ["透视报表", "明细", "备注"].map(sheetcore::Sheet::new).into();
        let mut kframe = eframe::Frame::_new_kittest();
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1280.0, 720.0));
        // 每帧推进 0.2 秒，连续点不同表签不会被判成双击改名。
        let mut time = 0.0;
        let mut run = |app: &mut SheetApp, events: Vec<egui::Event>| {
            time += 0.2;
            ctx.run(
                egui::RawInput { screen_rect: Some(screen), time: Some(time), events, ..Default::default() },
                |ctx| eframe::App::update(app, ctx, &mut kframe),
            )
        };
        let mut click = |app: &mut SheetApp, label: &str| {
            let out = run(app, vec![]);
            let pos = text_rect(&out, label).unwrap_or_else(|| panic!("缺少表签 {label}")).0.center();
            run(app, button_event(pos, true));
            run(app, button_event(pos, false));
            for _ in 0..3 {
                run(app, vec![]);
            }
        };

        // 报表向右滚过，且平滑滚动尚未结束时切走。
        app.doc.view.scroll = Vec2::new(900.0, 300.0);
        app.interaction.scroll_target = Some(Vec2::new(1_400.0, 300.0));
        click(&mut app, "明细");
        assert_eq!((app.sheet_idx, app.doc.view.scroll), (1, Vec2::ZERO), "没滚动过的表应停在最左上");

        app.doc.view.scroll = Vec2::new(240.0, 60.0);
        click(&mut app, "透视报表");
        assert_eq!(app.sheet_idx, 0);
        assert!(app.doc.view.scroll.x >= 900.0, "回到报表应保留它自己的位置");
        let report = app.doc.view.scroll;
        click(&mut app, "明细");
        assert_eq!(app.doc.view.scroll, Vec2::new(240.0, 60.0));
        click(&mut app, "透视报表");
        assert_eq!(app.doc.view.scroll, report);

        // 从滚动过的表点 `+` 新建，新表同样从最左开始。
        let plus = ctx.read_response(egui::Id::new("newsheet")).unwrap().rect.center();
        run(&mut app, button_event(plus, true));
        run(&mut app, button_event(plus, false));
        run(&mut app, vec![]);
        assert_eq!((app.wb.sheets.len(), app.doc.view.scroll), (4, Vec2::ZERO));
    }

    #[test]
    fn sheet_tab_wheel_respects_modals_context_menu_backstage_and_covering_windows() {
        let env = crate::test_env::TestEnv::new("sheet-tab-wheel-guards");
        env.sc("SC_AUTO_SHARE", "0");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.app.prefs.smooth_scroll = false;
        app.new_document();
        for i in 1..=16 {
            app.wb.sheets.push(sheetcore::Sheet::new(&format!("分区汇总表{i:02}")));
        }
        let mut kframe = eframe::Frame::_new_kittest();
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1024.0, 640.0));
        let mut run = |app: &mut SheetApp, events: Vec<egui::Event>| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| eframe::App::update(app, ctx, &mut kframe),
            )
        };
        let wheel = |pos: egui::Pos2, dy: f32| {
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: Vec2::new(0.0, dy),
                    modifiers: egui::Modifiers::NONE,
                },
            ]
        };

        let init = run(&mut app, vec![]);
        let (tab0, _, _) = text_rect(&init, &app.wb.sheets[0].name).expect("first tab visible");
        let tab_pos = tab0.center();

        // 正常状态先滚离 0 点
        run(&mut app, wheel(tab_pos, -80.0));
        let baseline = app.doc.view.tab_scroll;
        assert!(baseline > 100.0);

        // 1) 工作表列表弹窗（ui_kit::window 遮罩）打开时阻止穿透滚动底栏
        app.dialogs.cell_sheet.sheet_list_open = true;
        run(&mut app, vec![]);
        run(&mut app, vec![]);
        run(&mut app, wheel(tab_pos, -80.0));
        assert_eq!(app.doc.view.tab_scroll, baseline, "打开工作表列表弹窗时不得穿透滚动标签条");
        app.dialogs.cell_sheet.sheet_list_open = false;
        run(&mut app, vec![]);

        // 2) 右键菜单打开时阻止滚动
        app.interaction.ctx_menu = Some(CtxMenuState {
            pos: tab_pos,
            frame: ctx.cumulative_pass_nr(),
            sub: None,
            kind: CtxKind::Tab,
            idx: 0,
            key: 0,
            sub_key: 0,
        });
        run(&mut app, wheel(tab_pos, -80.0));
        assert_eq!(app.doc.view.tab_scroll, baseline, "右键菜单打开时不得滚动标签条");
        app.interaction.ctx_menu = None;
        run(&mut app, vec![]);

        // 3) 模态对话框打开时阻止滚动
        app.dialogs.format.fmt_dlg = true;
        run(&mut app, vec![]);
        run(&mut app, wheel(tab_pos, -80.0));
        assert_eq!(app.doc.view.tab_scroll, baseline, "模态对话框打开时不得滚动标签条");
        app.dialogs.format.fmt_dlg = false;
        run(&mut app, vec![]);

        // 4) Backstage 视图打开时阻止滚动
        app.app.backstage = true;
        run(&mut app, vec![]);
        run(&mut app, wheel(tab_pos, -80.0));
        assert_eq!(app.doc.view.tab_scroll, baseline, "Backstage 打开时不得滚动标签条");
        app.app.backstage = false;
        run(&mut app, vec![]);
        run(&mut app, vec![]);

        // 全部关闭后恢复正常滚轮滚动
        run(&mut app, wheel(tab_pos, 80.0));
        assert!(
            app.doc.view.tab_scroll < baseline - 100.0,
            "关闭遮挡层后应恢复标签条滚轮滚动: before={baseline}, after={}",
            app.doc.view.tab_scroll
        );
    }

    #[test]
    fn sheet_tab_smooth_scroll_glides_accelerates_reverses_tracks_touchpad_and_holds_nav() {
        // 1) 纯缓动核心：零过冲收敛、边界钳位、同帧 dt=0 不误跳
        {
            let mut cur = 0.0_f32;
            let mut tgt = Some(120.0_f32);
            assert!(advance_tab_smooth_scroll(&mut cur, &mut tgt, 500.0, 0.0));
            assert_eq!(cur, 0.0, "dt=0 多 pass 重排不得推进或吞掉目标");
            assert!(advance_tab_smooth_scroll(&mut cur, &mut tgt, 500.0, 1.0 / 60.0));
            assert!(cur > 15.0 && cur < 60.0, "首帧应平滑起步而非硬跳: cur={cur}");
            for _ in 0..80 {
                if !advance_tab_smooth_scroll(&mut cur, &mut tgt, 500.0, 1.0 / 60.0) {
                    break;
                }
            }
            assert_eq!(cur, 120.0);
            assert_eq!(tgt, None);
            // 边界钳位：目标超出上限时立即收敛
            cur = 500.0;
            tgt = Some(700.0);
            assert!(!advance_tab_smooth_scroll(&mut cur, &mut tgt, 500.0, 1.0 / 60.0));
            assert_eq!(cur, 500.0);
            assert_eq!(tgt, None);
        }

        let env = crate::test_env::TestEnv::new("sheet-tab-smooth-scroll");
        env.sc("SC_AUTO_SHARE", "0");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.app.prefs.smooth_scroll = true;
        app.app.wheel_scroll_lines = 3;
        app.new_document();
        app.wb.sheets[0].name = "总表00".into();
        // 36 张工作表，同时覆盖 >24 张虚拟化窗口滑动与长表流畅滚轮
        for i in 1..=35 {
            app.wb.sheets.push(sheetcore::Sheet::new(&format!("财务明细工作表{i:02}")));
        }

        let mut kframe = eframe::Frame::_new_kittest();
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1280.0, 720.0));
        let mut t_sec = 1.0_f64;
        let mut step_frame = |app: &mut SheetApp, dt: f64, events: Vec<egui::Event>, modifiers: egui::Modifiers| {
            t_sec += dt;
            ctx.run(
                egui::RawInput {
                    time: Some(t_sec),
                    predicted_dt: dt as f32,
                    screen_rect: Some(screen),
                    events,
                    modifiers,
                    ..Default::default()
                },
                |ctx| eframe::App::update(app, ctx, &mut kframe),
            )
        };
        let wheel_line = |pos: egui::Pos2, delta: Vec2, modifiers: egui::Modifiers| {
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Line,
                    delta,
                    modifiers,
                },
            ]
        };

        let init = step_frame(&mut app, 1.0 / 60.0, vec![], egui::Modifiers::NONE);
        let (tab0_rect, _, _) = text_rect(&init, "总表00").expect("first tab visible");
        let tab_pos = tab0_rect.center();

        // 2) 单格物理滚轮（MouseWheelUnit::Line）：首帧平滑起步，经多帧单调滑行并精确落位至 120.0px
        step_frame(&mut app, 1.0 / 60.0, wheel_line(tab_pos, Vec2::new(0.0, -1.0), egui::Modifiers::NONE), egui::Modifiers::NONE);
        let f1 = app.doc.view.tab_scroll;
        assert!(f1 > 10.0 && f1 < 60.0, "开启平滑滚动后首帧应平滑起步而非直接硬跳 120px: f1={f1}");
        let mut prev = f1;
        for _ in 0..60 {
            step_frame(&mut app, 1.0 / 60.0, vec![], egui::Modifiers::NONE);
            assert!(app.doc.view.tab_scroll >= prev - 1e-4, "平滑滑行过程必须单调不抖动");
            prev = app.doc.view.tab_scroll;
        }
        assert!(
            (app.doc.view.tab_scroll - 120.0).abs() < 0.5,
            "单格物理滚轮最终应精确收敛至 120.0px: got={}",
            app.doc.view.tab_scroll
        );

        // 3) 连续快速同向拨轮（80ms 间隔）：叠加在途目标并温和动量提速（2 格合计 > 240px）
        let start_rapid = app.doc.view.tab_scroll;
        step_frame(&mut app, 0.25, wheel_line(tab_pos, Vec2::new(0.0, -1.0), egui::Modifiers::NONE), egui::Modifiers::NONE);
        step_frame(&mut app, 0.08, wheel_line(tab_pos, Vec2::new(0.0, -1.0), egui::Modifiers::NONE), egui::Modifiers::NONE);
        for _ in 0..80 {
            step_frame(&mut app, 1.0 / 60.0, vec![], egui::Modifiers::NONE);
        }
        let rapid_delta = app.doc.view.tab_scroll - start_rapid;
        assert!(
            rapid_delta > 255.0 && rapid_delta < 275.0,
            "连续快速拨轮应温和提速至 120 + 144 = 264px: rapid_delta={rapid_delta}"
        );

        // 4) 滑行中途反向拨轮：立即从当前视觉位置折返，不再继续往前冲
        step_frame(&mut app, 0.30, wheel_line(tab_pos, Vec2::new(0.0, -2.0), egui::Modifiers::NONE), egui::Modifiers::NONE);
        let mid_forward = app.doc.view.tab_scroll;
        step_frame(&mut app, 1.0 / 60.0, wheel_line(tab_pos, Vec2::new(0.0, 1.0), egui::Modifiers::NONE), egui::Modifiers::NONE);
        assert!(
            app.doc.view.tab_scroll < mid_forward,
            "滑行中途反向滚轮必须当帧立即折返: before={mid_forward}, after={}",
            app.doc.view.tab_scroll
        );
        for _ in 0..60 {
            step_frame(&mut app, 1.0 / 60.0, vec![], egui::Modifiers::NONE);
        }

        // 5) 精密触控板细粒度像素手势（Point < 12px）：1:1 零延迟直跟手指，不叠加二次平滑
        let before_tp = app.doc.view.tab_scroll;
        step_frame(
            &mut app,
            1.0 / 60.0,
            vec![
                egui::Event::PointerMoved(tab_pos),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: Vec2::new(-4.5, 0.0),
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            egui::Modifiers::NONE,
        );
        assert!(
            ((app.doc.view.tab_scroll - before_tp) - 4.5).abs() < 0.1,
            "精密触控板细粒度手势应 1:1 零延迟直跟: delta={}",
            app.doc.view.tab_scroll - before_tp
        );

        // 6) 右翻页按钮 > 连续快速双击平滑翻两张表，且长按 >240ms 可持续平稳滑动
        let right_btn = ctx.read_response(egui::Id::new(("tabscroll", 1usize))).unwrap().rect.center();
        let before_nav = app.doc.view.tab_scroll;
        // 连续两次快点 >
        step_frame(&mut app, 1.0 / 60.0, button_event(right_btn, true), egui::Modifiers::NONE);
        step_frame(&mut app, 1.0 / 60.0, button_event(right_btn, false), egui::Modifiers::NONE);
        step_frame(&mut app, 1.0 / 60.0, button_event(right_btn, true), egui::Modifiers::NONE);
        step_frame(&mut app, 1.0 / 60.0, button_event(right_btn, false), egui::Modifiers::NONE);
        for _ in 0..60 {
            step_frame(&mut app, 1.0 / 60.0, vec![], egui::Modifiers::NONE);
        }
        assert!(
            app.doc.view.tab_scroll > before_nav + 140.0,
            "快速双击右翻页按钮应连续推进两张标签而不是吞掉第二次点击: delta={}",
            app.doc.view.tab_scroll - before_nav
        );

        // 长按 > 按钮超过 240ms：持续平稳右移，松手后不再额外跳动
        let before_hold = app.doc.view.tab_scroll;
        step_frame(&mut app, 0.05, button_event(right_btn, true), egui::Modifiers::NONE);
        for _ in 0..10 {
            step_frame(&mut app, 0.05, vec![egui::Event::PointerMoved(right_btn)], egui::Modifiers::NONE);
        }
        let after_hold = app.doc.view.tab_scroll;
        assert!(
            after_hold > before_hold + 80.0,
            "长按翻页按钮应触发持续平稳滚动: before={before_hold}, after={after_hold}"
        );
        step_frame(&mut app, 1.0 / 60.0, button_event(right_btn, false), egui::Modifiers::NONE);
        step_frame(&mut app, 1.0 / 60.0, vec![], egui::Modifiers::NONE);
        assert_eq!(
            app.doc.view.tab_scroll, after_hold,
            "长按松手后应立即停稳，不得再触发一次额外单步跳转"
        );
    }

    #[test]
    fn sheet_tab_first_last_buttons_jump_to_strip_ends_without_switching_sheet() {
        let env = crate::test_env::TestEnv::new("sheet-tab-first-last");
        env.sc("SC_AUTO_SHARE", "0");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.new_document();
        let nav = |i: usize| ctx.read_response(egui::Id::new(("tabscroll", i))).expect("nav button").rect.center();
        let click = |app: &mut SheetApp, i: usize| {
            let pos = nav(i);
            frame(&ctx, app, button_event(pos, true));
            frame(&ctx, app, button_event(pos, false));
            for _ in 0..120 {
                frame(&ctx, app, Vec::new());
            }
        };

        // 标签未溢出：两个按钮常驻但不可点
        app.app.prefs.smooth_scroll = false;
        frame(&ctx, &mut app, Vec::new());
        for i in [2, 3] {
            assert!(!ctx.read_response(egui::Id::new(("tabscroll", i))).unwrap().sense.senses_click());
            click(&mut app, i);
            assert_eq!(app.doc.view.tab_scroll, 0.0);
        }

        for i in 1..=30 {
            app.wb.sheets.push(sheetcore::Sheet::new(&format!("回款明细{i:02}")));
        }
        for smooth in [false, true] {
            app.app.prefs.smooth_scroll = smooth;
            assert!(app.activate_sheet_tab(1) || app.sheet_idx == 1);
            frame(&ctx, &mut app, Vec::new());
            let dirty = app.wb.dirty;

            click(&mut app, 3);
            let end = frame(&ctx, &mut app, Vec::new());
            let (text, clip, _) = text_rect(&end, "回款明细30").expect("last tab visible");
            assert!(clip.contains_rect(text), "smooth={smooth}: 末张标签应完整可见");
            assert!(!ctx.read_response(egui::Id::new(("tabscroll", 3usize))).unwrap().sense.senses_click());

            click(&mut app, 2);
            assert_eq!(app.doc.view.tab_scroll, 0.0, "smooth={smooth}");
            assert!(!ctx.read_response(egui::Id::new(("tabscroll", 2usize))).unwrap().sense.senses_click());

            assert_eq!(app.sheet_idx, 1, "滚动标签条不得切换活动工作表");
            assert_eq!(app.wb.dirty, dirty, "滚动标签条不得标记修改");
        }

        // 窄窗口下标签区仍保留可视宽度，且不与控件重叠
        let _ = ctx.run(egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(480.0, 420.0))),
            ..Default::default()
        }, |ctx| app.draw_wps_bottom_bar(ctx));
        let list = ctx.read_response(egui::Id::new("sheet_list_button")).unwrap().rect;
        let plus = ctx.read_response(egui::Id::new("newsheet")).unwrap().rect;
        assert!(plus.left() - list.right() >= 56.0, "list={list:?}, plus={plus:?}");
    }

    #[test]
    fn sheet_tab_list_click_preserves_formula_picking_and_plain_click_group_behavior() {
        let env = crate::test_env::TestEnv::new("sheet-tab-list-pick");
        env.sc("SC_AUTO_SHARE", "0");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.new_document();
        app.wb.sheets = ["一月", "二月", "三月"].map(sheetcore::Sheet::new).into();
        let pick = |app: &mut SheetApp, name: &str| {
            let draw = |app: &mut SheetApp, events| {
                ctx.run(egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(760.0, 420.0))),
                    events, ..Default::default()
                }, |ctx| eframe::App::update(app, ctx, &mut eframe::Frame::_new_kittest()))
            };
            app.dialogs.cell_sheet.sheet_list_open = true;
            draw(app, vec![]);
            let out = draw(app, vec![]);
            let text = out.shapes.iter().find_map(|s| match &s.shape {
                egui::Shape::Text(t) if t.galley.job.text == name && t.pos.y < 350.0 => {
                    Some(Rect::from_min_size(t.pos, t.galley.size()))
                }
                _ => None,
            }).expect("visible dialog row");
            // Click well past the short label, inside the row.
            let pos = egui::pos2(text.left() + 160.0, text.center().y);
            draw(app, button_event(pos, true));
            draw(app, button_event(pos, false));
            assert!(!app.dialogs.cell_sheet.sheet_list_open);
            draw(app, vec![]);
        };

        app.interaction.selected_sheets.extend([0, 1]);
        pick(&mut app, "二月");
        assert_eq!(app.sheet_idx, 1);
        assert_eq!(app.interaction.selected_sheets.len(), 2);
        pick(&mut app, "三月");
        assert_eq!(app.sheet_idx, 2);
        assert!(app.interaction.selected_sheets.is_empty());

        app.begin_edit(Some("=1+".into()));
        pick(&mut app, "一月");
        assert_eq!(app.sheet_idx, 0);
        assert_eq!(app.editor.edit_sheet, Some(2));
        assert_eq!(app.editing.as_ref().unwrap().buf, "=1+");
        assert!(app.status.contains("点选引用"));
        app.insert_pick_reference(4, 2);
        assert!(app.editing.as_ref().unwrap().buf.ends_with("!C5"));
    }

    #[test]
    fn grouped_sheet_tabs_mark_the_active_sheet_separately_from_other_members() {
        let _env = crate::test_env::TestEnv::new("sheet-tab-group");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.new_document();
        app.wb.sheets = ["一月", "二月", "三月"].map(sheetcore::Sheet::new).into();
        app.interaction.selected_sheets.extend([0, 1]);
        app.wb.sheets[1].tab_color = Some([230, 81, 0]);
        for active_custom in [None, Some([255, 255, 255])] {
            app.wb.sheets[0].tab_color = active_custom;
            for theme in crate::theme::AppTheme::ALL {
                crate::theme::apply_app_theme(&ctx, theme);
                let pal = crate::theme::palette();
                let (active_fill, active_ink) = ui_kit::active_tab_colors(pal);
                let out = frame(&ctx, &mut app, Vec::new());
                let tab = |name| text_rect(&out, name).unwrap().0;
                let has_face = |name, color| out.shapes.iter().any(|s| matches!(&s.shape, egui::Shape::Rect(r)
                    if r.fill == color && r.rect.contains_rect(tab(name)) && r.rect.height() <= tokens::size::SHEET_TAB_H));
                assert!(has_face("一月", active_fill));
                assert!(has_face("二月", pal.accent_tint));
                assert!(!has_face("三月", active_fill) && !has_face("三月", pal.accent_tint));
                assert!(out.shapes.iter().any(|s| matches!(&s.shape, egui::Shape::Text(t)
                    if t.galley.job.text == "一月" && t.override_text_color == Some(active_ink))));
                let t1 = tab("一月");
                let t2 = tab("二月");
                let is_hc = pal.theme == crate::theme::AppTheme::HighContrast;
                let expected_bar_col = active_custom
                    .map(|[cr, cg, cb]| Color32::from_rgb(cr, cg, cb))
                    .unwrap_or(pal.accent);
                let has_active_bar = out.shapes.iter().any(|s| matches!(&s.shape, egui::Shape::Rect(r)
                    if r.fill == expected_bar_col
                        && r.rect.width() >= 14.0
                        && r.rect.height() <= 3.0
                        && r.rect.x_range().contains(t1.center().x)));
                assert_eq!(
                    has_active_bar,
                    !is_hc || active_custom.is_some(),
                    "活动工作表应带底部主题/自定义色指示条"
                );
                assert!(!out.shapes.iter().any(|s| matches!(&s.shape, egui::Shape::Rect(r)
                    if r.fill == pal.accent
                        && r.rect.width() >= 14.0
                        && r.rect.height() <= 3.0
                        && r.rect.x_range().contains(t2.center().x))), "成组非活动工作表不应画主题活动底条");
                // 非活动自定义表色改用底部色条而非 8×8 小圆点
                let custom_two_col = Color32::from_rgb(230, 81, 0);
                assert!(out.shapes.iter().any(|s| matches!(&s.shape, egui::Shape::Rect(r)
                    if r.fill == custom_two_col
                        && r.rect.width() >= 14.0
                        && r.rect.height() <= 3.0
                        && r.rect.x_range().contains(t2.center().x))), "自定义表色非活动标签应绘制底部色条");
                for color in active_custom
                    .into_iter()
                    .map(|[r, g, b]| Color32::from_rgb(r, g, b))
                    .chain(std::iter::once(custom_two_col))
                {
                    assert!(!out.shapes.iter().any(|s| matches!(&s.shape, egui::Shape::Rect(r)
                        if r.fill == color && r.rect.size() == Vec2::splat(8.0))),
                        "工作表标签不应再绘制前导 8×8 彩色方块");
                }
            }
        }
    }

    #[test]
    fn sheet_tab_drag_moves_once_on_drop_and_respects_structure_protection() {
        let _env = crate::test_env::TestEnv::new("sheet-tab-drop");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.new_document();
        app.wb.sheets = ["A", "B", "C", "D"].map(sheetcore::Sheet::new).into();
        let before = frame(&ctx, &mut app, Vec::new());
        let center = |out: &egui::FullOutput, name: &str| text_rect(out, name).unwrap().0.center();
        let a = center(&before, "A");
        let c = center(&before, "C");
        let names = |app: &SheetApp| app.wb.sheets.iter().map(|s| s.name.clone()).collect::<Vec<_>>();
        let drag_to_c = |app: &mut SheetApp| {
            frame(&ctx, app, button_event(a, true));
            frame(&ctx, app, vec![egui::Event::PointerMoved(a + Vec2::new(9.0, 0.0))]);
            frame(&ctx, app, vec![egui::Event::PointerMoved(c)]);
        };
        drag_to_c(&mut app);
        assert_eq!(names(&app), ["A", "B", "C", "D"]);
        frame(&ctx, &mut app, button_event(egui::pos2(20.0, 60.0), false));
        assert_eq!(names(&app), ["A", "B", "C", "D"], "drop outside the strip cancels");
        drag_to_c(&mut app);
        frame(&ctx, &mut app, button_event(c, false));
        assert_eq!(names(&app), ["B", "C", "A", "D"]);

        app.wb.protection = Some(sheetcore::protection::WorkbookProtection { lock_structure: true, ..Default::default() });
        let locked = frame(&ctx, &mut app, Vec::new());
        let from = center(&locked, "B");
        let to = center(&locked, "A");
        frame(&ctx, &mut app, button_event(from, true));
        frame(&ctx, &mut app, vec![egui::Event::PointerMoved(to)]);
        frame(&ctx, &mut app, button_event(to, false));
        let plus = ctx.read_response(egui::Id::new("newsheet")).unwrap().rect.center();
        frame(&ctx, &mut app, button_event(plus, true));
        frame(&ctx, &mut app, button_event(plus, false));
        assert_eq!(names(&app), ["B", "C", "A", "D"]);
    }

    #[test]
    fn sheet_tab_ctrl_drag_drop_geometry_handles_single_multi_and_hidden_sheets() {
        let resolve = |spans: &[(usize, f32, f32)], wb_len: usize, from_vis: usize, x: f32, ctrl: bool| {
            compute_sheet_tab_drop_impl(spans.len(), |i| spans[i], wb_len, from_vis, x, ctrl)
        };

        // 1) 单工作表：Ctrl+拖到左半边插前、拖到右半边或右侧空白插后；非 Ctrl 无移动目标
        let single = [(0, 0.0, 80.0)];
        assert_eq!(
            resolve(&single, 1, 0, 12.0, true),
            Some(SheetTabDropTarget {
                action: SheetTabDropAction::Copy { from: 0, target: 0 },
                indicator_local_x: 0.0,
                hover_vis: None,
            })
        );
        assert_eq!(
            resolve(&single, 1, 0, 52.0, true),
            Some(SheetTabDropTarget {
                action: SheetTabDropAction::Copy { from: 0, target: 1 },
                indicator_local_x: 80.0,
                hover_vis: None,
            })
        );
        assert_eq!(
            resolve(&single, 1, 0, 160.0, true),
            Some(SheetTabDropTarget {
                action: SheetTabDropAction::Copy { from: 0, target: 1 },
                indicator_local_x: 80.0,
                hover_vis: None,
            })
        );
        assert_eq!(resolve(&single, 1, 0, 160.0, false), None);

        // 2) 多工作表：按中点划分所有缝隙，并覆盖末表右侧空白复制与移动
        let multi = [(0, 0.0, 60.0), (1, 60.0, 60.0), (2, 120.0, 60.0)];
        assert_eq!(
            resolve(&multi, 3, 0, 20.0, true).map(|t| (t.action, t.indicator_local_x)),
            Some((SheetTabDropAction::Copy { from: 0, target: 0 }, 0.0))
        );
        assert_eq!(
            resolve(&multi, 3, 0, 45.0, true).map(|t| (t.action, t.indicator_local_x)),
            Some((SheetTabDropAction::Copy { from: 0, target: 1 }, 60.0))
        );
        assert_eq!(
            resolve(&multi, 3, 0, 105.0, true).map(|t| (t.action, t.indicator_local_x)),
            Some((SheetTabDropAction::Copy { from: 0, target: 2 }, 120.0))
        );
        assert_eq!(
            resolve(&multi, 3, 0, 165.0, true).map(|t| (t.action, t.indicator_local_x)),
            Some((SheetTabDropAction::Copy { from: 0, target: 3 }, 180.0))
        );
        assert_eq!(
            resolve(&multi, 3, 2, 240.0, true).map(|t| (t.action, t.indicator_local_x)),
            Some((SheetTabDropAction::Copy { from: 2, target: 3 }, 180.0))
        );
        // 普通移动语义：拖回自身无操作，拖到 C 中央换位至 2，拖到末表右侧空白换位至末尾，末表拖向右侧无操作
        assert_eq!(resolve(&multi, 3, 0, 30.0, false), None);
        assert_eq!(
            resolve(&multi, 3, 0, 150.0, false).map(|t| (t.action, t.hover_vis)),
            Some((SheetTabDropAction::Move { from: 0, to: 2 }, Some(2)))
        );
        assert_eq!(
            resolve(&multi, 3, 0, 220.0, false).map(|t| (t.action, t.hover_vis)),
            Some((SheetTabDropAction::Move { from: 0, to: 2 }, Some(2)))
        );
        assert_eq!(resolve(&multi, 3, 2, 220.0, false), None);
        assert_eq!(
            resolve(&multi, 3, 2, -4.0, false).map(|t| (t.action, t.hover_vis)),
            Some((SheetTabDropAction::Move { from: 2, to: 0 }, Some(0)))
        );

        // 3) 中间夹隐藏表：[Hidden0(0), A(1), Hidden1(2), B(3), Hidden2(4)]
        let with_hidden = [(1, 0.0, 60.0), (3, 60.0, 60.0)];
        assert_eq!(
            resolve(&with_hidden, 5, 0, 10.0, true).map(|t| t.action),
            Some(SheetTabDropAction::Copy { from: 1, target: 1 })
        );
        assert_eq!(
            resolve(&with_hidden, 5, 0, 75.0, true).map(|t| t.action),
            Some(SheetTabDropAction::Copy { from: 1, target: 3 })
        );
        assert_eq!(
            resolve(&with_hidden, 5, 0, 160.0, true).map(|t| t.action),
            Some(SheetTabDropAction::Copy { from: 1, target: 5 })
        );
    }

    #[test]
    fn sheet_tab_ctrl_drag_duplicates_single_and_multi_sheets_with_visual_feedback_undo_and_roundtrip() {
        use sheetcore::model::{Cell, CellRef};
        use sheetcore::notes::Note;
        use sheetcore::style::CellStyle;
        use sheetcore::Value;

        let env = crate::test_env::TestEnv::new("sheet-tab-ctrl-drag-dup");
        env.sc("SC_AUTO_SHARE", "0");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.new_document();
        app.wb.sheets[0].name = "财务汇总".into();
        app.wb.sheets[0].tab_color = Some([0x21, 0x73, 0x46]);
        let bold_sid = app.wb.styles.intern(CellStyle { bold: true, ..Default::default() });
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Number(125.0), formula: None });
            sh.set_style(0, 0, bold_sid);
            sh.set(0, 1, Cell { value: Value::Empty, formula: Some("=A1*2".into()) });
            sh.notes.insert(
                CellRef::new(0, 0),
                Note { r: 0, c: 0, text: "核心指标".into(), author: "会计".into() },
            );
        }
        sheetcore::formula::recalc_all(&mut app.wb);
        let orig_id = app.wb.sheets[0].identity;

        let ctrl_mods = egui::Modifiers { ctrl: true, command: true, ..egui::Modifiers::NONE };
        let run_bar = |app: &mut SheetApp, events: Vec<egui::Event>, modifiers: egui::Modifiers| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1000.0, 420.0))),
                    events,
                    modifiers,
                    ..Default::default()
                },
                |ctx| app.draw_wps_bottom_bar(ctx),
            )
        };
        let btn = |pos: egui::Pos2, pressed: bool, modifiers: egui::Modifiers| {
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    pressed,
                    button: egui::PointerButton::Primary,
                    modifiers,
                },
            ]
        };
        let names = |app: &SheetApp| app.wb.sheets.iter().map(|s| s.name.clone()).collect::<Vec<_>>();
        let settle = |app: &mut SheetApp| {
            let mut out = run_bar(app, Vec::new(), egui::Modifiers::NONE);
            for _ in 0..24 {
                out = run_bar(app, Vec::new(), egui::Modifiers::NONE);
            }
            out
        };

        // 1) 单工作表 Ctrl+拖向右侧（越过标签落到 + 按钮/右侧空白区）
        let init = run_bar(&mut app, Vec::new(), egui::Modifiers::NONE);
        let (tab0_rect, _, _) = text_rect(&init, "财务汇总").expect("single sheet tab visible");
        let plus_rect = ctx.read_response(egui::Id::new("newsheet")).unwrap().rect;
        let start = tab0_rect.center();
        let drop_right = egui::pos2(plus_rect.center().x + 6.0, start.y);

        run_bar(&mut app, btn(start, true, ctrl_mods), ctrl_mods);
        run_bar(&mut app, vec![egui::Event::PointerMoved(start + Vec2::new(14.0, 0.0))], ctrl_mods);
        let dragging = run_bar(&mut app, vec![egui::Event::PointerMoved(drop_right)], ctrl_mods);

        // 拖拽中尚未提前落盘，但应显示 Copy 光标、+ 徽标圆、落点向下箭头且原标签保持可见（非幽灵隐身）
        assert_eq!(names(&app), ["财务汇总"], "未松手前不得提前创建副本");
        assert_eq!(
            dragging.platform_output.cursor_icon,
            egui::CursorIcon::Copy,
            "Ctrl+拖拽工作表期间应显示 Copy 光标"
        );
        let label_copies = dragging
            .shapes
            .iter()
            .filter(|s| matches!(&s.shape, egui::Shape::Text(t) if t.galley.job.text == "财务汇总"))
            .count();
        assert_eq!(
            label_copies, 2,
            "Ctrl+拖拽复制期间应同时渲染原槽位标签与悬浮复制胶囊（不隐身原标签）"
        );
        let pal = crate::theme::palette();
        assert!(
            dragging.shapes.iter().any(|s| matches!(&s.shape, egui::Shape::Circle(c) if c.fill == pal.accent && c.radius >= 5.0)),
            "悬浮复制胶囊应绘制主题色圆形 + 复制徽标"
        );
        assert!(
            dragging.shapes.iter().any(|s| matches!(&s.shape, egui::Shape::Path(p) if p.closed && p.fill == pal.accent && p.points.len() == 3)),
            "Ctrl+拖拽复制落点指示条顶部应绘制三角落点箭头"
        );

        // 松手提交：在右侧复制出一张新表并自动激活，同时不得误触 + 新建空白表
        run_bar(&mut app, btn(drop_right, false, ctrl_mods), ctrl_mods);
        assert_eq!(names(&app), ["财务汇总", "财务汇总 (2)"]);
        assert_eq!(app.sheet_idx, 1, "复制后应自动切换至新工作表");
        assert_eq!(app.wb.sheets[0].identity, orig_id);
        assert_ne!(app.wb.sheets[1].identity, orig_id);
        assert_eq!(app.wb.sheets[1].tab_color, Some([0x21, 0x73, 0x46]));
        assert_eq!(app.wb.sheets[1].value(0, 0), Value::Number(125.0));
        assert!(app.wb.styles.get(app.wb.sheets[1].style_of(0, 0)).bold);
        assert_eq!(app.wb.sheets[1].formula_of(0, 1), Some("=A1*2"));
        assert_eq!(app.wb.sheets[1].value(0, 1), Value::Number(250.0));
        assert_eq!(
            app.wb.sheets[1].notes.get(&CellRef::new(0, 0)).map(|n| n.text.as_str()),
            Some("核心指标")
        );
        assert!(app.status.contains("财务汇总 (2)"), "{}", app.status);

        // 单步撤销与重做均完整可逆
        assert!(app.apply_undo(false), "Ctrl+Z 应撤销拖出的副本");
        assert_eq!(names(&app), ["财务汇总"]);
        assert_eq!(app.sheet_idx, 0);
        assert!(app.apply_undo(true), "Ctrl+Y 应重做恢复副本");
        assert_eq!(names(&app), ["财务汇总", "财务汇总 (2)"]);
        assert_eq!(app.sheet_idx, 1);
        assert_eq!(app.wb.sheets[1].value(0, 1), Value::Number(250.0));

        // 2) 多工作表任意位置复制：中间插空、末表右侧复制、拖至最前复制
        app.wb.sheets.push(sheetcore::Sheet::new("利润表"));
        app.wb.sheets.push(sheetcore::Sheet::new("资产负债表"));
        let multi_out = settle(&mut app);
        let tab_rect = |out: &egui::FullOutput, label: &str| text_rect(out, label).unwrap().0;

        // 把「财务汇总」Ctrl+拖到「利润表」右半边 -> 插在「利润表」与「资产负债表」之间
        let src_sum = tab_rect(&multi_out, "财务汇总").center();
        let profit = tab_rect(&multi_out, "利润表");
        let after_profit = egui::pos2(profit.right() - 2.0, profit.center().y);
        run_bar(&mut app, btn(src_sum, true, ctrl_mods), ctrl_mods);
        run_bar(&mut app, vec![egui::Event::PointerMoved(src_sum + Vec2::new(14.0, 0.0))], ctrl_mods);
        run_bar(&mut app, vec![egui::Event::PointerMoved(after_profit)], ctrl_mods);
        run_bar(&mut app, btn(after_profit, false, ctrl_mods), ctrl_mods);
        assert_eq!(names(&app), ["财务汇总", "财务汇总 (2)", "利润表", "财务汇总 (3)", "资产负债表"]);
        assert_eq!(app.sheet_idx, 3);

        // 把最后一张表「资产负债表」Ctrl+拖到其右侧空白区 -> 追加在最末位
        let after_mid = settle(&mut app);
        let (bs, bs_clip, _) = text_rect(&after_mid, "资产负债表").unwrap();
        assert!(bs_clip.contains(bs.center()), "拖拽起点须落在可见标签上: tab={bs:?}, clip={bs_clip:?}");
        let past_last = egui::pos2(bs.right() + 36.0, bs.center().y);
        run_bar(&mut app, btn(bs.center(), true, ctrl_mods), ctrl_mods);
        run_bar(&mut app, vec![egui::Event::PointerMoved(bs.center() + Vec2::new(12.0, 0.0))], ctrl_mods);
        run_bar(&mut app, vec![egui::Event::PointerMoved(past_last)], ctrl_mods);
        run_bar(&mut app, btn(past_last, false, ctrl_mods), ctrl_mods);
        assert_eq!(
            names(&app),
            ["财务汇总", "财务汇总 (2)", "利润表", "财务汇总 (3)", "资产负债表", "资产负债表 (2)"]
        );
        assert_eq!(app.sheet_idx, 5);

        // 先完成新表自动显露，再手动滚回首表位置，把「利润表」Ctrl+拖到首表左边缘 -> 复制到首位（index 0）
        settle(&mut app);
        app.doc.view.tab_scroll = 0.0;
        let before_front = settle(&mut app);
        let profit_src = tab_rect(&before_front, "利润表").center();
        let first_left = egui::pos2(tab_rect(&before_front, "财务汇总").left() + 2.0, profit_src.y);
        run_bar(&mut app, btn(profit_src, true, ctrl_mods), ctrl_mods);
        run_bar(&mut app, vec![egui::Event::PointerMoved(profit_src - Vec2::new(12.0, 0.0))], ctrl_mods);
        run_bar(&mut app, vec![egui::Event::PointerMoved(first_left)], ctrl_mods);
        run_bar(&mut app, btn(first_left, false, ctrl_mods), ctrl_mods);
        assert_eq!(
            names(&app),
            ["利润表 (2)", "财务汇总", "财务汇总 (2)", "利润表", "财务汇总 (3)", "资产负债表", "资产负债表 (2)"]
        );
        assert_eq!(app.sheet_idx, 0);

        // 3) 保存并重新打开 .xlsx：顺序、公式、值、样式、批注、标签颜色完整保留
        let out_path = env.path("ctrl_drag_copied_sheets.xlsx");
        sheetcore::xlsx::save(&out_path, &app.wb).expect("保存 Ctrl+拖拽复制后的工作簿");
        let reloaded = sheetcore::xlsx::load(&out_path).expect("重新加载工作簿");
        let reloaded_names: Vec<String> = reloaded.sheets.iter().map(|s| s.name.clone()).collect();
        assert_eq!(reloaded_names, names(&app));
        assert_eq!(reloaded.sheets[2].value(0, 0), Value::Number(125.0));
        assert_eq!(reloaded.sheets[2].formula_of(0, 1), Some("=A1*2"));
        assert_eq!(reloaded.sheets[2].tab_color, Some([0x21, 0x73, 0x46]));
        assert_eq!(
            reloaded.sheets[2].notes.get(&CellRef::new(0, 0)).map(|n| n.text.as_str()),
            Some("核心指标")
        );
        assert!(reloaded.styles.get(reloaded.sheets[2].style_of(0, 0)).bold);
    }

    #[test]
    fn sheet_tab_ctrl_drag_toggles_mid_drag_cancels_cleanly_and_respects_guards() {
        let env = crate::test_env::TestEnv::new("sheet-tab-ctrl-drag-guards");
        env.sc("SC_AUTO_SHARE", "0");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.new_document();
        app.wb.sheets = ["A", "B", "C"].map(sheetcore::Sheet::new).into();

        let ctrl_mods = egui::Modifiers { ctrl: true, command: true, ..egui::Modifiers::NONE };
        let run_bar = |app: &mut SheetApp, events: Vec<egui::Event>, modifiers: egui::Modifiers| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(820.0, 420.0))),
                    events,
                    modifiers,
                    ..Default::default()
                },
                |ctx| app.draw_wps_bottom_bar(ctx),
            )
        };
        let btn = |pos: egui::Pos2, pressed: bool, modifiers: egui::Modifiers| {
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    pressed,
                    button: egui::PointerButton::Primary,
                    modifiers,
                },
            ]
        };
        let names = |app: &SheetApp| app.wb.sheets.iter().map(|s| s.name.clone()).collect::<Vec<_>>();
        let settle = |app: &mut SheetApp| {
            let mut out = run_bar(app, Vec::new(), egui::Modifiers::NONE);
            for _ in 0..24 {
                out = run_bar(app, Vec::new(), egui::Modifiers::NONE);
            }
            out
        };

        // 1) 无 Ctrl 起拖 -> 中途按下 Ctrl 转为复制 -> 松手复制而非移动
        let out0 = settle(&mut app);
        let a = text_rect(&out0, "A").unwrap().0.center();
        let c_rect = text_rect(&out0, "C").unwrap().0;
        let past_c = egui::pos2(c_rect.right() + 24.0, a.y);
        run_bar(&mut app, btn(a, true, egui::Modifiers::NONE), egui::Modifiers::NONE);
        let move_mid = run_bar(
            &mut app,
            vec![egui::Event::PointerMoved(a + Vec2::new(14.0, 0.0))],
            egui::Modifiers::NONE,
        );
        assert_eq!(move_mid.platform_output.cursor_icon, egui::CursorIcon::Grabbing);
        let copy_mid = run_bar(&mut app, vec![egui::Event::PointerMoved(past_c)], ctrl_mods);
        assert_eq!(copy_mid.platform_output.cursor_icon, egui::CursorIcon::Copy);
        run_bar(&mut app, btn(past_c, false, ctrl_mods), ctrl_mods);
        assert_eq!(names(&app), ["A", "B", "C", "A (2)"]);

        // 2) 带 Ctrl 起拖 -> 松手前松开 Ctrl 切回移动 -> 仅移动不复制
        let out1 = settle(&mut app);
        let a1 = text_rect(&out1, "A").unwrap().0.center();
        let c1 = text_rect(&out1, "C").unwrap().0.center();
        run_bar(&mut app, btn(a1, true, ctrl_mods), ctrl_mods);
        let copy_start = run_bar(&mut app, vec![egui::Event::PointerMoved(a1 + Vec2::new(14.0, 0.0))], ctrl_mods);
        assert_eq!(copy_start.platform_output.cursor_icon, egui::CursorIcon::Copy);
        let reverted = run_bar(&mut app, vec![egui::Event::PointerMoved(c1)], egui::Modifiers::NONE);
        assert_eq!(reverted.platform_output.cursor_icon, egui::CursorIcon::Grabbing);
        run_bar(&mut app, btn(c1, false, egui::Modifiers::NONE), egui::Modifiers::NONE);
        assert_eq!(names(&app), ["B", "C", "A", "A (2)"]);

        // 构造一个已存在的重做分支，验证取消/拒绝路径均不破坏重做分支且不推进 doc_gen/历史
        assert!(app.apply_undo(false));
        assert_eq!(names(&app), ["A", "B", "C", "A (2)"]);
        assert!(app.undo.can_redo());

        // 3) Ctrl+拖拽期间按 Esc 取消：原表、doc_gen、历史与重做分支均不变
        let out2 = settle(&mut app);
        let gen_before = app.doc_gen;
        let undo_before = app.undo.depth();
        let a2 = text_rect(&out2, "A").unwrap().0.center();
        let c2 = text_rect(&out2, "C").unwrap().0;
        let right2 = egui::pos2(c2.right() + 20.0, a2.y);
        run_bar(&mut app, btn(a2, true, ctrl_mods), ctrl_mods);
        run_bar(&mut app, vec![egui::Event::PointerMoved(right2)], ctrl_mods);
        run_bar(
            &mut app,
            vec![egui::Event::Key {
                key: Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: ctrl_mods,
            }],
            ctrl_mods,
        );
        run_bar(&mut app, btn(right2, false, ctrl_mods), ctrl_mods);
        assert_eq!(names(&app), ["A", "B", "C", "A (2)"]);
        assert_eq!(app.doc_gen, gen_before);
        assert_eq!(app.undo.depth(), undo_before);
        assert!(app.undo.can_redo(), "Esc 取消不得清空重做分支");

        // 4) Ctrl+拖到标签栏外（上方网格区域）释放：取消且保留重做分支
        run_bar(&mut app, btn(a2, true, ctrl_mods), ctrl_mods);
        run_bar(&mut app, vec![egui::Event::PointerMoved(a2 + Vec2::new(14.0, 0.0))], ctrl_mods);
        run_bar(&mut app, btn(egui::pos2(20.0, 60.0), false, ctrl_mods), ctrl_mods);
        assert_eq!(names(&app), ["A", "B", "C", "A (2)"]);
        assert_eq!(app.doc_gen, gen_before);
        assert!(app.undo.can_redo(), "拖出底栏取消不得清空重做分支");

        // 5) Ctrl+单击（无拖动）仍触发工作组多选，不得误复制
        app.switch_sheet_view(0);
        let out3 = settle(&mut app);
        let b3 = text_rect(&out3, "B").unwrap().0.center();
        run_bar(&mut app, btn(b3, true, ctrl_mods), ctrl_mods);
        run_bar(&mut app, btn(b3, false, ctrl_mods), ctrl_mods);
        assert_eq!(names(&app), ["A", "B", "C", "A (2)"], "Ctrl+单击不得触发复制");
        assert!(app.interaction.selected_sheets.contains(&0) && app.interaction.selected_sheets.contains(&1));
        app.interaction.clear_sheet_group();

        // 6) 工作簿结构保护开启时，Ctrl+拖拽被拒绝且不推进 doc_gen/不破坏重做分支
        app.wb.protection = Some(sheetcore::protection::WorkbookProtection {
            lock_structure: true,
            ..Default::default()
        });
        let out4 = settle(&mut app);
        let gen_locked = app.doc_gen;
        let a4 = text_rect(&out4, "A").unwrap().0.center();
        let right4 = egui::pos2(text_rect(&out4, "A (2)").unwrap().0.right() + 20.0, a4.y);
        run_bar(&mut app, btn(a4, true, ctrl_mods), ctrl_mods);
        run_bar(&mut app, vec![egui::Event::PointerMoved(right4)], ctrl_mods);
        run_bar(&mut app, btn(right4, false, ctrl_mods), ctrl_mods);
        assert_eq!(names(&app), ["A", "B", "C", "A (2)"]);
        assert_eq!(app.doc_gen, gen_locked);
        assert!(app.undo.can_redo());
        app.wb.protection = None;

        // 7) 公式点选引用模式（=1+）下，Ctrl+拖拽标签不会误复制或破坏公式草稿
        app.begin_edit(Some("=1+".into()));
        let out5 = settle(&mut app);
        let a5 = text_rect(&out5, "A").unwrap().0.center();
        let right5 = egui::pos2(text_rect(&out5, "A (2)").unwrap().0.right() + 20.0, a5.y);
        run_bar(&mut app, btn(a5, true, ctrl_mods), ctrl_mods);
        run_bar(&mut app, vec![egui::Event::PointerMoved(right5)], ctrl_mods);
        run_bar(&mut app, btn(right5, false, ctrl_mods), ctrl_mods);
        assert_eq!(names(&app), ["A", "B", "C", "A (2)"]);
        assert_eq!(app.editing.as_ref().map(|e| e.buf.as_str()), Some("=1+"));
        app.cancel_edit();

        // 8) 中间存在隐藏工作表时，Ctrl+拖放到两张可见表之间正确插入且保留隐藏表
        app.wb.sheets = ["一月", "隐藏表", "二月"].map(sheetcore::Sheet::new).into();
        app.wb.sheets[1].hidden = true;
        app.sheet_idx = 0;
        let out6 = settle(&mut app);
        let m1 = text_rect(&out6, "一月").unwrap().0;
        let m2 = text_rect(&out6, "二月").unwrap().0;
        let between = egui::pos2(m2.left() + 2.0, m1.center().y);
        run_bar(&mut app, btn(m1.center(), true, ctrl_mods), ctrl_mods);
        run_bar(&mut app, vec![egui::Event::PointerMoved(m1.center() + Vec2::new(14.0, 0.0))], ctrl_mods);
        run_bar(&mut app, vec![egui::Event::PointerMoved(between)], ctrl_mods);
        run_bar(&mut app, btn(between, false, ctrl_mods), ctrl_mods);
        let visible_names: Vec<String> = app
            .wb
            .sheets
            .iter()
            .filter(|s| !s.hidden)
            .map(|s| s.name.clone())
            .collect();
        assert_eq!(visible_names, ["一月", "一月 (2)", "二月"]);
        assert!(app.wb.sheets.iter().any(|s| s.name == "隐藏表" && s.hidden));
    }

    #[test]
    fn sheet_tab_ctrl_drag_tcp_collab_converges_and_respects_structure_lock() {
        use sheetcore::model::Cell;
        use sheetcore::Value;
        let env = crate::test_env::TestEnv::new("sheet-tab-ctrl-drag-collab");
        let baseline = |wb: &mut sheetcore::Workbook| {
            // `sort_apps_with_baseline` 预置了 A1=2（粗体）、A2=1，这里在 B1 增加公式验证跨端复制重算
            wb.sheet_mut(0).set(0, 1, Cell { value: Value::Empty, formula: Some("=A1*3".into()) });
            sheetcore::formula::recalc_all(wb);
        };
        let (mut host, mut guest) = crate::data_reorder::sort_apps_with_baseline(&env, baseline);
        assert!(guest.net.as_ref().unwrap().supports_sheet_tab_tx());

        let guest_ctx = egui::Context::default();
        let host_ctx = egui::Context::default();
        let ctrl_mods = egui::Modifiers { ctrl: true, command: true, ..egui::Modifiers::NONE };
        let run_bar = |ctx: &egui::Context, app: &mut SheetApp, events: Vec<egui::Event>, modifiers: egui::Modifiers| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(820.0, 420.0))),
                    events,
                    modifiers,
                    ..Default::default()
                },
                |ctx| app.draw_wps_bottom_bar(ctx),
            )
        };
        let btn = |pos: egui::Pos2, pressed: bool, modifiers: egui::Modifiers| {
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    pressed,
                    button: egui::PointerButton::Primary,
                    modifiers,
                },
            ]
        };

        // 1) 访客端通过真实底栏手势按住 Ctrl 将唯一工作表 Sheet1 拖到右侧复制
        let init = run_bar(&guest_ctx, &mut guest, Vec::new(), egui::Modifiers::NONE);
        let tab0 = text_rect(&init, "Sheet1").expect("Sheet1 tab visible").0;
        let drop_right = egui::pos2(tab0.right() + 28.0, tab0.center().y);
        run_bar(&guest_ctx, &mut guest, btn(tab0.center(), true, ctrl_mods), ctrl_mods);
        run_bar(&guest_ctx, &mut guest, vec![egui::Event::PointerMoved(tab0.center() + Vec2::new(14.0, 0.0))], ctrl_mods);
        run_bar(&guest_ctx, &mut guest, vec![egui::Event::PointerMoved(drop_right)], ctrl_mods);
        run_bar(&guest_ctx, &mut guest, btn(drop_right, false, ctrl_mods), ctrl_mods);

        crate::data_reorder::until(&mut host, &mut guest, |h, g| {
            [h, g].iter().all(|app| {
                app.wb.sheets.len() == 2
                    && app.wb.sheets[0].name == "Sheet1"
                    && app.wb.sheets[1].name == "Sheet1 (2)"
                    && app.wb.sheets[1].value(0, 0) == Value::Number(2.0)
                    && app.wb.sheets[1].value(0, 1) == Value::Number(6.0)
                    && !app.net.as_ref().unwrap().pending_structure()
            })
        });
        assert_eq!(guest.sheet_idx, 1, "协作确认后发起方应切换至新复制的工作表");
        assert!(
            guest.status.contains("协作期间不支持结构撤销"),
            "SheetTabOp::Duplicate 遵循既有房间拓扑不可逆契约: {}",
            guest.status
        );
        assert!(!guest.undo.can_undo());

        // 2) 主持端通过真实底栏手势按住 Ctrl 将 Sheet1 (2) 拖到首位之前复制，两端收敛一致
        let host_init = run_bar(&host_ctx, &mut host, Vec::new(), egui::Modifiers::NONE);
        let h_tab0 = text_rect(&host_init, "Sheet1").expect("host Sheet1 visible").0;
        let h_tab1 = text_rect(&host_init, "Sheet1 (2)").expect("host Sheet1 (2) visible").0;
        let drop_front = egui::pos2(h_tab0.left() + 2.0, h_tab0.center().y);
        run_bar(&host_ctx, &mut host, btn(h_tab1.center(), true, ctrl_mods), ctrl_mods);
        run_bar(&host_ctx, &mut host, vec![egui::Event::PointerMoved(h_tab1.center() - Vec2::new(14.0, 0.0))], ctrl_mods);
        run_bar(&host_ctx, &mut host, vec![egui::Event::PointerMoved(drop_front)], ctrl_mods);
        run_bar(&host_ctx, &mut host, btn(drop_front, false, ctrl_mods), ctrl_mods);

        crate::data_reorder::until(&mut host, &mut guest, |h, g| {
            [h, g].iter().all(|app| {
                app.wb.sheets.len() == 3
                    && app.wb.sheets[0].name == "Sheet1 (2) (2)"
                    && app.wb.sheets[1].name == "Sheet1"
                    && app.wb.sheets[2].name == "Sheet1 (2)"
                    && app.wb.sheets[0].value(0, 1) == Value::Number(6.0)
                    && !app.net.as_ref().unwrap().pending_structure()
            })
        });

        // 3) 工作簿结构保护开启后，访客端 Ctrl+拖拽被拒绝且两端均无副作用
        host.wb.protection = Some(sheetcore::protection::WorkbookProtection {
            lock_structure: true,
            ..Default::default()
        });
        guest.wb.protection = host.wb.protection.clone();
        let locked_out = run_bar(&guest_ctx, &mut guest, Vec::new(), egui::Modifiers::NONE);
        let tab2 = text_rect(&locked_out, "Sheet1 (2)").unwrap().0;
        let drop_far = egui::pos2(tab2.right() + 28.0, tab2.center().y);
        run_bar(&guest_ctx, &mut guest, btn(tab2.center(), true, ctrl_mods), ctrl_mods);
        run_bar(&guest_ctx, &mut guest, vec![egui::Event::PointerMoved(drop_far)], ctrl_mods);
        run_bar(&guest_ctx, &mut guest, btn(drop_far, false, ctrl_mods), ctrl_mods);
        for _ in 0..8 {
            host.poll_net();
            guest.poll_net();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(host.wb.sheets.len(), 3);
        assert_eq!(guest.wb.sheets.len(), 3);
        guest.leave_session();
        host.leave_session();
    }

    #[test]
    fn document_tab_drag_reorders_tracks_active_and_preserves_click_and_close() {
        let _env = crate::test_env::TestEnv::new("doc-tab-drag");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.has_open_workbook = true;
        app.workspace.tabs = vec![TabSlot::Active];
        app.workspace.active_tab = 0;
        app.wb.path = Some(PathBuf::from("Alpha.xlsx"));
        app.open_in_new_tab(PathBuf::new());
        app.wb.path = Some(PathBuf::from("Beta.xlsx"));
        app.open_in_new_tab(PathBuf::new());
        app.wb.path = Some(PathBuf::from("Gamma.xlsx"));
        app.switch_tab(0); // Alpha active
        app.workspace.show_start = false;

        let alpha_uid = app.tab_uid(0).unwrap();
        let beta_uid = app.tab_uid(1).unwrap();
        let gamma_uid = app.tab_uid(2).unwrap();

        let title_frame = |app: &mut SheetApp, events: Vec<egui::Event>| -> egui::FullOutput {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1200.0, 680.0))),
                    events,
                    ..Default::default()
                },
                |ctx| app.draw_wps_title_bar(ctx),
            )
        };
        let tab_titles = |app: &SheetApp| (0..app.workspace.tabs.len()).map(|i| app.tab_title(i)).collect::<Vec<_>>();
        let tab_center = |uid: u64| ctx.read_response(egui::Id::new(("wps_doctab", uid))).unwrap().rect.center();
        let settle = |app: &mut SheetApp| {
            for _ in 0..20 {
                title_frame(app, Vec::new());
            }
        };

        title_frame(&mut app, Vec::new());
        assert_eq!(tab_titles(&app), ["Alpha.xlsx", "Beta.xlsx", "Gamma.xlsx"]);
        assert_eq!(app.workspace.active_tab, 0);

        // 1. 拖动当前活动标签 Alpha 越过 Beta 和 Gamma → [Beta, Gamma, Alpha]，active_tab 同步跟随至 2
        let a = tab_center(alpha_uid);
        let g = tab_center(gamma_uid);
        let beta_before_x = tab_center(beta_uid).x;
        title_frame(&mut app, button_event(a, true));
        title_frame(&mut app, vec![egui::Event::PointerMoved(a + Vec2::new(10.0, 0.0))]);
        title_frame(&mut app, vec![egui::Event::PointerMoved(g + Vec2::new(20.0, 0.0))]);
        title_frame(&mut app, button_event(g + Vec2::new(20.0, 0.0), false));
        assert_eq!(tab_titles(&app), ["Beta.xlsx", "Gamma.xlsx", "Alpha.xlsx"]);
        assert_eq!(app.workspace.active_tab, 2);
        assert_eq!(app.tab_uid(app.workspace.active_tab), Some(alpha_uid));
        assert_eq!(app.doc_uid, alpha_uid);
        // 兄弟标签 Beta 在松手后应先平滑滑向左侧新槽位，再完整落位
        let beta_mid_x = tab_center(beta_uid).x;
        settle(&mut app);
        let beta_final_x = tab_center(beta_uid).x;
        assert!(
            beta_final_x < beta_before_x - 20.0 && beta_mid_x >= beta_final_x - 1.0,
            "Beta should smoothly glide left into slot 0: before={beta_before_x}, mid={beta_mid_x}, final={beta_final_x}"
        );

        // 2. 拖动非活动标签 Beta 到最右侧 → [Gamma, Alpha, Beta]，active_tab 自动左移为 1 且不切换当前文档
        let b = tab_center(beta_uid);
        let a_right = tab_center(alpha_uid);
        title_frame(&mut app, button_event(b, true));
        title_frame(&mut app, vec![egui::Event::PointerMoved(b + Vec2::new(10.0, 0.0))]);
        title_frame(&mut app, vec![egui::Event::PointerMoved(a_right + Vec2::new(20.0, 0.0))]);
        title_frame(&mut app, button_event(a_right + Vec2::new(20.0, 0.0), false));
        assert_eq!(tab_titles(&app), ["Gamma.xlsx", "Alpha.xlsx", "Beta.xlsx"]);
        assert_eq!(app.workspace.active_tab, 1);
        assert_eq!(app.doc_uid, alpha_uid);

        // 3. 拖动过程中按 Esc 取消，恢复拖动前的顺序
        settle(&mut app);
        let b2 = tab_center(beta_uid);
        let g2 = tab_center(gamma_uid);
        title_frame(&mut app, button_event(b2, true));
        title_frame(&mut app, vec![egui::Event::PointerMoved(b2 - Vec2::new(10.0, 0.0))]);
        title_frame(&mut app, vec![egui::Event::PointerMoved(g2 - Vec2::new(10.0, 0.0))]);
        assert_eq!(tab_titles(&app), ["Beta.xlsx", "Gamma.xlsx", "Alpha.xlsx"]);
        title_frame(
            &mut app,
            vec![egui::Event::Key {
                key: Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        title_frame(&mut app, button_event(g2 - Vec2::new(10.0, 0.0), false));
        assert_eq!(tab_titles(&app), ["Gamma.xlsx", "Alpha.xlsx", "Beta.xlsx"]);
        assert_eq!(app.workspace.active_tab, 1);

        // 4. 短按点击非活动标签正常切换，不误触发拖动
        settle(&mut app);
        let g_click = tab_center(gamma_uid);
        title_frame(&mut app, button_event(g_click, true));
        title_frame(&mut app, button_event(g_click, false));
        assert_eq!(app.workspace.active_tab, 0);
        assert_eq!(app.doc_uid, gamma_uid);
        assert_eq!(tab_titles(&app), ["Gamma.xlsx", "Alpha.xlsx", "Beta.xlsx"]);

        // 5. 点击标签关闭按钮正常关闭对应标签
        settle(&mut app);
        let close_beta = ctx
            .read_response(egui::Id::new(("wps_doctabx", beta_uid)))
            .unwrap()
            .rect
            .center();
        title_frame(&mut app, button_event(close_beta, true));
        title_frame(&mut app, button_event(close_beta, false));
        assert_eq!(tab_titles(&app), ["Gamma.xlsx", "Alpha.xlsx"]);
    }

    #[test]
    fn doc_tab_double_click_inline_renames_untitled_and_respects_ime_escape_and_blur() {
        let _env = crate::test_env::TestEnv::new("doc-tab-inline-rename-untitled");
        crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.has_open_workbook = true;
        app.workspace.show_start = false;
        let uid = app.tab_uid(0).unwrap();

        let mut time = 0.0_f64;
        let double_click_tab = |time: &mut f64,
                                app: &mut SheetApp,
                                target_uid: u64| {
            // Separate user gesture outside egui's 0.5s multi-click sequence window.
            *time += 0.75;
            let pos = ctx
                .read_response(egui::Id::new(("wps_doctab", target_uid)))
                .expect("doc tab response")
                .rect
                .center();
            for events in [
                button_event(pos, true),
                button_event(pos, false),
                button_event(pos, true),
                button_event(pos, false),
            ] {
                *time += 0.05;
                let _ = ctx.run(
                    egui::RawInput {
                        time: Some(*time),
                        screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1200.0, 680.0))),
                        events,
                        ..Default::default()
                    },
                    |ctx| app.draw_wps_title_bar(ctx),
                );
            }
        };
        let title_frame = |time: &mut f64, app: &mut SheetApp, events: Vec<egui::Event>| -> egui::FullOutput {
            *time += 0.05;
            ctx.run(
                egui::RawInput {
                    time: Some(*time),
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1200.0, 680.0))),
                    events,
                    ..Default::default()
                },
                |ctx| app.draw_wps_title_bar(ctx),
            )
        };
        let key_press = |key: Key| {
            vec![
                egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: false,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ]
        };

        title_frame(&mut time, &mut app, Vec::new());
        assert_eq!(app.tab_title(0), "未命名");
        assert!(app.workspace.doc_tab_rename.is_none());

        // 1. Double-click unnamed tab -> enters inline edit with prefilled "未命名" and focus
        double_click_tab(&mut time, &mut app, uid);
        assert!(app.workspace.doc_tab_rename.is_some());
        assert_eq!(app.workspace.doc_tab_rename.as_ref().unwrap().draft, "未命名");
        title_frame(&mut time, &mut app, Vec::new());
        assert!(ctx.wants_keyboard_input());

        // 2. IME Preedit + Enter and IME Commit + Enter must NOT commit prematurely
        let mut preedit = vec![egui::Event::Ime(egui::ImeEvent::Preedit("yinhang".into()))];
        preedit.extend(key_press(Key::Enter));
        title_frame(&mut time, &mut app, preedit);
        assert!(app.workspace.doc_tab_rename.is_some(), "IME preedit Enter must stay in inline edit");
        assert_eq!(app.tab_title(0), "未命名");

        let mut commit_ime = vec![egui::Event::Ime(egui::ImeEvent::Commit("银行日记账".into()))];
        commit_ime.extend(key_press(Key::Enter));
        title_frame(&mut time, &mut app, commit_ime);
        assert!(app.workspace.doc_tab_rename.is_some(), "IME commit Enter must stay in inline edit");
        assert_eq!(app.tab_title(0), "未命名");
        assert_eq!(app.workspace.doc_tab_rename.as_ref().unwrap().draft, "银行日记账");

        // 3. Plain Enter commits draft title, updates tab/workbook title/save stem, surrenders focus
        title_frame(&mut time, &mut app, key_press(Key::Enter));
        assert!(app.workspace.doc_tab_rename.is_none());
        assert_eq!(app.tab_title(0), "银行日记账");
        assert_eq!(app.wb.title(), "银行日记账.xlsx");
        assert_eq!(app.wb.save_file_stem(), "银行日记账");
        assert!(!app.wb.dirty, "renaming an unnamed draft must not mark cells dirty");
        title_frame(&mut time, &mut app, Vec::new());
        assert!(!ctx.wants_keyboard_input());

        // 4. Double-click again -> type new draft -> Esc cancels without changing title
        double_click_tab(&mut time, &mut app, uid);
        title_frame(&mut time, &mut app, Vec::new());
        title_frame(&mut time, &mut app, vec![egui::Event::Text("临时废稿".into())]);
        assert_eq!(app.workspace.doc_tab_rename.as_ref().unwrap().draft, "临时废稿");
        title_frame(&mut time, &mut app, key_press(Key::Escape));
        assert!(app.workspace.doc_tab_rename.is_none());
        assert_eq!(app.tab_title(0), "银行日记账");

        // 5. Double-click again -> invalid chars on Enter keeps editor open with error, Esc exits cleanly
        double_click_tab(&mut time, &mut app, uid);
        title_frame(&mut time, &mut app, Vec::new());
        title_frame(&mut time, &mut app, vec![egui::Event::Text("bad/name".into())]);
        title_frame(&mut time, &mut app, key_press(Key::Enter));
        assert!(app.workspace.doc_tab_rename.is_some());
        assert!(app.workspace.doc_tab_rename.as_ref().unwrap().error.is_some());
        assert_eq!(app.tab_title(0), "银行日记账");
        title_frame(&mut time, &mut app, key_press(Key::Escape));
        assert!(app.workspace.doc_tab_rename.is_none());

        // 6. Double-click again -> type new draft -> click outside commits on blur
        double_click_tab(&mut time, &mut app, uid);
        title_frame(&mut time, &mut app, Vec::new());
        title_frame(&mut time, &mut app, vec![egui::Event::Text("3月日记账".into())]);
        let outside = egui::pos2(600.0, 260.0);
        title_frame(&mut time, &mut app, button_event(outside, true));
        title_frame(&mut time, &mut app, button_event(outside, false));
        assert!(app.workspace.doc_tab_rename.is_none());
        assert_eq!(app.tab_title(0), "3月日记账");
        assert_eq!(app.wb.save_file_stem(), "3月日记账");

        // 7. Double-clicking an inactive tab switches to it and enters inline edit
        app.open_in_new_tab(PathBuf::new());
        let second_uid = app.tab_uid(1).unwrap();
        assert_eq!(app.workspace.active_tab, 1);
        title_frame(&mut time, &mut app, Vec::new());
        double_click_tab(&mut time, &mut app, uid);
        assert_eq!(app.workspace.active_tab, 0);
        assert_eq!(app.workspace.doc_tab_rename.as_ref().map(|r| r.doc_uid), Some(uid));
        assert_eq!(app.workspace.doc_tab_rename.as_ref().unwrap().draft, "3月日记账");
        title_frame(&mut time, &mut app, Vec::new());
        title_frame(&mut time, &mut app, vec![egui::Event::Text("4月总账".into())]);
        title_frame(&mut time, &mut app, key_press(Key::Enter));
        assert_eq!(app.tab_title(0), "4月总账");
        assert_eq!(app.tab_title(1), "未命名");
        assert_eq!(app.tab_uid(1), Some(second_uid));
    }

    #[test]
    fn doc_tab_double_click_renames_saved_file_on_disk_and_blocks_conflicts_and_collab() {
        let env = crate::test_env::TestEnv::new("doc-tab-inline-rename-saved");
        crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
        let orig_path = env.root().join("orig.xlsx");
        let existing_path = env.root().join("existing.xlsx");

        let mut wb1 = sheetcore::Workbook::new_blank();
        wb1.sheet_mut(0).set(
            0,
            0,
            sheetcore::model::Cell {
                value: sheetcore::model::Value::Text("账套原值".into()),
                formula: None,
            },
        );
        sheetcore::xlsx::save_atomic(&orig_path, &wb1).unwrap();

        let mut wb2 = sheetcore::Workbook::new_blank();
        wb2.sheet_mut(0).set(
            0,
            0,
            sheetcore::model::Cell {
                value: sheetcore::model::Value::Text("勿覆盖".into()),
                formula: None,
            },
        );
        sheetcore::xlsx::save_atomic(&existing_path, &wb2).unwrap();
        let existing_bytes_before = std::fs::read(&existing_path).unwrap();

        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.has_open_workbook = true;
        app.workspace.show_start = false;
        app.wb = sheetcore::xlsx::load(&orig_path).unwrap();
        // Simulate an unsaved in-memory edit on the open saved workbook
        app.wb.sheet_mut(0).set(
            0,
            1,
            sheetcore::model::Cell {
                value: sheetcore::model::Value::Number(1234.5),
                formula: None,
            },
        );
        app.wb.dirty = true;
        crate::recent::touch(&orig_path);
        let uid = app.tab_uid(0).unwrap();

        let mut time = 0.0_f64;
        let title_frame = |time: &mut f64, app: &mut SheetApp, events: Vec<egui::Event>| -> egui::FullOutput {
            *time += 0.05;
            ctx.run(
                egui::RawInput {
                    time: Some(*time),
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1200.0, 680.0))),
                    events,
                    ..Default::default()
                },
                |ctx| app.draw_wps_title_bar(ctx),
            )
        };
        let double_click_tab = |time: &mut f64,
                                app: &mut SheetApp,
                                target_uid: u64| {
            *time += 0.75;
            let pos = ctx
                .read_response(egui::Id::new(("wps_doctab", target_uid)))
                .expect("doc tab response")
                .rect
                .center();
            for events in [
                button_event(pos, true),
                button_event(pos, false),
                button_event(pos, true),
                button_event(pos, false),
            ] {
                *time += 0.05;
                let _ = ctx.run(
                    egui::RawInput {
                        time: Some(*time),
                        screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1200.0, 680.0))),
                        events,
                        ..Default::default()
                    },
                    |ctx| app.draw_wps_title_bar(ctx),
                );
            }
        };
        let enter = || {
            vec![
                egui::Event::Key {
                    key: Key::Enter,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::Key {
                    key: Key::Enter,
                    physical_key: None,
                    pressed: false,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ]
        };

        title_frame(&mut time, &mut app, Vec::new());
        assert_eq!(app.tab_title(0), "orig.xlsx");

        // 1. Double-click saved tab pre-fills stem without extension
        double_click_tab(&mut time, &mut app, uid);
        assert_eq!(app.workspace.doc_tab_rename.as_ref().unwrap().draft, "orig");
        title_frame(&mut time, &mut app, Vec::new());

        // 2. Trying to rename to existing file MUST fail without overwriting existing.xlsx
        title_frame(&mut time, &mut app, vec![egui::Event::Text("existing".into())]);
        title_frame(&mut time, &mut app, enter());
        assert!(app.workspace.doc_tab_rename.is_some());
        assert!(app.workspace.doc_tab_rename.as_ref().unwrap().error.is_some());
        assert!(orig_path.is_file());
        assert_eq!(std::fs::read(&existing_path).unwrap(), existing_bytes_before);
        assert_eq!(app.wb.path.as_deref(), Some(orig_path.as_path()));

        // 3. Rename with dot inside finance stem ("2026.03银行台账") preserves .xlsx and moves file on disk
        app.workspace.doc_tab_rename.as_mut().unwrap().draft = "2026.03银行台账".into();
        title_frame(&mut time, &mut app, enter());
        let renamed_path = env.root().join("2026.03银行台账.xlsx");
        assert!(app.workspace.doc_tab_rename.is_none());
        assert!(!orig_path.exists());
        assert!(renamed_path.is_file());
        assert_eq!(app.tab_title(0), "2026.03银行台账.xlsx");
        assert_eq!(app.wb.path.as_deref(), Some(renamed_path.as_path()));
        assert!(app.wb.dirty, "unsaved cell edits must stay dirty until explicitly saved");
        assert!(
            crate::recent::load().iter().any(|p| p == &renamed_path),
            "recent list must update to renamed path"
        );

        // 4. Subsequent incremental save on the renamed path succeeds and preserves edited cell
        let receipt = sheetcore::xlsx::save_atomic_with_receipt(&renamed_path, &app.wb).unwrap();
        receipt.adopt_document(&mut app.wb, &renamed_path, true);
        let reloaded = sheetcore::xlsx::load(&renamed_path).unwrap();
        assert_eq!(reloaded.sheet(0).value(0, 0), sheetcore::model::Value::Text("账套原值".into()));
        assert_eq!(reloaded.sheet(0).value(0, 1), sheetcore::model::Value::Number(1234.5));

        // 5. Case-only rename works cleanly on Windows NTFS without self-conflict
        let r1 = app.rename_doc_tab_by_uid(uid, "Report").unwrap();
        let report_path = env.root().join("Report.xlsx");
        assert!(matches!(r1, crate::doc_io::tabs::TabRenameOutcome::RenamedFile { .. }));
        assert_eq!(app.wb.path.as_deref(), Some(report_path.as_path()));
        let r2 = app.rename_doc_tab_by_uid(uid, "report").unwrap();
        let report_lower = env.root().join("report.xlsx");
        assert!(matches!(r2, crate::doc_io::tabs::TabRenameOutcome::RenamedFile { .. }));
        assert_eq!(app.wb.path.as_deref(), Some(report_lower.as_path()));
        assert!(report_lower.is_file());

        // 6. While loading/saving or collaborating, double-click refuses without opening editor
        app.tasks.open_path = Some(report_lower.clone());
        title_frame(&mut time, &mut app, Vec::new());
        double_click_tab(&mut time, &mut app, uid);
        assert!(app.workspace.doc_tab_rename.is_none());
        assert!(app.status.contains("正在加载或重算"), "unexpected status: {}", app.status);
        app.tasks.open_path = None;

        app.doc.collab.room_lost = true;
        title_frame(&mut time, &mut app, Vec::new());
        double_click_tab(&mut time, &mut app, uid);
        assert!(app.workspace.doc_tab_rename.is_none());
        assert!(app.status.contains("协作"), "unexpected status: {}", app.status);
    }

    #[test]
    fn doc_tab_double_click_rename_keeps_accesskit_focus_valid_for_unnamed_and_saved_tabs() {
        struct NoopHandler;
        impl accesskit_consumer::TreeChangeHandler for NoopHandler {
            fn node_added(&mut self, _node: &accesskit_consumer::Node) {}
            fn node_updated(
                &mut self,
                _old_node: &accesskit_consumer::Node,
                _new_node: &accesskit_consumer::Node,
            ) {
            }
            fn focus_moved(
                &mut self,
                _old_node: Option<&accesskit_consumer::Node>,
                _new_node: Option<&accesskit_consumer::Node>,
            ) {
            }
            fn node_removed(&mut self, _node: &accesskit_consumer::Node) {}
        }

        let env = crate::test_env::TestEnv::new("doc-tab-inline-rename-accesskit");
        crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
        let saved_path = env.root().join("ledger.xlsx");
        let wb_disk = sheetcore::Workbook::new_blank();
        sheetcore::xlsx::save_atomic(&saved_path, &wb_disk).unwrap();

        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.has_open_workbook = true;
        app.workspace.show_start = false;
        let unnamed_uid = app.tab_uid(0).unwrap();

        struct AkDriver<'a> {
            ctx: &'a egui::Context,
            tree: Option<accesskit_consumer::Tree>,
            handler: NoopHandler,
            updates: usize,
            time: f64,
        }
        impl AkDriver<'_> {
            fn frame(&mut self, app: &mut SheetApp, events: Vec<egui::Event>) -> egui::FullOutput {
                self.time += 0.05;
                let out = self.ctx.run(
                    egui::RawInput {
                        time: Some(self.time),
                        screen_rect: Some(Rect::from_min_size(
                            egui::Pos2::ZERO,
                            Vec2::new(1200.0, 680.0),
                        )),
                        events,
                        ..Default::default()
                    },
                    |ctx| app.draw_wps_title_bar(ctx),
                );
                let upd = out
                    .platform_output
                    .accesskit_update
                    .clone()
                    .expect("AccessKit TreeUpdate expected on every frame");
                self.updates += 1;
                match self.tree.as_mut() {
                    None => self.tree = Some(accesskit_consumer::Tree::new(upd, true)),
                    Some(tree) => tree.update_and_process_changes(upd, &mut self.handler),
                }
                out
            }

            fn double_click_tab(&mut self, app: &mut SheetApp, target_uid: u64) {
                self.time += 0.75;
                let pos = self
                    .ctx
                    .read_response(egui::Id::new(("wps_doctab", target_uid)))
                    .expect("doc tab response")
                    .rect
                    .center();
                for events in [
                    button_event(pos, true),
                    button_event(pos, false),
                    button_event(pos, true),
                    button_event(pos, false),
                ] {
                    self.frame(app, events);
                }
            }

            fn focus_role(&self) -> egui::accesskit::Role {
                self.tree
                    .as_ref()
                    .unwrap()
                    .state()
                    .focus()
                    .expect("focused AccessKit node")
                    .role()
            }

            fn focus_label(&self) -> Option<String> {
                self.tree
                    .as_ref()
                    .unwrap()
                    .state()
                    .focus()
                    .expect("focused AccessKit node")
                    .label()
            }
        }

        let key_press = |key: Key| {
            vec![
                egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: false,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ]
        };

        let mut ak = AkDriver {
            ctx: &ctx,
            tree: None,
            handler: NoopHandler,
            updates: 0,
            time: 0.0,
        };

        // 1. Unsaved new workbook tab: double-click -> inline rename -> error retry -> commit -> Esc
        ak.frame(&mut app, Vec::new());
        ak.double_click_tab(&mut app, unnamed_uid);
        assert!(app.workspace.doc_tab_rename.is_some());
        assert_eq!(app.workspace.doc_tab_rename.as_ref().unwrap().draft, "未命名");
        assert!(
            ctx.wants_keyboard_input(),
            "inline rename TextEdit should be rendered and focused immediately"
        );
        let unnamed_edit_id = egui::Id::new(("wps_doctab_rename_input", unnamed_uid));
        assert!(ctx.memory(|m| m.has_focus(unnamed_edit_id)));
        assert_eq!(ak.focus_role(), egui::accesskit::Role::TextInput);
        assert_eq!(ak.focus_label().as_deref(), Some("编辑工作簿名称"));

        // Invalid name keeps inline editor open with focus still valid in AccessKit.
        ak.frame(&mut app, vec![egui::Event::Text("bad/name".into())]);
        ak.frame(&mut app, key_press(Key::Enter));
        assert!(app.workspace.doc_tab_rename.as_ref().is_some_and(|r| r.error.is_some()));
        assert!(ctx.memory(|m| m.has_focus(unnamed_edit_id)));
        assert_eq!(ak.focus_role(), egui::accesskit::Role::TextInput);

        // Escape cancels cleanly without leaving dangling focus.
        ak.frame(&mut app, key_press(Key::Escape));
        assert!(app.workspace.doc_tab_rename.is_none());
        assert_eq!(app.tab_title(0), "未命名");

        // Double-click again -> type new draft title -> Enter commits cleanly.
        ak.double_click_tab(&mut app, unnamed_uid);
        ak.frame(&mut app, vec![egui::Event::Text("草稿月报".into())]);
        ak.frame(&mut app, key_press(Key::Enter));
        assert!(app.workspace.doc_tab_rename.is_none());
        assert_eq!(app.tab_title(0), "草稿月报");

        // 2. Existing local saved file tab (second tab): double-click -> rename on disk -> blur commit
        app.open_in_new_tab(PathBuf::new());
        app.wb = sheetcore::xlsx::load(&saved_path).unwrap();
        let saved_uid = app.tab_uid(1).unwrap();
        assert_eq!(app.workspace.active_tab, 1);
        ak.frame(&mut app, Vec::new());
        assert_eq!(app.tab_title(1), "ledger.xlsx");

        ak.double_click_tab(&mut app, saved_uid);
        assert!(app.workspace.doc_tab_rename.is_some());
        assert_eq!(app.workspace.doc_tab_rename.as_ref().unwrap().draft, "ledger");
        let saved_edit_id = egui::Id::new(("wps_doctab_rename_input", saved_uid));
        assert!(ctx.memory(|m| m.has_focus(saved_edit_id)));
        assert_eq!(ak.focus_role(), egui::accesskit::Role::TextInput);

        ak.frame(&mut app, vec![egui::Event::Text("总账2026".into())]);
        ak.frame(&mut app, key_press(Key::Enter));
        let renamed_path = env.root().join("总账2026.xlsx");
        assert!(app.workspace.doc_tab_rename.is_none());
        assert!(!saved_path.exists());
        assert!(renamed_path.is_file());
        assert_eq!(app.tab_title(1), "总账2026.xlsx");

        // 3. Double-clicking an inactive tab switches and opens inline rename without AccessKit panic.
        ak.double_click_tab(&mut app, unnamed_uid);
        assert_eq!(app.workspace.active_tab, 0);
        assert_eq!(
            app.workspace.doc_tab_rename.as_ref().map(|r| r.doc_uid),
            Some(unnamed_uid)
        );
        assert!(ctx.memory(|m| m.has_focus(unnamed_edit_id)));
        assert_eq!(ak.focus_role(), egui::accesskit::Role::TextInput);
        let outside = egui::pos2(600.0, 260.0);
        ak.frame(&mut app, button_event(outside, true));
        ak.frame(&mut app, button_event(outside, false));
        assert!(app.workspace.doc_tab_rename.is_none());

        // 4. Full-frame eframe::App::update: active cell edit -> double-click tab -> rename -> narrow-window cancel
        let mut ef_frame = eframe::Frame::_new_kittest();
        let mut run_full_ak = |ak: &mut AkDriver<'_>,
                               app: &mut SheetApp,
                               width: f32,
                               events: Vec<egui::Event>| {
            ak.time += 0.05;
            let out = ak.ctx.run(
                egui::RawInput {
                    time: Some(ak.time),
                    screen_rect: Some(Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(width, 720.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ctx| eframe::App::update(app, ctx, &mut ef_frame),
            );
            let upd = out
                .platform_output
                .accesskit_update
                .clone()
                .expect("AccessKit TreeUpdate expected on full frame");
            ak.updates += 1;
            match ak.tree.as_mut() {
                None => ak.tree = Some(accesskit_consumer::Tree::new(upd, true)),
                Some(tree) => tree.update_and_process_changes(upd, &mut ak.handler),
            }
        };

        app.begin_edit_at(Some("42".into()), crate::EditSpot::Grid);
        run_full_ak(&mut ak, &mut app, 1280.0, Vec::new());
        assert!(app.editing.is_some());

        ak.time += 0.75;
        let full_tab_pos = ctx
            .read_response(egui::Id::new(("wps_doctab", unnamed_uid)))
            .expect("doc tab response in full frame")
            .rect
            .center();
        for events in [
            button_event(full_tab_pos, true),
            button_event(full_tab_pos, false),
            button_event(full_tab_pos, true),
            button_event(full_tab_pos, false),
        ] {
            run_full_ak(&mut ak, &mut app, 1280.0, events);
        }
        assert!(app.editing.is_none(), "double-clicking tab commits pending cell edit");
        assert!(app.workspace.doc_tab_rename.is_some());
        assert!(ctx.memory(|m| m.has_focus(unnamed_edit_id)));
        assert_eq!(ak.focus_role(), egui::accesskit::Role::TextInput);
        run_full_ak(&mut ak, &mut app, 1280.0, vec![egui::Event::Text("全帧月报".into())]);
        run_full_ak(&mut ak, &mut app, 1280.0, key_press(Key::Enter));
        assert!(app.workspace.doc_tab_rename.is_none());
        assert_eq!(app.tab_title(0), "全帧月报");

        // Re-open inline rename then shrink window so tabs cannot render -> cleanly cancels & surrenders focus.
        ak.time += 0.75;
        let full_tab_pos = ctx
            .read_response(egui::Id::new(("wps_doctab", unnamed_uid)))
            .expect("doc tab response in full frame")
            .rect
            .center();
        for events in [
            button_event(full_tab_pos, true),
            button_event(full_tab_pos, false),
            button_event(full_tab_pos, true),
            button_event(full_tab_pos, false),
        ] {
            run_full_ak(&mut ak, &mut app, 1280.0, events);
        }
        assert!(app.workspace.doc_tab_rename.is_some());
        run_full_ak(&mut ak, &mut app, 260.0, Vec::new());
        assert!(app.workspace.doc_tab_rename.is_none());
        assert!(!ctx.memory(|m| m.has_focus(unnamed_edit_id)));
        assert!(ak.updates >= 30);
    }

    #[test]
    fn spring_animation_glides_smoothly_and_converges() {
        let mut x = 0.0f32;
        let mut v = 0.0f32;
        let target = 120.0f32;
        let mut samples = Vec::new();
        for _ in 0..45 {
            ui_kit::anim_spring_step(&mut x, &mut v, target, 0.016, TAB_SPRING_OMEGA, TAB_SPRING_ZETA);
            samples.push(x);
        }
        assert!(samples[0] > 0.0 && samples[0] < target * 0.35, "should ease out smoothly: {:?}", &samples[..5]);
        assert!(samples[2] > samples[0], "should accelerate smoothly toward target: {:?}", &samples[..5]);
        assert!((x - target).abs() < 0.01, "spring should converge cleanly to target, got {x}");
        // Same-timestamp multi-pass (`dt == 0.0`) must hold position instead of snapping mid-flight.
        let mut mid_x = 40.0f32;
        let mut mid_v = 120.0f32;
        assert!(ui_kit::anim_spring_step(&mut mid_x, &mut mid_v, target, 0.0, TAB_SPRING_OMEGA, TAB_SPRING_ZETA));
        assert_eq!(mid_x, 40.0);
    }

    #[test]
    fn notice_banner_keeps_action_button_inside_narrow_viewport() {
        let _env = crate::test_env::TestEnv::new("notice-banner-narrow");
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.new_document();
        app.workspace.show_start = false;
        app.set_notice(crate::NoticeBanner {
            level: crate::NoticeLevel::Warn,
            title: "已暂停自动读取目录外外部链接".into(),
            detail: "此工作簿包含指向当前项目目录之外的外部链接。默认仅显示内嵌缓存值；确认来源可信后再启用自动更新。".into(),
            actions: vec![("信任并更新外部链接".into(), crate::NoticeAction::TrustExternalLinks)],
            tag: Some("xlink_trust"),
            target_doc_uid: Some(app.doc_uid),
        });
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(640.0, 400.0));
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| app.draw_notice_banner(ctx),
        );
        let (btn_rect, _, _) = text_rect(&out, "信任并更新外部链接")
            .expect("action button must remain rendered on narrow viewport");
        let close_rect = out
            .platform_output
            .accesskit_update
            .as_ref()
            .and_then(|u| {
                u.nodes.iter().map(|(_, n)| n).find(|n| {
                    n.role() == egui::accesskit::Role::Button && n.label() == Some("关闭提示")
                })
            })
            .and_then(|n| n.bounds())
            .map(|b| {
                Rect::from_min_max(
                    egui::pos2(b.x0 as f32, b.y0 as f32),
                    egui::pos2(b.x1 as f32, b.y1 as f32),
                )
            })
            .expect("dismiss icon button must remain rendered on narrow viewport");
        assert!(
            btn_rect.right() <= screen.right() && btn_rect.left() >= screen.left(),
            "action button clipped off-screen: {btn_rect:?} vs {screen:?}"
        );
        assert!(
            close_rect.right() <= screen.right() && close_rect.left() >= btn_rect.right(),
            "dismiss button should sit cleanly to the right of action button: {close_rect:?} vs {btn_rect:?}"
        );
        // 点击矢量关闭按钮应立即关闭提示横幅，确保窄屏下可交互且不被遮挡。
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                events: button_event(close_rect.center(), true),
                ..Default::default()
            },
            |ctx| app.draw_notice_banner(ctx),
        );
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                events: button_event(close_rect.center(), false),
                ..Default::default()
            },
            |ctx| app.draw_notice_banner(ctx),
        );
        assert!(
            app.doc.load.notice.is_none(),
            "clicking dismiss icon button on narrow viewport must clear the notice banner"
        );
    }

    #[test]
    fn color_palette_hover_emits_live_preview_and_unhover_expires_without_mutation() {
        let _env = crate::test_env::TestEnv::new("wps-color-popup-live-preview");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = SheetApp::new_with_context(&ctx, None);
        let orig_dirty = app.wb.dirty;
        let orig_gen = app.doc_gen;
        let orig_style = app.current_style();
        assert!(!app.undo.can_undo());

        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1024.0, 720.0));
        let mut t = 0.0_f64;
        let mut draw_popup = |app: &mut SheetApp, events: Vec<egui::Event>| {
            t += 0.25;
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    time: Some(t),
                    events,
                    ..Default::default()
                },
                |ctx| app.draw_wps_color_popup(ctx),
            )
        };

        // 1) Fill color popup: open & hover a swatch, then hover "No Fill", then unhover
        let find_swatch_center = |out: &egui::FullOutput, target: Color32| -> Option<egui::Pos2> {
            fn walk(shape: &egui::Shape, target: Color32) -> Option<egui::Pos2> {
                match shape {
                    egui::Shape::Rect(r) if r.fill == target && r.rect.width() <= 20.0 && r.rect.height() <= 20.0 => {
                        Some(r.rect.center())
                    }
                    egui::Shape::Vec(v) => v.iter().find_map(|s| walk(s, target)),
                    _ => None,
                }
            }
            out.shapes.iter().find_map(|s| walk(&s.shape, target))
        };

        app.chrome.color_popup_pos = Some(egui::pos2(60.0, 80.0));
        app.chrome.color_popup = Some(false);
        let _ = draw_popup(&mut app, vec![]);
        let out = draw_popup(&mut app, vec![]);
        let red_rgb = WPS_STANDARD_COLORS[1]; // [255, 0, 0]
        let red_col = Color32::from_rgb(red_rgb[0], red_rgb[1], red_rgb[2]);
        let red_center = find_swatch_center(&out, red_col)
            .expect("standard red swatch must be painted");

        let _ = draw_popup(&mut app, vec![egui::Event::PointerMoved(red_center)]);
        let prev = active_live_style_preview(&ctx).expect("hovering fill swatch must emit LiveStylePreview");
        assert_eq!(prev.fill, Some(red_rgb));
        assert!(!prev.clear_fill);

        // Hover "No Fill" / "无填充颜色" reset button
        let reset_label = crate::i18n::pick("无填充颜色", "No Fill");
        let (reset_rect, _, _) = text_rect(&out, reset_label).expect("reset row visible");
        let _ = draw_popup(&mut app, vec![egui::Event::PointerMoved(reset_rect.center())]);
        let clear_prev = active_live_style_preview(&ctx).expect("hovering No Fill must emit clear_fill preview");
        assert!(clear_prev.clear_fill);
        assert_eq!(clear_prev.fill, None);

        // Move pointer away -> auto-expires once stale by >1 pass
        let _ = draw_popup(&mut app, vec![egui::Event::PointerMoved(egui::pos2(900.0, 650.0))]);
        let _ = draw_popup(&mut app, vec![egui::Event::PointerMoved(egui::pos2(900.0, 650.0))]);
        assert!(active_live_style_preview(&ctx).is_none(), "unhovering color popup must expire preview");

        // 2) Font color popup: hover blue swatch -> font_color preview
        app.chrome.color_popup = Some(true);
        let _ = draw_popup(&mut app, vec![]);
        let fout = draw_popup(&mut app, vec![]);
        let blue_rgb = WPS_STANDARD_COLORS[7]; // [0, 112, 192]
        let blue_col = Color32::from_rgb(blue_rgb[0], blue_rgb[1], blue_rgb[2]);
        let blue_center = find_swatch_center(&fout, blue_col)
            .expect("standard blue swatch must be painted");
        let _ = draw_popup(&mut app, vec![egui::Event::PointerMoved(blue_center)]);
        let fprev = active_live_style_preview(&ctx).expect("hovering font swatch must emit font_color preview");
        assert_eq!(fprev.font_color, Some(blue_rgb));
        assert_eq!(fprev.fill, None);

        // Custom picker lives in a separate area below the parent palette.
        ctx.data_mut(|d| {
            d.insert_temp(egui::Id::new("wps_color_custom_rgb"), true);
            d.insert_temp(egui::Id::new("wps_color_custom_val"), [12u8, 34, 56]);
        });
        let _ = draw_popup(&mut app, vec![]);
        let out = draw_popup(&mut app, vec![]);
        let swatch = out.shapes.iter().find_map(|s| match &s.shape {
            egui::Shape::Rect(r) if r.fill == Color32::from_rgb(12, 34, 56) => Some(r.rect.center()),
            _ => None,
        }).expect("custom swatch visible");
        for events in pointer_click_events(swatch, egui::PointerButton::Primary) {
            let _ = draw_popup(&mut app, events);
        }
        let _ = draw_popup(&mut app, vec![]);
        assert!(ctx.memory(|m| m.any_popup_open()));
        for events in pointer_click_events(swatch + egui::vec2(60.0, 110.0), egui::PointerButton::Primary) {
            let _ = draw_popup(&mut app, events);
        }
        assert_eq!(app.chrome.color_popup, Some(true));
        assert!(ctx.memory(|m| m.any_popup_open()));
        let _ = draw_popup(&mut app, key_tap(Key::Escape));
        assert_eq!(app.chrome.color_popup, Some(true));
        assert!(!ctx.memory(|m| m.any_popup_open()));

        // Zero mutation invariant
        assert_eq!(app.wb.dirty, orig_dirty);
        assert_eq!(app.doc_gen, orig_gen);
        assert_eq!(app.current_style(), orig_style);
        assert!(!app.undo.can_undo());
    }

    #[test]
    fn mica_title_bar_preserves_opaque_fallback_and_high_contrast_invariance() {
        let _env = crate::test_env::TestEnv::new("wps-titlebar-mica");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = SheetApp::new_with_context(&ctx, None);
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1280.0, 720.0));

        // Pure palette helper invariants across all 4 themes
        for theme in crate::theme::AppTheme::ALL {
            let pal = crate::theme::palette_for(theme);
            let opaque_bg = title_bar_bg_for_mica(pal, false);
            assert_eq!(opaque_bg, pal.title_bg, "mica=false must return exact opaque title_bg for {theme:?}");
            assert_eq!(opaque_bg.a(), 255);

            let mica_bg = title_bar_bg_for_mica(pal, true);
            let mica_hov = title_bar_hover_for_mica(pal, true);
            if theme == crate::theme::AppTheme::HighContrast {
                assert_eq!(mica_bg, pal.title_bg, "HighContrast must stay strictly opaque even with Mica");
                assert_eq!(mica_bg.a(), 255);
                assert_eq!(mica_hov.a(), 255);
            } else {
                assert!(
                    mica_bg.a() > 0 && mica_bg.a() < 255,
                    "{theme:?} Mica titlebar should be translucent, got alpha={}",
                    mica_bg.a()
                );
                assert!(
                    mica_hov.a() > 0 && mica_hov.a() < 255,
                    "{theme:?} Mica titlebar hover should be translucent, got alpha={}",
                    mica_hov.a()
                );
            }
        }

        // Render verification through draw_title_bar_with_mica
        let has_fill = |out: &egui::FullOutput, want: Color32| {
            out.shapes.iter().any(|s| matches!(&s.shape, egui::Shape::Rect(r) if r.fill == want && r.rect.height() >= 30.0))
        };

        for theme in [
            crate::theme::AppTheme::Light,
            crate::theme::AppTheme::Dark,
            crate::theme::AppTheme::HighContrast,
        ] {
            crate::theme::apply_app_theme(&ctx, theme);
            let pal = crate::theme::palette();

            let out_opaque = ctx.run(
                egui::RawInput { screen_rect: Some(screen), ..Default::default() },
                |ctx| app.draw_title_bar_with_mica(ctx, false),
            );
            assert!(
                has_fill(&out_opaque, pal.title_bg),
                "{theme:?} opaque titlebar must paint exact pal.title_bg"
            );
            assert!(!is_title_bar_mica_active(&ctx), "draw_title_bar_with_mica must restore previous ctx state");

            let out_mica = ctx.run(
                egui::RawInput { screen_rect: Some(screen), ..Default::default() },
                |ctx| app.draw_title_bar_with_mica(ctx, true),
            );
            let expected = title_bar_bg_for_mica(pal, true);
            assert!(
                has_fill(&out_mica, expected),
                "{theme:?} Mica titlebar must paint title_bar_bg_for_mica(pal, true)"
            );
            assert!(!is_title_bar_mica_active(&ctx), "draw_title_bar_with_mica must restore previous ctx state");
        }
        crate::theme::apply_app_theme(&ctx, crate::theme::AppTheme::Light);
    }

    fn pointer_click_events(pos: egui::Pos2, button: egui::PointerButton) -> [Vec<egui::Event>; 2] {
        [
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    pressed: true,
                    button,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    pressed: false,
                    button,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        ]
    }

    fn key_tap(key: Key) -> Vec<egui::Event> {
        vec![
            egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::Key {
                key,
                physical_key: None,
                pressed: false,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            },
        ]
    }

    fn find_menu_text_center(out: &egui::FullOutput, label: &str) -> Option<egui::Pos2> {
        out.shapes.iter().find_map(|clipped| match &clipped.shape {
            egui::Shape::Text(t) if t.galley.job.text == label && t.pos.y >= ui_kit::TITLE_H => {
                Some(Rect::from_min_size(t.pos, t.galley.size()).center())
            }
            _ => None,
        })
    }

    fn copied_text(out: &egui::FullOutput) -> Option<String> {
        out.platform_output.commands.iter().find_map(|c| match c {
            egui::OutputCommand::CopyText(s) => Some(s.clone()),
            _ => None,
        })
    }

    #[test]
    fn doc_tab_right_click_opens_wps_menu_supports_keyboard_submenus_copy_rename_and_strip_menu() {
        let env = crate::test_env::TestEnv::new("doc-tab-ctx-menu-ux");
        env.sc("SC_AUTO_SHARE", "0");
        crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);

        let alpha_path = env.root().join("Alpha.xlsx");
        let beta_path = env.root().join("Beta.xlsx");
        sheetcore::xlsx::save_atomic(&alpha_path, &sheetcore::Workbook::new_blank()).unwrap();
        sheetcore::xlsx::save_atomic(&beta_path, &sheetcore::Workbook::new_blank()).unwrap();

        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.has_open_workbook = true;
        app.workspace.show_start = false;
        app.wb = sheetcore::xlsx::load(&alpha_path).unwrap();
        let alpha_uid = app.tab_uid(0).unwrap();
        app.open_in_new_tab(PathBuf::new());
        app.wb = sheetcore::xlsx::load(&beta_path).unwrap();
        let beta_uid = app.tab_uid(1).unwrap();
        app.open_in_new_tab(PathBuf::new());
        let untitled_uid = app.tab_uid(2).unwrap();
        assert_eq!(app.workspace.active_tab, 2);

        let mut t = 0.0_f64;
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1280.0, 720.0));
        let mut ef_frame = eframe::Frame::_new_kittest();
        let mut run_full = |app: &mut SheetApp, events: Vec<egui::Event>| -> egui::FullOutput {
            t += 0.05;
            ctx.run(
                egui::RawInput {
                    time: Some(t),
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| eframe::App::update(app, ctx, &mut ef_frame),
            )
        };
        let right_click = |run: &mut dyn FnMut(&mut SheetApp, Vec<egui::Event>) -> egui::FullOutput,
                           app: &mut SheetApp,
                           pos: egui::Pos2|
         -> egui::FullOutput {
            let [down, up] = pointer_click_events(pos, egui::PointerButton::Secondary);
            let _ = run(app, down);
            let _ = run(app, up);
            run(app, vec![])
        };
        let left_click = |run: &mut dyn FnMut(&mut SheetApp, Vec<egui::Event>) -> egui::FullOutput,
                          app: &mut SheetApp,
                          pos: egui::Pos2|
         -> egui::FullOutput {
            let [down, up] = pointer_click_events(pos, egui::PointerButton::Primary);
            let _ = run(app, down);
            run(app, up)
        };

        let _ = run_full(&mut app, vec![]);
        let _ = run_full(&mut app, vec![]);

        // 1. Right-click inactive saved tab Alpha -> opens menu with AccessKit MenuItems, copy path works without switching active tab or leaking click to grid
        app.sel = (0, 0);
        let alpha_pos = ctx.read_response(egui::Id::new(("wps_doctab", alpha_uid))).unwrap().rect.center();
        let menu_out = right_click(&mut run_full, &mut app, alpha_pos);
        assert_eq!(
            app.workspace.doc_tab_menu.as_ref().map(|m| m.target),
            Some(crate::doc_tab_menu::DocTabMenuTarget::Tab(alpha_uid))
        );
        let ak = menu_out.platform_output.accesskit_update.as_ref().expect("AccessKit update");
        assert!(
            ak.nodes.iter().any(|(_, n)| n.role() == egui::accesskit::Role::MenuItem && n.label() == Some("复制文件路径")),
            "AccessKit should expose Copy File Path menu item"
        );
        let copy_path_pos = find_menu_text_center(&menu_out, "复制文件路径").expect("Copy File Path row visible");
        let click_out = left_click(&mut run_full, &mut app, copy_path_pos);
        assert!(app.workspace.doc_tab_menu.is_none());
        assert_eq!(copied_text(&click_out), Some(alpha_path.display().to_string()));
        assert_eq!(app.workspace.active_tab, 2, "copying path from inactive tab should not switch active tab");
        assert_eq!(app.sel, (0, 0), "clicking menu item over grid must not leak click into cells");

        // 2. Right-click untitled tab -> copy file name works, copy file path disabled
        let untitled_pos = ctx.read_response(egui::Id::new(("wps_doctab", untitled_uid))).unwrap().rect.center();
        let u_out = right_click(&mut run_full, &mut app, untitled_pos);
        assert_eq!(
            app.workspace.doc_tab_menu.as_ref().map(|m| m.target),
            Some(crate::doc_tab_menu::DocTabMenuTarget::Tab(untitled_uid)),
            "right-clicking untitled tab should open its context menu (untitled_pos={untitled_pos:?}, status={:?})",
            app.status
        );
        let snap_u = app.build_doc_tab_menu_snapshot(crate::doc_tab_menu::DocTabMenuTarget::Tab(untitled_uid));
        assert!(!snap_u.has_path);
        let copy_name_pos = find_menu_text_center(&u_out, "复制文件名").expect("Copy File Name visible");
        let name_out = left_click(&mut run_full, &mut app, copy_name_pos);
        assert_eq!(copied_text(&name_out).as_deref(), Some("未命名"));

        // 3. Right-click Beta -> keyboard navigation opens cascading submenu "导出与更多", Esc closes submenu first, second Esc closes root
        let beta_pos = ctx.read_response(egui::Id::new(("wps_doctab", beta_uid))).unwrap().rect.center();
        let _ = right_click(&mut run_full, &mut app, beta_pos);
        let snap_b = app.build_doc_tab_menu_snapshot(crate::doc_tab_menu::DocTabMenuTarget::Tab(beta_uid));
        let rows_b = crate::doc_tab_menu::build_doc_tab_menu_rows(&snap_b);
        let export_idx = rows_b
            .iter()
            .position(|r| r.label == "导出与更多")
            .expect("Export & More submenu row");
        app.workspace.doc_tab_menu.as_mut().unwrap().key = export_idx;
        let sub_out = run_full(&mut app, key_tap(Key::ArrowRight));
        assert_eq!(app.workspace.doc_tab_menu.as_ref().and_then(|m| m.sub), Some(export_idx));
        assert!(find_menu_text_center(&sub_out, "复制所在文件夹路径").is_some());
        assert!(find_menu_text_center(&sub_out, "文档信息与属性…").is_some());
        let _ = run_full(&mut app, key_tap(Key::Escape));
        assert!(app.workspace.doc_tab_menu.is_some(), "first Esc closes submenu only");
        assert!(app.workspace.doc_tab_menu.as_ref().unwrap().sub.is_none());
        let _ = run_full(&mut app, key_tap(Key::Escape));
        assert!(app.workspace.doc_tab_menu.is_none(), "second Esc closes root menu");

        // 4. Right-click Alpha -> click "重命名" activates Alpha and enters inline rename cleanly with AccessKit focus
        let alpha_pos2 = ctx.read_response(egui::Id::new(("wps_doctab", alpha_uid))).unwrap().rect.center();
        let ren_menu = right_click(&mut run_full, &mut app, alpha_pos2);
        let ren_pos = find_menu_text_center(&ren_menu, "重命名").expect("Rename row visible");
        let _ = left_click(&mut run_full, &mut app, ren_pos);
        assert_eq!(app.workspace.active_tab, 0);
        assert_eq!(app.workspace.doc_tab_rename.as_ref().map(|r| r.doc_uid), Some(alpha_uid));
        assert_eq!(app.workspace.doc_tab_rename.as_ref().unwrap().draft, "Alpha");
        let _ = run_full(&mut app, key_tap(Key::Escape));
        assert!(app.workspace.doc_tab_rename.is_none());

        // 5. Right-click empty tab strip -> opens Strip menu, outside click dismisses immediately
        let strip_pos = ctx.read_response(egui::Id::new("title_drag")).unwrap().rect.center();
        let strip_out = right_click(&mut run_full, &mut app, strip_pos);
        assert_eq!(
            app.workspace.doc_tab_menu.as_ref().map(|m| m.target),
            Some(crate::doc_tab_menu::DocTabMenuTarget::Strip)
        );
        assert!(find_menu_text_center(&strip_out, "新建空白标签页").is_some());
        assert!(find_menu_text_center(&strip_out, "关闭全部标签页").is_some());
        let _ = left_click(&mut run_full, &mut app, egui::pos2(900.0, 500.0));
        assert!(app.workspace.doc_tab_menu.is_none(), "clicking outside strip menu must dismiss immediately");
    }

    #[test]
    fn doc_tab_pin_protects_batch_close_respects_drag_boundary_and_middle_click() {
        let _env = crate::test_env::TestEnv::new("doc-tab-pin-batch-close");
        crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.has_open_workbook = true;
        app.workspace.show_start = false;
        app.wb.draft_title = Some("A".into());
        let _uid_a = app.tab_uid(0).unwrap();
        app.open_in_new_tab(PathBuf::new());
        app.wb.draft_title = Some("B".into());
        let uid_b = app.tab_uid(1).unwrap();
        app.open_in_new_tab(PathBuf::new());
        app.wb.draft_title = Some("C".into());
        let uid_c = app.tab_uid(2).unwrap();
        app.open_in_new_tab(PathBuf::new());
        app.wb.draft_title = Some("D".into());
        let uid_d = app.tab_uid(3).unwrap();
        app.switch_tab(2); // C active

        let mut t = 0.0_f64;
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1280.0, 720.0));
        let mut draw = |app: &mut SheetApp, events: Vec<egui::Event>| -> egui::FullOutput {
            t += 0.05;
            ctx.run(
                egui::RawInput {
                    time: Some(t),
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| app.draw_wps_title_bar(ctx),
            )
        };
        let tab_names = |app: &SheetApp| (0..app.workspace.tabs.len()).map(|i| app.tab_title(i)).collect::<Vec<_>>();
        let tab_pos = |uid: u64| ctx.read_response(egui::Id::new(("wps_doctab", uid))).unwrap().rect.center();

        let _ = draw(&mut app, vec![]);
        assert_eq!(tab_names(&app), ["A", "B", "C", "D"]);

        // 1. Right-click C -> Pin Tab -> moves C to index 0, hides close ×, keeps C active
        let [rd, ru] = pointer_click_events(tab_pos(uid_c), egui::PointerButton::Secondary);
        let _ = draw(&mut app, rd);
        let _ = draw(&mut app, ru);
        let m_out = draw(&mut app, vec![]);
        let pin_pos = find_menu_text_center(&m_out, "固定标签页").expect("Pin Tab row");
        let [ld, lu] = pointer_click_events(pin_pos, egui::PointerButton::Primary);
        let _ = draw(&mut app, ld);
        let _ = draw(&mut app, lu);
        let _ = draw(&mut app, vec![]);
        let _ = draw(&mut app, vec![]);
        assert_eq!(tab_names(&app), ["C", "A", "B", "D"]);
        assert!(app.is_doc_tab_pinned(uid_c));
        assert_eq!(app.workspace.active_tab, 0);
        assert_eq!(app.doc_uid, uid_c);
        assert!(ctx.read_response(egui::Id::new(("wps_doctabx", uid_c))).is_none(), "pinned tab hides close button");

        // 2. Middle-click pinned C is ignored; middle-click unpinned D closes D
        for _ in 0..10 { let _ = draw(&mut app, vec![]); }
        let [mc_d, mc_u] = pointer_click_events(tab_pos(uid_c), egui::PointerButton::Middle);
        let _ = draw(&mut app, mc_d);
        let _ = draw(&mut app, mc_u);
        assert_eq!(tab_names(&app), ["C", "A", "B", "D"], "middle-click must not close pinned tab");

        let [md_d, md_u] = pointer_click_events(tab_pos(uid_d), egui::PointerButton::Middle);
        let _ = draw(&mut app, md_d);
        let _ = draw(&mut app, md_u);
        assert_eq!(tab_names(&app), ["C", "A", "B"], "middle-click closes unpinned tab");

        // 3. Reordering unpinned B to slot 0 clamps behind pinned prefix -> [C, B, A]
        assert!(app.move_tab(2, 0));
        assert_eq!(tab_names(&app), ["C", "B", "A"], "unpinned tab cannot cross ahead of pinned tab");
        assert!(!app.move_tab(0, 2), "single pinned tab cannot move into unpinned region");

        // 4. New Blank Tab right of B inserts at index 2 -> [C, B, 未命名, A]
        app.open_new_tab_right_of(uid_b);
        let new_uid = app.doc_uid;
        assert_eq!(tab_names(&app), ["C", "B", "未命名", "A"]);

        // 5. Close Tabs to the Left of 未命名 closes B while protecting pinned C -> [C, 未命名, A]
        app.request_close_tabs_batch(crate::doc_io::tabs::BatchCloseKind::Left(new_uid));
        assert_eq!(tab_names(&app), ["C", "未命名", "A"]);

        // 6. Close Tabs to the Right of 未命名 closes A -> [C, 未命名]
        app.request_close_tabs_batch(crate::doc_io::tabs::BatchCloseKind::Right(new_uid));
        assert_eq!(tab_names(&app), ["C", "未命名"]);

        // 7. Close Other Tabs keeping A2 closes 未命名 while protecting pinned C
        app.open_in_new_tab(PathBuf::new());
        app.wb.draft_title = Some("F".into());
        let uid_f = app.tab_uid(app.workspace.active_tab).unwrap();
        assert_eq!(tab_names(&app), ["C", "未命名", "F"]);
        app.request_close_tabs_batch(crate::doc_io::tabs::BatchCloseKind::Other(uid_f));
        assert_eq!(tab_names(&app), ["C", "F"]);

        // 8. Close All Tabs closes unpinned F while protecting pinned C -> [C]
        app.request_close_tabs_batch(crate::doc_io::tabs::BatchCloseKind::All);
        assert_eq!(tab_names(&app), ["C"]);
        assert!(app.is_doc_tab_pinned(uid_c));

        // 9. Unpin C restores normal close button
        assert!(!app.toggle_pin_doc_tab(uid_c));
        assert!(!app.is_doc_tab_pinned(uid_c));
        let _ = draw(&mut app, vec![]);
        assert!(ctx.read_response(egui::Id::new(("wps_doctabx", uid_c))).is_some());
    }

    #[test]
    fn doc_tab_batch_close_prompts_dirty_tabs_sequentially_and_cancel_aborts_queue() {
        let env = crate::test_env::TestEnv::new("doc-tab-batch-dirty-queue");
        env.sc("SC_AUTO_SHARE", "0");
        crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.has_open_workbook = true;
        app.workspace.show_start = false;
        app.wb.draft_title = Some("Keep".into());
        let uid_keep = app.tab_uid(0).unwrap();

        app.open_in_new_tab(PathBuf::new());
        app.wb.draft_title = Some("Dirty1".into());
        app.wb.dirty = true;
        let uid_d1 = app.tab_uid(1).unwrap();

        app.open_in_new_tab(PathBuf::new());
        app.wb.draft_title = Some("CleanMid".into());
        let _uid_clean = app.tab_uid(2).unwrap();

        app.open_in_new_tab(PathBuf::new());
        app.wb.draft_title = Some("Dirty2".into());
        app.wb.dirty = true;
        let uid_d2 = app.tab_uid(3).unwrap();

        // Batch close others keeping Keep -> switches to Keep first, pauses at Dirty1
        app.request_close_tabs_batch(crate::doc_io::tabs::BatchCloseKind::Other(uid_keep));
        assert_eq!(app.doc_uid, uid_keep);
        assert_eq!(app.workspace.tab_close_confirm, Some(uid_d1));
        assert_eq!(app.workspace.tabs.len(), 4);

        // Click "不保存" for Dirty1 in confirmation dialog
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1024.0, 680.0));
        let _ = ctx.run(egui::RawInput { screen_rect: Some(screen), ..Default::default() }, |ctx| {
            app.tab_close_confirm_dialog(ctx);
        });
        let out1 = ctx.run(egui::RawInput { screen_rect: Some(screen), ..Default::default() }, |ctx| {
            app.tab_close_confirm_dialog(ctx);
        });
        let dont_save_pos = text_rect(&out1, "不保存").expect("Don't Save button").0.center();
        for ev in pointer_click_events(dont_save_pos, egui::PointerButton::Primary) {
            let _ = ctx.run(
                egui::RawInput { screen_rect: Some(screen), events: ev, ..Default::default() },
                |ctx| app.tab_close_confirm_dialog(ctx),
            );
        }
        assert!(app.find_tab_by_uid(uid_d1).is_none(), "Dirty1 closed after Don't Save");
        assert!(app.workspace.tab_close_confirm.is_none());

        // Advance queue -> CleanMid closes automatically and pauses on Dirty2
        crate::doc_io::save::advance_save_and_exit(&mut *app, &ctx);
        assert_eq!(app.workspace.tabs.len(), 2, "CleanMid should have closed automatically");
        assert_eq!(app.workspace.tab_close_confirm, Some(uid_d2));

        // Press Escape to cancel Dirty2 -> aborts remaining batch close cleanly, Dirty2 stays open
        let _ = ctx.run(
            egui::RawInput { screen_rect: Some(screen), events: key_tap(Key::Escape), ..Default::default() },
            |ctx| app.tab_close_confirm_dialog(ctx),
        );
        assert!(app.workspace.tab_close_confirm.is_none());
        assert!(app.workspace.batch_close_queue.is_empty());
        assert!(app.find_tab_by_uid(uid_d2).is_some(), "cancelling must keep Dirty2 open");
    }

    #[test]
    fn doc_tab_reopen_closed_ctrl_shift_t_save_all_and_reload_from_disk() {
        let env = crate::test_env::TestEnv::new("doc-tab-reopen-saveall-reload");
        env.sc("SC_AUTO_SHARE", "0");
        crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);

        let path_a = env.root().join("BookA.xlsx");
        let path_b = env.root().join("BookB.xlsx");
        let mut wb_a = sheetcore::Workbook::new_blank();
        wb_a.sheet_mut(0).set(0, 0, sheetcore::model::Cell { value: sheetcore::model::Value::Text("orig_a".into()), formula: None });
        sheetcore::xlsx::save_atomic(&path_a, &wb_a).unwrap();
        let mut wb_b = sheetcore::Workbook::new_blank();
        wb_b.sheet_mut(0).set(0, 0, sheetcore::model::Cell { value: sheetcore::model::Value::Text("orig_b".into()), formula: None });
        sheetcore::xlsx::save_atomic(&path_b, &wb_b).unwrap();

        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.has_open_workbook = true;
        app.workspace.show_start = false;
        app.wb = sheetcore::xlsx::load(&path_a).unwrap();
        app.wb.sheet_mut(0).set(0, 0, sheetcore::model::Cell { value: sheetcore::model::Value::Text("edited_a".into()), formula: None });
        app.wb.dirty = true;
        let uid_a = app.tab_uid(0).unwrap();

        app.open_in_new_tab(PathBuf::new());
        app.wb = sheetcore::xlsx::load(&path_b).unwrap();
        app.wb.sheet_mut(0).set(0, 0, sheetcore::model::Cell { value: sheetcore::model::Value::Text("edited_b".into()), formula: None });
        app.wb.dirty = true;
        let uid_b = app.tab_uid(1).unwrap();

        // 1. Save All persists both active and parked dirty workbooks asynchronously
        app.save_all_open_tabs();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while app.has_pending_save() && std::time::Instant::now() < deadline {
            app.poll_save();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        app.poll_save();
        assert!(!app.has_pending_save(), "all background saves should finish");
        assert_eq!(app.doc_uid, uid_b, "Save All preserves original active tab");
        assert!(!app.wb.dirty);
        assert_eq!(
            sheetcore::xlsx::load(&path_a).unwrap().sheet(0).value(0, 0),
            sheetcore::model::Value::Text("edited_a".into())
        );
        assert_eq!(
            sheetcore::xlsx::load(&path_b).unwrap().sheet(0).value(0, 0),
            sheetcore::model::Value::Text("edited_b".into())
        );

        // 2. Close BookB -> recorded in recently_closed_tabs -> ReopenClosedTab (Ctrl+Shift+T) restores it
        let idx_b = app.find_tab_by_uid(uid_b).unwrap();
        app.request_close_tab(idx_b);
        assert_eq!(app.workspace.tabs.len(), 1);
        assert_eq!(app.doc_uid, uid_a);
        assert_eq!(app.workspace.recently_closed_tabs.back(), Some(&path_b));
        assert!(app.command_enabled("ReopenClosedTab"));
        assert!(app.command_exec("ReopenClosedTab", &ctx));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while app.tasks.open_rx.is_some() && std::time::Instant::now() < deadline {
            app.poll_open();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        app.poll_open();
        assert_eq!(app.workspace.tabs.len(), 2);
        assert_eq!(app.wb.path.as_deref(), Some(path_b.as_path()));
        assert_eq!(app.wb.sheet(0).value(0, 0), sheetcore::model::Value::Text("edited_b".into()));
        let reopened_b_uid = app.doc_uid;

        // 3. Externally update BookB on disk -> Reload from Disk picks up the updated content
        let mut wb_b2 = sheetcore::Workbook::new_blank();
        wb_b2.sheet_mut(0).set(0, 0, sheetcore::model::Cell { value: sheetcore::model::Value::Text("disk_updated".into()), formula: None });
        sheetcore::xlsx::save_atomic(&path_b, &wb_b2).unwrap();
        assert!(app.reload_doc_tab_from_disk(reopened_b_uid));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while app.tasks.open_rx.is_some() && std::time::Instant::now() < deadline {
            app.poll_open();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        app.poll_open();
        assert_eq!(app.wb.sheet(0).value(0, 0), sheetcore::model::Value::Text("disk_updated".into()));

        // 4. Reload refuses when workbook has unsaved edits; Open in Independent Window binds to target uid
        app.wb.dirty = true;
        assert!(!app.reload_doc_tab_from_disk(app.doc_uid));
        assert!(app.status.contains("未保存"));
        app.exec_doc_tab_menu_action(
            crate::doc_tab_menu::DocTabMenuTarget::Tab(app.doc_uid),
            crate::doc_tab_menu::DocTabMenuAction::OpenInIndependentWindow,
            &ctx,
        );
        assert_eq!(app.workspace.workbook_windows.len(), 1);
    }
}

impl SheetApp {
    /// WPS 轻量级「文件」下拉菜单（点「文件」弹出，不遮挡整窗；含文档信息入口进 Backstage）
    pub(crate) fn draw_file_menu(&mut self, ctx: &egui::Context) {
        let pass_id = egui::Id::new("wps_file_menu_pass");
        let sub_id = egui::Id::new("wps_file_menu_sub");
        let sub_leave_id = egui::Id::new("wps_file_menu_sub_leave");
        let sel_id = egui::Id::new("wps_file_menu_sel");
        if !self.chrome.file_menu_open {
            clear_popup_pass(ctx, pass_id);
            ctx.data_mut(|d| {
                d.remove_temp::<u8>(sub_id);
                d.remove_temp::<f64>(sub_leave_id);
                d.remove_temp::<Option<usize>>(sel_id);
            });
            return;
        }

        let screen = ctx.screen_rect();
        let anchor = self
            .chrome.file_menu_anchor
            .unwrap_or_else(|| egui::pos2(screen.left() + 12.0, ui_kit::TITLE_H + ui_kit::TAB_H));
        let menu_w = 256.0;
        let pos = egui::pos2(
            anchor.x.clamp(screen.left() + 4.0, (screen.right() - menu_w - 8.0).max(4.0)),
            anchor.y.clamp(screen.top() + 4.0, (screen.bottom() - 56.0).max(screen.top() + 4.0)),
        );
        let avail_h = (screen.bottom() - pos.y - 60.0).max(160.0);

        let mut act: Option<FileMenuAction> = None;
        let mut active_sub = ctx.data_mut(|d| d.get_temp::<u8>(sub_id).unwrap_or(0));
        let mut kb_sel = ctx.data_mut(|d| d.get_temp::<Option<usize>>(sel_id).unwrap_or(None));
        let mut rects = Vec::new();
        let mut sub_anchor_y = pos.y + 42.0;

        let has_resign = self.wb.document_signature_source.is_some();
        let item_count = if has_resign { 24usize } else { 23usize };
        let (k_down, k_up, k_right, k_left, k_enter) = ctx.input_mut(|i| {
            (
                i.consume_key(egui::Modifiers::NONE, Key::ArrowDown),
                i.consume_key(egui::Modifiers::NONE, Key::ArrowUp),
                i.consume_key(egui::Modifiers::NONE, Key::ArrowRight),
                i.consume_key(egui::Modifiers::NONE, Key::ArrowLeft),
                i.consume_key(egui::Modifiers::NONE, Key::Enter),
            )
        });
        if k_down {
            kb_sel = Some(kb_sel.map_or(0, |k| (k + 1) % item_count));
        } else if k_up {
            kb_sel = Some(kb_sel.map_or(item_count - 1, |k| (k + item_count - 1) % item_count));
        }
        if k_left && active_sub == 2 {
            active_sub = 0;
        }
        if k_right && kb_sel == Some(3) {
            active_sub = 2;
        }

        let pal = crate::theme::palette();
        let menu_id = egui::Id::new("wps_file_menu");
        let menu_enter = ui_kit::anim_enter(ctx, menu_id);
        let now_t = ctx.input(|i| i.time);
        let mut rec_row_hovered = false;
        let mut other_row_hovered = false;
        let mut row_idx = 0usize;
        let kb_cell = std::cell::Cell::new(kb_sel);
        let main_resp = egui::Area::new(menu_id)
            .order(egui::Order::Foreground)
            .fixed_pos(egui::pos2(pos.x, pos.y + (1.0 - menu_enter) * 3.0))
            .default_size(Vec2::new(menu_w, avail_h))
            .show(ctx, |ui| {
                scrollable_file_menu(ui, menu_w, avail_h, |ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(0.0, 1.0);
                        ui_kit::style_list_scrollbar(ui);

                        let mut row = |ui: &mut egui::Ui,
                                       icon: Icon,
                                       label: &str,
                                       shortcut: &str,
                                       has_sub: bool,
                                       sub_on: bool|
                         -> egui::Response {
                            let my_idx = row_idx;
                            row_idx += 1;
                            let is_kb = kb_cell.get() == Some(my_idx);
                            let (r, resp) = ui.allocate_exact_size(
                                Vec2::new(ui.available_width(), 24.0),
                                Sense::click(),
                            );
                            if resp.hovered() {
                                kb_cell.set(None);
                            }
                            let hov_t = ui_kit::anim_hover(ui.ctx(), resp.id.with("fm_hov"), resp.hovered() || sub_on || is_kb);
                            let bg = if resp.is_pointer_button_down_on() {
                                pal.pressed
                            } else {
                                ui_kit::lerp_color(Color32::TRANSPARENT, pal.hover, hov_t)
                            };
                            if bg != Color32::TRANSPARENT {
                                ui.painter().rect_filled(r, f32::from(crate::tokens::surface::CONTROL_R), bg);
                            }
                            ui_icons::draw_mono(
                                ui.painter(),
                                Rect::from_center_size(egui::pos2(r.left() + 14.0, r.center().y), Vec2::splat(15.0)),
                                icon,
                                pal.text,
                            );
                            let sc_w = if !shortcut.is_empty() {
                                let sc_g = ui.painter().layout_no_wrap(
                                    shortcut.to_owned(),
                                    FontId::proportional(11.0),
                                    pal.text_weak,
                                );
                                let w = sc_g.size().x + 14.0;
                                let spos = Align2::RIGHT_CENTER
                                    .anchor_size(egui::pos2(r.right() - 10.0, r.center().y), sc_g.size())
                                    .min;
                                ui.painter().galley(spos, sc_g, pal.text_weak);
                                w
                            } else if has_sub {
                                ui_kit::caret_right(
                                    ui,
                                    egui::pos2(r.right() - 10.0, r.center().y),
                                    pal.text_weak,
                                );
                                20.0
                            } else {
                                10.0
                            };
                            let label_max_w = (r.width() - 32.0 - sc_w).max(20.0);
                            let mut job = egui::text::LayoutJob::simple_singleline(
                                label.to_owned(),
                                FontId::proportional(ui_kit::T_BODY),
                                pal.text,
                            );
                            job.wrap = egui::text::TextWrapping::truncate_at_width(label_max_w);
                            let lg = ui.painter().layout_job(job);
                            let clipped = lg.elided;
                            let lpos = Align2::LEFT_CENTER
                                .anchor_size(egui::pos2(r.left() + 30.0, r.center().y), lg.size())
                                .min;
                            ui.painter_at(r).galley(lpos, lg, pal.text);
                            ui_kit::focus_ring(ui, &resp, r, f32::from(crate::tokens::surface::CONTROL_R));
                            ui_kit::a11y_role(&resp, label, egui::accesskit::Role::MenuItem, None);
                            if clipped {
                                resp.on_hover_text(label)
                            } else {
                                resp
                            }
                        };

                        let mut emit = |resp: &egui::Response, idx_check: usize, action: FileMenuAction| {
                            if resp.hovered() {
                                other_row_hovered = true;
                            }
                            if resp.clicked() || (k_enter && kb_cell.get() == Some(idx_check)) {
                                act = Some(action);
                            }
                        };

                        let r0 = row(ui, Icon::NewFile, crate::i18n::pick("新建空白工作簿", "New Blank Workbook"), "Ctrl+N", false, false);
                        emit(&r0, 0, FileMenuAction::NewBlank);
                        let r_nw = row(ui, Icon::NewFile, crate::i18n::pick("新建窗口", "New Window"), "", false, false);
                        emit(&r_nw, 1, FileMenuAction::NewWindow);
                        let r1 = row(ui, Icon::Open, crate::i18n::pick("打开…", "Open…"), "Ctrl+O", false, false);
                        emit(&r1, 2, FileMenuAction::Open);
                        let rec_r = row(ui, Icon::FolderPlus, crate::i18n::pick("最近打开", "Open Recent"), "", true, active_sub == 2);
                        sub_anchor_y = rec_r.rect.top().max(ui.clip_rect().top());
                        if rec_r.hovered() || rec_r.clicked() || (k_enter && kb_cell.get() == Some(3)) {
                            active_sub = 2;
                            rec_row_hovered = true;
                        }

                        menu_sep_line(ui);

                        let mut cur_i = 4usize;
                        let r_save = row(ui, Icon::Save, crate::i18n::pick("保存", "Save"), "Ctrl+S", false, false);
                        emit(&r_save, cur_i, FileMenuAction::Save);
                        cur_i += 1;
                        if has_resign {
                            let r_rs = row(ui, Icon::Save, crate::i18n::pick("保存并重新签名…", "Save & Re-sign…"), "", false, false);
                            emit(&r_rs, cur_i, FileMenuAction::Save);
                            cur_i += 1;
                        }
                        let r_sa = row(ui, Icon::SaveAs, crate::i18n::pick("另存为…", "Save As…"), "F12", false, false);
                        emit(&r_sa, cur_i, FileMenuAction::SaveAs);
                        cur_i += 1;
                        let copy = row(ui, Icon::SaveAs, crate::i18n::pick("保存副本…", "Save a Copy…"), "", false, false)
                            .on_hover_text(crate::i18n::pick(
                                "导出当前内容，继续编辑原工作簿。",
                                "Export the current contents and keep editing the original workbook.",
                            ));
                        emit(&copy, cur_i, FileMenuAction::SaveCopy);
                        cur_i += 1;
                        let orphan_cnt = self.app.recovery_orphans.len();
                        let bc_lbl = if orphan_cnt > 0 {
                            if crate::i18n::is_en() {
                                format!("Backup Center ({orphan_cnt} to recover)…")
                            } else {
                                format!("本地备份中心（待恢复 {orphan_cnt}）…")
                            }
                        } else {
                            crate::i18n::pick("本地备份中心…", "Backup Center…").to_string()
                        };
                        let r_bc = row(ui, Icon::Revision, &bc_lbl, "", false, false);
                        emit(&r_bc, cur_i, FileMenuAction::BackupCenter);
                        cur_i += 1;
                        let r_bn = row(ui, Icon::Save, crate::i18n::pick("立即备份", "Back Up Now"), "", false, false);
                        emit(&r_bn, cur_i, FileMenuAction::BackupNow);
                        cur_i += 1;

                        menu_sep_line(ui);

                        let r_pr = row(ui, Icon::Print, crate::i18n::pick("打印 / 打印预览", "Print / Preview"), "Ctrl+P", false, false);
                        emit(&r_pr, cur_i, FileMenuAction::PrintPreview);
                        cur_i += 1;
                        let r_pdf = row(ui, Icon::PdfExport, crate::i18n::pick("导出为 PDF…", "Export as PDF…"), "", false, false);
                        emit(&r_pdf, cur_i, FileMenuAction::ExportPdf);
                        cur_i += 1;
                        let r_cl = row(
                            ui,
                            Icon::SaveAs,
                            crate::i18n::pick(
                                "导出对外副本（无审计记录）(.xlsx)…",
                                "Export Clean Copy (No Audit) (.xlsx)…",
                            ),
                            "",
                            false,
                            false,
                        );
                        emit(&r_cl, cur_i, FileMenuAction::ExportCleanCopy);
                        cur_i += 1;

                        menu_sep_line(ui);

                        let r_au = row(ui, Icon::Revision, crate::i18n::pick("编辑审计记录…", "Edit Audit Log…"), "", false, false);
                        emit(&r_au, cur_i, FileMenuAction::AuditLog);
                        cur_i += 1;
                        let r_en = row(ui, Icon::Lock, crate::i18n::pick("加密文档", "Encrypt Workbook"), "", false, false);
                        emit(&r_en, cur_i, FileMenuAction::Encrypt);
                        cur_i += 1;
                        let r_pt = row(ui, Icon::Lock, crate::i18n::pick("保护工作表", "Protect Sheet"), "", false, false);
                        emit(&r_pt, cur_i, FileMenuAction::Protect);
                        cur_i += 1;
                        let r_sh = row(ui, Icon::Share, crate::i18n::pick("共享 / 局域网协作", "Share / LAN Collaborate"), "", false, false);
                        emit(&r_sh, cur_i, FileMenuAction::Share);
                        cur_i += 1;

                        menu_sep_line(ui);

                        let r_in = row(ui, Icon::About, crate::i18n::pick("文档信息与属性…", "Workbook Info & Properties…"), "", false, false);
                        emit(&r_in, cur_i, FileMenuAction::BackstageInfo);
                        cur_i += 1;
                        let r_hm = row(ui, Icon::Home, crate::i18n::pick("返回开始主页", "Return to Home"), "", false, false);
                        emit(&r_hm, cur_i, FileMenuAction::GoHome);
                        cur_i += 1;
                        let r_cd = row(ui, Icon::Close, crate::i18n::pick("关闭当前文档", "Close Workbook"), "Ctrl+W", false, false);
                        emit(&r_cd, cur_i, FileMenuAction::CloseDoc);
                        cur_i += 1;

                        menu_sep_line(ui);

                        let r_up = row(ui, Icon::UpdateCheck, crate::i18n::pick("检查更新", "Check for Updates"), "", false, false);
                        emit(&r_up, cur_i, FileMenuAction::CheckUpdate);
                        cur_i += 1;
                        let r_op = row(ui, Icon::Settings, crate::i18n::pick("选项…", "Options…"), "", false, false);
                        emit(&r_op, cur_i, FileMenuAction::Options);
                        cur_i += 1;
                        let r_df = row(ui, Icon::AppDefault, crate::i18n::pick("设为默认电子表格应用", "Set as Default Spreadsheet App"), "", false, false);
                        emit(&r_df, cur_i, FileMenuAction::DefaultApp);
                        cur_i += 1;
                        let r_ex = row(ui, Icon::Close, crate::i18n::pick("退出", "Exit"), "Alt+F4", false, false);
                        emit(&r_ex, cur_i, FileMenuAction::Exit);
                    });
            });
        rects.push(main_resp.response.rect);
        kb_sel = kb_cell.get();

        // 级联子菜单（最近打开：支持固定/取消固定、移除单条与手动清理失效记录 + 220ms 对角线移入宽限）
        let mut sub_hovered = false;
        if active_sub == 2 {
            let sub_w = 340.0;
            let sub_x = if pos.x + menu_w + sub_w + 8.0 <= screen.right() {
                pos.x + menu_w - 2.0
            } else {
                (pos.x - sub_w + 2.0).max(4.0)
            };
            let sub_y = sub_anchor_y.clamp(screen.top() + 4.0, (screen.bottom() - 280.0).max(4.0));
            let sub_avail_h = (screen.bottom() - sub_y - 6.0).max(120.0);
            let rec_entries = self.ensure_recent_cache().to_vec();
            let pal = crate::theme::palette();
            let cascade_id = egui::Id::new("wps_file_menu_cascade");
            let cascade_enter = ui_kit::anim_enter(ctx, cascade_id);
            let sub_resp = egui::Area::new(cascade_id)
                .order(egui::Order::Foreground)
                .fixed_pos(egui::pos2(sub_x, sub_y + (1.0 - cascade_enter) * 3.0))
                .default_size(Vec2::new(sub_w, sub_avail_h))
                .show(ctx, |ui| {
                    scrollable_file_menu(ui, sub_w, sub_avail_h, |ui| {
                            if rec_entries.is_empty() {
                                ui.label(
                                    egui::RichText::new(crate::i18n::pick("暂无最近打开的文件", "No recent files"))
                                        .size(12.0)
                                        .color(pal.text_weak),
                                );
                            } else {
                                ui.spacing_mut().item_spacing.y = 2.0;
                                for (idx, ent) in rec_entries.into_iter().take(12).enumerate() {
                                    let row_w = ui.available_width();
                                    let (row, _) = ui.allocate_exact_size(Vec2::new(row_w, 28.0), Sense::hover());
                                    let rm_btn = Rect::from_center_size(
                                        egui::pos2(row.right() - 14.0, row.center().y),
                                        Vec2::splat(22.0),
                                    );
                                    let pin_btn = Rect::from_center_size(
                                        egui::pos2(row.right() - 38.0, row.center().y),
                                        Vec2::splat(22.0),
                                    );
                                    let open_rect = Rect::from_min_max(
                                        row.min,
                                        egui::pos2((pin_btn.left() - 4.0).max(row.left() + 16.0), row.bottom()),
                                    );
                                    let open_resp = ui.interact(open_rect, ui.id().with(("recent_open", idx)), Sense::click());
                                    let pin_resp = ui.interact(pin_btn, ui.id().with(("recent_pin", idx)), Sense::click());
                                    let rm_resp = ui.interact(rm_btn, ui.id().with(("recent_rm", idx)), Sense::click());
                                    let row_hov = ui_kit::anim_hover(
                                        ui.ctx(),
                                        open_resp.id.with("rec_row_hov"),
                                        open_resp.hovered() || pin_resp.hovered() || rm_resp.hovered(),
                                    );
                                    let row_bg = if open_resp.is_pointer_button_down_on() {
                                        pal.pressed
                                    } else {
                                        ui_kit::lerp_color(Color32::TRANSPARENT, pal.hover, row_hov)
                                    };
                                    if row_bg != Color32::TRANSPARENT {
                                        ui.painter().rect_filled(row, 5.0, row_bg);
                                    }
                                    let label = format!("{}  ({})", ent.name, ent.short_dir);
                                    let text_rect = Rect::from_min_max(
                                        egui::pos2(open_rect.left() + 8.0, open_rect.top()),
                                        egui::pos2((open_rect.right() - 4.0).max(open_rect.left() + 8.0), open_rect.bottom()),
                                    );
                                    let mut job = egui::text::LayoutJob::simple_singleline(
                                        label,
                                        FontId::proportional(ui_kit::T_BODY),
                                        pal.text,
                                    );
                                    job.wrap = egui::text::TextWrapping::truncate_at_width(text_rect.width().max(1.0));
                                    let galley = ui.painter().layout_job(job);
                                    let tpos = Align2::LEFT_CENTER
                                        .anchor_size(egui::pos2(text_rect.left(), text_rect.center().y), galley.size())
                                        .min;
                                    ui.painter_at(text_rect).galley(tpos, galley, pal.text);
                                    ui_kit::focus_ring(ui, &open_resp, open_rect, 4.0);
                                    ui_kit::a11y_name(&open_resp, &ent.name, true, None);
                                    if open_resp.on_hover_text(ent.path.display().to_string()).clicked() {
                                        act = Some(FileMenuAction::OpenPath(ent.path.clone()));
                                    }

                                    let pin_tip = if ent.pinned {
                                        crate::i18n::pick("取消固定", "Unpin")
                                    } else {
                                        crate::i18n::pick("固定到顶部", "Pin to top")
                                    };
                                    let pin_hov = ui_kit::anim_hover(ui.ctx(), pin_resp.id.with("pin_hov"), pin_resp.hovered());
                                    let pin_bg = ui_kit::lerp_color(Color32::TRANSPARENT, pal.pressed, pin_hov);
                                    if pin_bg != Color32::TRANSPARENT {
                                        ui.painter().rect_filled(pin_btn, 4.0, pin_bg);
                                    }
                                    ui_icons::draw_mono(
                                        ui.painter(),
                                        Rect::from_center_size(pin_btn.center(), Vec2::splat(14.0)),
                                        Icon::Pin,
                                        if ent.pinned { pal.accent } else { ui_kit::lerp_color(pal.text_weak, pal.text, pin_hov) },
                                    );
                                    ui_kit::focus_ring(ui, &pin_resp, pin_btn, 4.0);
                                    ui_kit::a11y_name(&pin_resp, pin_tip, true, Some(ent.pinned));
                                    if pin_resp.on_hover_text(pin_tip).clicked() {
                                        act = Some(FileMenuAction::SetRecentPin(ent.path.clone(), !ent.pinned));
                                    }

                                    let rm_hov = ui_kit::anim_hover(ui.ctx(), rm_resp.id.with("rm_hov"), rm_resp.hovered());
                                    let rm_bg = ui_kit::lerp_color(Color32::TRANSPARENT, pal.err_bg, rm_hov);
                                    if rm_bg != Color32::TRANSPARENT {
                                        ui.painter().rect_filled(rm_btn, 4.0, rm_bg);
                                    }
                                    ui_icons::draw_mono(
                                        ui.painter(),
                                        Rect::from_center_size(rm_btn.center(), Vec2::splat(12.0)),
                                        Icon::Close,
                                        ui_kit::lerp_color(pal.text_weak, pal.err_fg, rm_hov),
                                    );
                                    let rm_tip = crate::i18n::pick("从最近列表移除", "Remove from recent");
                                    ui_kit::focus_ring(ui, &rm_resp, rm_btn, 4.0);
                                    ui_kit::a11y_name(&rm_resp, rm_tip, true, None);
                                    if rm_resp.on_hover_text(rm_tip).clicked() {
                                        act = Some(FileMenuAction::RemoveRecent(ent.path.clone()));
                                    }
                                }
                                menu_sep_line(ui);
                                if ui_kit::popup_item(
                                    ui,
                                    crate::i18n::pick("清理已删除的文件记录", "Clean missing entries"),
                                    true,
                                    ui.available_width(),
                                )
                                .clicked()
                                {
                                    act = Some(FileMenuAction::PruneRecent);
                                }
                            }
                        });
                });
            sub_hovered = ctx
                .pointer_hover_pos()
                .is_some_and(|p| sub_resp.response.rect.expand(4.0).contains(p));
            rects.push(sub_resp.response.rect);
        }

        if active_sub == 2 {
            if rec_row_hovered || sub_hovered {
                ctx.data_mut(|d| d.remove_temp::<f64>(sub_leave_id));
            } else if other_row_hovered {
                let leave_t = ctx.data_mut(|d| *d.get_temp_mut_or_insert_with(sub_leave_id, || now_t));
                if now_t - leave_t >= 0.22 {
                    active_sub = 0;
                    ctx.data_mut(|d| d.remove_temp::<f64>(sub_leave_id));
                } else {
                    ctx.request_repaint_after(std::time::Duration::from_millis(40));
                }
            }
        }
        ctx.data_mut(|d| {
            d.insert_temp::<u8>(sub_id, active_sub);
            d.insert_temp::<Option<usize>>(sel_id, kb_sel);
        });

        if let Some(a) = act {
            match a {
                FileMenuAction::SetRecentPin(p, pinned) => {
                    crate::recent::set_existing_pin(&p, pinned);
                    self.app.recent_cache = None;
                    self.app.tree.set_recent(crate::recent::load());
                    return;
                }
                FileMenuAction::RemoveRecent(p) => {
                    crate::recent::forget(&p);
                    self.app.recent_cache = None;
                    self.app.tree.set_recent(crate::recent::load());
                    return;
                }
                FileMenuAction::PruneRecent => {
                    self.start_prune_missing_recent(ctx);
                    return;
                }
                _ => {}
            }
            self.chrome.file_menu_open = false;
            match a {
                FileMenuAction::NewBlank => self.new_document(),
                FileMenuAction::NewWindow => match crate::collab_session::spawn_new_window() {
                    Ok(()) => self.status = "已启动新的独立窗口".into(),
                    Err(e) => self.set_status_warn(e),
                },
                FileMenuAction::Open => self.open_dialog(),
                FileMenuAction::OpenPath(p) => {
                    self.workspace.show_start = false;
                    self.open_any(p);
                }
                FileMenuAction::Save => self.save(false),
                FileMenuAction::SaveAs => self.save(true),
                FileMenuAction::SaveCopy => crate::doc_io::save::save_standalone_copy(self),
                FileMenuAction::BackupCenter => self.open_backup_center(None),
                FileMenuAction::BackupNow => self.trigger_manual_backup_now(String::new()),
                FileMenuAction::PrintPreview => {
                    self.dialogs.page_setup.preview_page = 0;
                    self.dialogs.page_setup.print_preview = true;
                }
                FileMenuAction::ExportPdf => self.export_pdf_dialog(),
                FileMenuAction::ExportCleanCopy => self.export_clean_copy_dialog(),
                FileMenuAction::AuditLog => self.open_audit_panel(),
                FileMenuAction::Encrypt => {
                    self.dialogs.security.enc_dlg = Some(crate::doc_io::dialogs::EncryptDialog::set(self.doc_uid));
                }
                FileMenuAction::Protect => {
                    self.open_protect_sheet_dialog();
                }
                FileMenuAction::Share => {
                    self.dialogs.collab_chart_app.members_open = true;
                }
                FileMenuAction::BackstageInfo => {
                    self.app.backstage = true;
                    self.app.backstage_page = 0;
                }
                FileMenuAction::GoHome => {
                    if self.finish_pending_edit() {
                        self.workspace.show_start = true;
                    }
                }
                FileMenuAction::CloseDoc => {
                    let idx = self.workspace.active_tab;
                    self.request_close_tab(idx);
                }
                FileMenuAction::Options => {
                    self.dialogs.collab_chart_app.options_dlg_open = true;
                }
                FileMenuAction::CheckUpdate => self.check_update(),
                FileMenuAction::DefaultApp => self.register_file_association(true),
                FileMenuAction::Exit => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
                FileMenuAction::SetRecentPin(..)
                | FileMenuAction::RemoveRecent(_)
                | FileMenuAction::PruneRecent => {}
            }
            return;
        }

        if check_outside_dismiss(ctx, pass_id, &rects) {
            self.chrome.file_menu_open = false;
        }
    }

    /// WPS 锚定调色盘：10×6 主题色 + 10 标准色 + 最近使用 + 无填充/自动黑 + 自定义 RGB
    pub(crate) fn draw_wps_color_popup(&mut self, ctx: &egui::Context) {
        let pass_id = egui::Id::new("wps_color_popup_pass");
        let custom_id = egui::Id::new("wps_color_custom_rgb");
        let Some(for_font) = self.chrome.color_popup else {
            clear_popup_pass(ctx, pass_id);
            ctx.data_mut(|d| d.remove_temp::<bool>(custom_id));
            return;
        };

        let screen = ctx.screen_rect();
        let w = 228.0;
        let anchor = self
            .chrome.color_popup_pos
            .unwrap_or_else(|| egui::pos2(screen.center().x - w * 0.5, ui_kit::TITLE_H + ui_kit::RIBBON_H));
        let pos = egui::pos2(
            anchor.x.clamp(screen.left() + 6.0, (screen.right() - w - 8.0).max(6.0)),
            anchor.y.clamp(screen.top() + 6.0, (screen.bottom() - 320.0).max(6.0)),
        );

        let inline_font_edit = for_font && self.is_inline_rich_editing();
        let cur_rgb = if for_font {
            if inline_font_edit {
                let (ist, mixed) = self.ribbon_font_style_and_mixed();
                (!mixed.color).then_some(ist.color)
            } else {
                Some(self.current_style().color)
            }
        } else {
            self.current_style().fill
        };
        let mut clear_clicked = false;
        let mut picked: Option<[u8; 3]> = None;
        let mut hovered_color: Option<ColorPaletteHover> = None;
        let mut picker_rect = None;
        let mut show_custom = ctx.data_mut(|d| d.get_temp::<bool>(custom_id).unwrap_or(false));
        let recent = self.clipboard.recent_colors.clone();

        let pal = crate::theme::palette();
        let color_pop_id = egui::Id::new("wps_color_popup");
        let color_enter = ui_kit::anim_enter(ctx, color_pop_id);
        let area_resp = egui::Area::new(color_pop_id)
            .order(egui::Order::Foreground)
            .fixed_pos(egui::pos2(pos.x, pos.y + (1.0 - color_enter) * 3.0))
            .show(ctx, |ui| {
                ui_kit::popup_frame(ui.style())
                    .shadow(ui_kit::popup_shadow(pal))
                    .inner_margin(egui::Margin::same(10))
                    .show(ui, |ui| {
                        ui.set_width(w - 20.0);
                        let mut on_hover = |ev: ColorPaletteHover| {
                            hovered_color = Some(ev);
                        };
                        paint_wps_color_palette_with_hover(
                            ui,
                            cur_rgb,
                            &recent,
                            Some(if for_font {
                                crate::i18n::pick("自动颜色", "Automatic")
                            } else {
                                crate::i18n::pick("无填充颜色", "No Fill")
                            }),
                            &mut clear_clicked,
                            &mut picked,
                            Some(&mut on_hover),
                        );
                        ui.add_space(6.0);
                        menu_sep_line(ui);
                        if ui_kit::popup_item(
                            ui,
                            if show_custom {
                                crate::i18n::pick("- 收起自定义颜色", "- Hide Custom Color")
                            } else {
                                crate::i18n::pick("+ 更多自定义颜色…", "+ More Custom Colors…")
                            },
                            true,
                            ui.available_width(),
                        )
                        .clicked()
                        {
                            show_custom = !show_custom;
                            ctx.data_mut(|d| d.insert_temp::<bool>(custom_id, show_custom));
                        }
                        if show_custom {
                            let rgb_state_id = egui::Id::new("wps_color_custom_val");
                            let mut cur = ctx.data_mut(|d| {
                                d.get_temp::<[u8; 3]>(rgb_state_id)
                                    .unwrap_or(cur_rgb.unwrap_or([255, 242, 0]))
                            });
                            let mut c32 = Color32::from_rgb(cur[0], cur[1], cur[2]);
                            ui.horizontal(|ui| {
                                ui.label(egui::RichText::new(crate::i18n::pick("自选：", "Custom:")).size(12.0));
                                let (changed, popup_rect) = ui_kit::color_swatch_picker_with_popup(
                                    ui,
                                    "wps_color_custom_picker",
                                    &mut c32,
                                    false,
                                    crate::i18n::pick("自定义颜色", "Custom Color"),
                                );
                                picker_rect = popup_rect;
                                if changed {
                                    cur = [c32.r(), c32.g(), c32.b()];
                                    ctx.data_mut(|d| d.insert_temp::<[u8; 3]>(rgb_state_id, cur));
                                }
                                if ui_kit::compact_button(ui, crate::i18n::pick("应用", "Apply")).clicked() {
                                    picked = Some(cur);
                                }
                            });
                        }
                    });
            });

        if clear_clicked {
            clear_live_style_preview(ctx);
            if for_font {
                self.apply_font_color([0, 0, 0]);
            } else {
                self.apply_fill_color(None);
            }
            self.chrome.color_popup = None;
            return;
        }
        if let Some(rgb) = picked {
            clear_live_style_preview(ctx);
            if for_font {
                self.apply_font_color(rgb);
            } else {
                self.apply_fill_color(Some(rgb));
            }
            self.chrome.color_popup = None;
            return;
        }
        let bounds = [area_resp.response.rect, picker_rect.unwrap_or(Rect::NOTHING)];
        if check_outside_dismiss(ctx, pass_id, &bounds) {
            clear_live_style_preview(ctx);
            self.chrome.color_popup = None;
            if inline_font_edit {
                ctx.input_mut(|i| {
                    i.consume_key(egui::Modifiers::NONE, egui::Key::Escape);
                });
                self.restore_editor_focus_after_popup();
            }
            return;
        }
        if !inline_font_edit {
            sync_color_palette_live_preview(ctx, for_font, hovered_color);
        }
    }

    /// 带显式 Win11 Mica 半透明开关的顶栏绘制入口（供 `frame_pipeline.rs` 直连；
    /// 非 Mica 或高对比模式下严格回退为不透明 `pal.title_bg`）。
    #[allow(dead_code)]
    pub(crate) fn draw_title_bar_with_mica(&mut self, ctx: &egui::Context, mica_active: bool) {
        let prev = is_title_bar_mica_active(ctx);
        set_title_bar_mica_active(ctx, mica_active);
        self.draw_wps_title_bar(ctx);
        set_title_bar_mica_active(ctx, prev);
    }

    /// WPS 38px 第 1 排顶栏：Logo + 单一「⌂ 主页」胶囊 + 文档标签条（+ 新建）+ 命令搜索 + 账户 + 窗口按钮
    pub(crate) fn draw_wps_title_bar(&mut self, ctx: &egui::Context) {
        let pal = crate::theme::palette();
        let is_hc = pal.theme == crate::theme::AppTheme::HighContrast;
        let win_focused = crate::win_chrome::is_window_focused();
        let dim_inactive = !win_focused && !is_hc;
        let mica_active = is_title_bar_mica_active(ctx) && !is_hc;
        let bg = title_bar_bg_for_mica(pal, mica_active);
        let fg = if dim_inactive {
            ui_kit::lerp_color(pal.text, pal.text_weak, 0.58)
        } else {
            pal.text
        };
        let weak_fg = if dim_inactive {
            ui_kit::lerp_color(pal.text_weak, pal.text_muted, 0.45)
        } else {
            pal.text_weak
        };
        let active_tab_bar_col = if dim_inactive {
            pal.card_border
        } else {
            pal.accent
        };
        let hover = title_bar_hover_for_mica(pal, mica_active);
        let tab_hover_fill = if is_hc {
            pal.hover_on_page
        } else if mica_active {
            let [r, g, b, _] = ui_kit::lerp_color(pal.title_bg, pal.page_bg, 0.62).to_srgba_unmultiplied();
            Color32::from_rgba_unmultiplied(r, g, b, 180)
        } else {
            ui_kit::lerp_color(pal.title_bg, pal.page_bg, 0.62)
        };
        let tab_divider_col = match pal.theme.resolve() {
            crate::theme::AppTheme::Light | crate::theme::AppTheme::System => {
                Color32::from_rgb(186, 195, 208)
            }
            crate::theme::AppTheme::EyeCare => Color32::from_rgb(165, 189, 169),
            crate::theme::AppTheme::Dark => Color32::from_rgb(48, 55, 68),
            crate::theme::AppTheme::HighContrast => pal.card_border,
        };
        let chrome_tab_stroke = is_hc.then(|| Stroke::new(1.25_f32, pal.card_border));

        let mut tab_metas = Vec::new();
        if self.workspace.has_open_workbook {
            for i in 0..self.workspace.tabs.len() {
                let uid = self.tab_uid(i).unwrap_or(i as u64);
                let mut title = self.tab_title(i);
                if i == self.workspace.active_tab && self.interaction.selected_sheets.len() > 1 {
                    title.push_str(crate::i18n::pick(" [工作组]", " [Group]"));
                }
                let (state, collab) = match &self.workspace.tabs[i] {
                    TabSlot::Active => (
                        document_state(self.tasks.saving.is_some(), self.editing.is_some(), self.wb.dirty),
                        crate::collab_session::tab_collab_badge(
                            self.net.as_ref(),
                            self.doc.collab.room_lost,
                            self.doc.collab.peers_list.len(),
                        ),
                    ),
                    TabSlot::Parked(d) => (
                        document_state(d.core.tasks.saving.is_some(), false, d.core.wb.dirty),
                        crate::collab_session::tab_collab_badge(
                            d.core.net.as_ref(),
                            d.state.collab.room_lost,
                            d.state.collab.peers_list.len(),
                        ),
                    ),
                };
                let pinned = self.is_doc_tab_pinned(uid);
                tab_metas.push((
                    uid,
                    title,
                    state,
                    !self.workspace.show_start && i == self.workspace.active_tab,
                    collab,
                    pinned,
                ));
            }
        }
        if self.workspace.doc_tab_rename.as_ref().is_some_and(|r| {
            !self.workspace.has_open_workbook
                || self.workspace.show_start
                || self.chrome.dialog_modal
                || self.find_tab_by_uid(r.doc_uid).is_none()
        }) {
            if let Some(r) = self.workspace.doc_tab_rename.take() {
                let edit_id = egui::Id::new(("wps_doctab_rename_input", r.doc_uid));
                ctx.memory_mut(|m| m.surrender_focus(edit_id));
            }
        }
        enum DocTabRenameAction {
            Cancel,
            Commit { keep_open_on_error: bool },
        }
        crate::doc_io::tabs::poll_remote_rename(self, ctx);
        let mut active_rename = self.workspace.doc_tab_rename.take();
        let mut rename_rendered = false;
        let mut rename_action: Option<DocTabRenameAction> = None;
        let mut do_start_rename: Option<(usize, u64)> = None;
        let mut do_switch: Option<usize> = None;
        let mut do_close: Option<usize> = None;
        let mut do_move: Option<(usize, usize)> = None;
        let mut do_open_tab_menu: Option<(crate::doc_tab_menu::DocTabMenuTarget, egui::Pos2)> =
            None;
        let mut tear_out = None;
        let mut new_tab = false;
        let tab_menu_open = self.workspace.doc_tab_menu.is_some();

        egui::TopBottomPanel::top("titlebar")
            .show_separator_line(false)
            .exact_height(ui_kit::TITLE_H)
            .frame(egui::Frame::NONE.fill(bg))
            .show(ctx, |ui| {
                let rect = ui.max_rect();
                let painter = ui.painter().clone();
                if self.workspace.show_start && !self.workspace.has_open_workbook {
                    let rail_w = crate::home_rail_width(rect.width());
                    let canvas_bg = pal.page_bg;
                    painter.rect_filled(
                        Rect::from_min_max(egui::pos2(rect.left() + rail_w, rect.top()), rect.right_bottom()),
                        0.0,
                        canvas_bg,
                    );
                    painter.rect_filled(
                        Rect::from_min_max(egui::pos2(rect.left() + rail_w - 1.0, rect.top()), egui::pos2(rect.left() + rail_w, rect.bottom())),
                        0.0,
                        pal.card_border,
                    );
                }

                // 1. Logo + 「⌂ 主页」页签（只要有已打开工作簿，即使正在浏览主页也始终保留主页与全部文档标签！）
                let logo_cx = if self.workspace.show_start && !self.workspace.has_open_workbook {
                    rect.left() + 31.0
                } else {
                    rect.left() + 20.0
                };
                let ir = Rect::from_center_size(egui::pos2(logo_cx, rect.center().y), Vec2::splat(20.0));
                ui_kit::draw_brand_logo(&painter, ir);

                let mut left_end = rect.left() + 48.0;
                if self.workspace.has_open_workbook {
                    let home_active = self.workspace.show_start;
                    let home_lbl = crate::i18n::pick("主页", "Home");
                    let home_w = if crate::i18n::is_en() { 70.0 } else { 62.0 };
                    let hb = if home_active {
                        Rect::from_min_size(
                            egui::pos2(rect.left() + 38.0, rect.top() + 5.0),
                            Vec2::new(home_w, rect.height() - 5.0),
                        )
                    } else {
                        Rect::from_min_size(
                            egui::pos2(rect.left() + 38.0, rect.center().y - 13.0),
                            Vec2::new(home_w, 26.0),
                        )
                    };
                    let hresp = ui.interact(hb, egui::Id::new("title_home_btn"), Sense::click());
                    ui_kit::a11y_role(&hresp, home_lbl, egui::accesskit::Role::Tab, Some(home_active));
                    let home_hov = ui_kit::anim_hover(ctx, hresp.id.with("hov"), !home_active && hresp.hovered());
                    if home_active {
                        ui_kit::paint_chrome_tab_lifted(&painter, hb, 8.0, 8.0, 0.0, pal.page_bg, chrome_tab_stroke);
                        // 与文档激活标签统一顶部 2px 强调色激活指示线（窗口失焦时退让为柔和边线）
                        painter.hline(
                            (hb.left() + 10.0)..=(hb.right() - 10.0),
                            hb.top() + 1.0,
                            Stroke::new(2.0_f32, active_tab_bar_col),
                        );
                    } else {
                        let hbg = if hresp.is_pointer_button_down_on() {
                            pal.pressed
                        } else {
                            ui_kit::lerp_color(Color32::TRANSPARENT, tab_hover_fill, home_hov)
                        };
                        if hbg != Color32::TRANSPARENT {
                            painter.rect_filled(hb, 7.0, hbg);
                        }
                    }
                    let hic = if home_active {
                        fg
                    } else {
                        ui_kit::lerp_color(weak_fg, fg, home_hov)
                    };
                    let hcy = if home_active { hb.center().y + 0.5 } else { hb.center().y };
                    ui_icons::draw_mono(
                        &painter,
                        Rect::from_center_size(egui::pos2(hb.left() + 16.0, hcy), Vec2::splat(14.0)),
                        Icon::Home,
                        hic,
                    );
                    ui_kit::paint_medium(&painter, egui::pos2(hb.left() + 27.0, hcy), Align2::LEFT_CENTER, home_lbl, ui_kit::T_BODY, hic);
                    ui_kit::focus_ring(ui, &hresp, hb, 7.0);
                    let tip = if home_active {
                        crate::i18n::pick("返回当前已打开的工作簿", "Return to active workbook")
                    } else {
                        crate::i18n::pick(
                            "查看开始主页（当前文档保持打开，可随时点右侧文档标签返回）",
                            "Open Home page (your workbooks stay open in the tabs on the right)",
                        )
                    };
                    if hresp.on_hover_text(tip).clicked() {
                        if home_active {
                            self.workspace.show_start = false;
                        } else if self.finish_pending_edit() {
                            self.workspace.show_start = true;
                        }
                    }
                    left_end = hb.right() + 10.0;
                }

                // 2. 右侧控件尺寸预计算：窗口三键 + 账户 + 搜索框（窄屏折叠为 28×26 图标按钮，不消失）
                let user = &self.app.my_name;
                let acc_limit = if rect.width() >= 1200.0 { 184.0 } else { 140.0 };
                let mut name_job = egui::text::LayoutJob::simple_singleline(user.clone(), FontId::proportional(ui_kit::T_BODY), fg);
                name_job.wrap = egui::text::TextWrapping::truncate_at_width(acc_limit - 36.0);
                let name_galley = painter.layout_job(name_job);
                let acc_w = (36.0 + name_galley.size().x).clamp(84.0, acc_limit);
                let acc = Rect::from_min_size(
                    egui::pos2(rect.right() - 46.0 * 3.0 - acc_w - 12.0, rect.center().y - 12.0),
                    Vec2::new(acc_w, 24.0),
                );
                let show_search = !self.workspace.show_start;
                let compact_search = rect.width() < 960.0;
                let search_w = if compact_search {
                    28.0
                } else {
                    (rect.width() * 0.19).clamp(188.0, 260.0)
                };
                let sx = acc.left() - search_w - 10.0;
                let mut right_limit = if show_search { sx - 10.0 } else { acc.left() - 10.0 };
                if show_search && !self.app.backstage && right_limit - left_end > 165.0
                    && (self.ai.open || self.app.non_ai_sidebar().is_some())
                {
                    let button = Rect::from_center_size(
                        egui::pos2(sx - 21.0, rect.center().y), Vec2::new(28.0, 26.0),
                    );
                    ui_kit::workspace_panels::title_toggle(ui, self.doc_uid, button);
                    right_limit = button.left() - 6.0;
                }

                // 3. Chrome 风格文档标签直接融入第 1 排（支持平滑弹簧拖拽重排与悬浮微动效）
                let mut cur_x = left_end;
                let doc_anim_id = egui::Id::new("wps_doctab_anim_state");
                if self.workspace.has_open_workbook {
                    let (visible, width_limit) = document_tab_layout(tab_metas.len(), self.workspace.active_tab, right_limit - cur_x);
                    let overflow = visible.len() < tab_metas.len();
                    let strip_left = cur_x;

                    struct VisDocTab {
                        slot_idx: usize,
                        uid: u64,
                        title: String,
                        state: Option<&'static str>,
                        state_text: Option<std::sync::Arc<egui::Galley>>,
                        active: bool,
                        collab: crate::collab_session::TabCollabBadge,
                        pinned: bool,
                        galley: std::sync::Arc<egui::Galley>,
                        tw: f32,
                        slot_x: f32,
                    }

                    let mut vis_items: Vec<VisDocTab> = Vec::with_capacity(visible.len());
                    let renaming_uid = active_rename.as_ref().map(|r| r.doc_uid);
                    for i in visible {
                        let (uid, title, state, active, collab, pinned) = &tab_metas[i];
                        let is_renaming = renaming_uid == Some(*uid);
                        let font = if *active { ui_kit::medium_in(ctx, ui_kit::T_BODY) } else { FontId::proportional(ui_kit::T_BODY) };
                        let tc = if *active { pal.text } else { pal.text_weak };
                        let mut job = egui::text::LayoutJob::simple_singleline(title.clone(), font.clone(), tc);
                        let pin_pad = if *pinned { 15.0 } else { 0.0 };
                        let collab_pad = if collab.is_active() { 13.0 } else { 0.0 };
                        let left_badges_pad = pin_pad + collab_pad;
                        // Reserve space for the filename and close button before adding the label.
                        let state_text = if is_renaming {
                            None
                        } else {
                            state.map(|label| painter.layout_no_wrap(
                                label.to_owned(), ui_kit::medium_in(ctx, 11.0), pal.warn_fg,
                            )).filter(|g| width_limit - left_badges_pad - g.size().x >= 114.0)
                        };
                        let base_pad = if *pinned { 24.0 } else { 36.0 };
                        let padding = base_pad + left_badges_pad + match &state_text {
                            Some(g) => g.size().x + 10.0,
                            None if !is_renaming && state.is_some() => 10.0,
                            None => 0.0,
                        };
                        job.wrap = egui::text::TextWrapping::truncate_at_width((width_limit - padding).max(20.0));
                        let galley = painter.layout_job(job);
                        let tw = if is_renaming {
                            let draft_w = active_rename
                                .as_ref()
                                .map(|r| painter.layout_no_wrap(r.draft.clone(), font, tc).size().x)
                                .unwrap_or(0.0);
                            (draft_w + 54.0 + left_badges_pad)
                                .clamp(140.0_f32.min(width_limit), width_limit)
                        } else {
                            (galley.size().x + padding).clamp(DOC_TAB_MIN, width_limit)
                        };
                        vis_items.push(VisDocTab {
                            slot_idx: i,
                            uid: *uid,
                            title: title.clone(),
                            state: *state,
                            state_text,
                            active: *active,
                            collab: *collab,
                            pinned: *pinned,
                            galley,
                            tw,
                            slot_x: cur_x,
                        });
                        cur_x += tw + DOC_TAB_GAP;
                    }
                    let strip_right = if vis_items.is_empty() {
                        strip_left
                    } else {
                        (cur_x - DOC_TAB_GAP).max(strip_left)
                    };

                    let mut anim = ctx.data_mut(|d| {
                        d.get_temp::<DocTabAnimState>(doc_anim_id).unwrap_or_default()
                    });
                    anim.springs.retain(|uid, _| tab_metas.iter().any(|(u, ..)| u == uid));
                    if active_rename.is_some() {
                        anim.dragged_uid = None;
                    }
                    let can_drag = !vis_items.is_empty()
                        && active_rename.is_none()
                        && !self.can_switch_target_for_formula_ref()
                        && self.editor.wiz_pick.is_none();
                    let (pointer_pos, press_origin, primary_down, esc_pressed) = ctx.input(|i| {
                        (
                            i.pointer.interact_pos(),
                            i.pointer.press_origin(),
                            i.pointer.primary_down(),
                            i.key_pressed(Key::Escape),
                        )
                    });

                    // 第一遍：按稳定 `doc_uid` 注册交互区域，识别点击、关闭与拖拽起止
                    struct TabInteract {
                        uid: u64,
                        tr: egui::Response,
                        cr: Option<egui::Response>,
                    }
                    let mut interacts: Vec<TabInteract> = Vec::with_capacity(vis_items.len());
                    let was_dragging = anim.dragged_uid.is_some();
                    for item in &vis_items {
                        let base_x = anim.springs.get(&item.uid).map_or(item.slot_x, |s| s.x);
                        let tab = Rect::from_min_size(egui::pos2(base_x, rect.top() + 5.0), Vec2::new(item.tw, rect.height() - 5.0));
                        let inactive_pill = Rect::from_min_max(
                            egui::pos2(tab.left() + 1.0, rect.top() + 6.0),
                            egui::pos2(tab.right() - 1.0, rect.bottom() - 5.0),
                        );
                        let tab_cy = if item.active { tab.center().y + 0.5 } else { inactive_pill.center().y };
                        let close = Rect::from_center_size(egui::pos2(tab.right() - 13.0, tab_cy), Vec2::splat(20.0));
                        let tab_hit = if item.pinned {
                            tab
                        } else {
                            Rect::from_min_max(tab.min, egui::pos2(close.left() - 2.0, tab.bottom()))
                        };
                        let is_self_renaming = renaming_uid == Some(item.uid);
                        let tab_sense = if is_self_renaming {
                            Sense::hover()
                        } else if can_drag {
                            Sense::click_and_drag()
                        } else {
                            Sense::click()
                        };
                        let tr = ui.interact(tab_hit, egui::Id::new(("wps_doctab", item.uid)), tab_sense);
                        let cr = if item.pinned {
                            None
                        } else {
                            Some(ui.interact(
                                close,
                                egui::Id::new(("wps_doctabx", item.uid)),
                                if was_dragging { Sense::hover() } else { Sense::click() },
                            ))
                        };
                        // egui 在按下鼠标时让输入框失焦，关闭请求要等到松开才发出。
                        // 保留原编辑框的焦点，确保这段时间到达的文本和输入法上屏仍归它处理。
                        if item.active && !self.chrome.dialog_modal && !item.pinned
                            && let Some(ed) = self.editing.as_ref()
                            && self.editor.edit_doc_uid.unwrap_or(self.doc_uid) == item.uid
                            && ((cr.as_ref().is_some_and(|r| r.is_pointer_button_down_on() || r.clicked())
                                && ctx.input(|i| i.pointer.primary_pressed()))
                                || ((tr.is_pointer_button_down_on() || tr.middle_clicked())
                                    && ctx.input(|i| i.pointer.button_pressed(egui::PointerButton::Middle))
                                    && !self.can_switch_target_for_formula_ref()
                                    && self.editor.wiz_pick.is_none()))
                        {
                            let editor = match ed.spot {
                                crate::EditSpot::Grid => "grid_edit",
                                crate::EditSpot::FormulaBar => "fx_edit",
                            };
                            ui_kit::EditField::keep_focus_on_press(ctx, egui::Id::new(editor));
                        }
                        if can_drag && tr.drag_started_by(egui::PointerButton::Primary) {
                            let start_px = press_origin
                                .or_else(|| tr.interact_pointer_pos())
                                .or(pointer_pos)
                                .map_or(base_x + item.tw * 0.5, |p| p.x);
                            let cur_px = pointer_pos.or_else(|| tr.interact_pointer_pos()).map_or(start_px, |p| p.x);
                            let grab = (start_px - base_x).clamp(0.0, item.tw);
                            anim.dragged_uid = Some(item.uid);
                            anim.elevated_uid = Some(item.uid);
                            anim.grab_offset_x = grab;
                            anim.drag_x = (cur_px - grab).clamp(strip_left, (strip_right - item.tw).max(strip_left));
                            anim.origin_idx = item.slot_idx;
                        }
                        interacts.push(TabInteract { uid: item.uid, tr, cr });
                    }

                    // 更新拖拽位置、实时平滑换位（带 2px 滞回避免不等宽抖动）以及松手/Esc 取消
                    if let Some(drag_uid) = anim.dragged_uid {
                        if let Some(cur_vis_pos) = vis_items.iter().position(|it| it.uid == drag_uid) {
                            let drag_stopped = interacts
                                .iter()
                                .find(|it| it.uid == drag_uid)
                                .is_some_and(|it| it.tr.drag_stopped());
                            if esc_pressed {
                                let cur_slot = vis_items[cur_vis_pos].slot_idx;
                                let orig = anim.origin_idx.min(tab_metas.len().saturating_sub(1));
                                if cur_slot != orig {
                                    do_move = Some((cur_slot, orig));
                                    if let Some(target_vis) = vis_items.iter().position(|it| it.slot_idx == orig) {
                                        let moved = vis_items.remove(cur_vis_pos);
                                        vis_items.insert(target_vis, moved);
                                        let mut rx = strip_left;
                                        for it in &mut vis_items {
                                            it.slot_x = rx;
                                            rx += it.tw + DOC_TAB_GAP;
                                        }
                                    }
                                }
                                anim.dragged_uid = None;
                            } else if !primary_down || drag_stopped || !can_drag {
                                if pointer_pos.is_some_and(|p| p.y > rect.bottom() + 22. || p.y < rect.top() - 16.) {
                                    tear_out = Some(drag_uid);
                                }
                                anim.dragged_uid = None;
                            } else {
                                ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
                                let dragged_tw = vis_items[cur_vis_pos].tw;
                                if let Some(p) = pointer_pos {
                                    let max_x = (strip_right - dragged_tw).max(strip_left);
                                    anim.drag_x = (p.x - anim.grab_offset_x).clamp(strip_left, max_x);
                                }
                                anim.springs.insert(drag_uid, TabSpring { x: anim.drag_x, v: 0.0 });
                                const SWAP_HYST: f32 = 2.0;
                                let dragged_pinned = vis_items[cur_vis_pos].pinned;
                                let mut pos = cur_vis_pos;
                                let mut cur_slot_x = vis_items[pos].slot_x;
                                while pos + 1 < vis_items.len() && vis_items[pos + 1].pinned == dragged_pinned {
                                    let step = vis_items[pos + 1].tw + DOC_TAB_GAP;
                                    if anim.drag_x > cur_slot_x + step * 0.5 + SWAP_HYST {
                                        cur_slot_x += step;
                                        pos += 1;
                                    } else {
                                        break;
                                    }
                                }
                                if pos == cur_vis_pos {
                                    while pos > 0 && vis_items[pos - 1].pinned == dragged_pinned {
                                        let step = vis_items[pos - 1].tw + DOC_TAB_GAP;
                                        if anim.drag_x < cur_slot_x - step * 0.5 - SWAP_HYST {
                                            cur_slot_x -= step;
                                            pos -= 1;
                                        } else {
                                            break;
                                        }
                                    }
                                }
                                if pos != cur_vis_pos {
                                    let from_slot = vis_items[cur_vis_pos].slot_idx;
                                    let to_slot = vis_items[pos].slot_idx;
                                    do_move = Some((from_slot, to_slot));
                                    let moved = vis_items.remove(cur_vis_pos);
                                    vis_items.insert(pos, moved);
                                    let mut rx = strip_left;
                                    for it in &mut vis_items {
                                        it.slot_x = rx;
                                        rx += it.tw + DOC_TAB_GAP;
                                    }
                                }
                            }
                        } else {
                            anim.dragged_uid = None;
                        }
                    }

                    // 推进每个标签的阻尼弹簧位置，实现让位与松手落位的自然加减速动效
                    let is_dragging_any = anim.dragged_uid.is_some();
                    let mut any_moving = is_dragging_any;
                    for item in &vis_items {
                        if anim.dragged_uid == Some(item.uid) {
                            anim.springs.insert(item.uid, TabSpring { x: anim.drag_x, v: 0.0 });
                        } else {
                            let sp = anim
                                .springs
                                .entry(item.uid)
                                .or_insert(TabSpring { x: item.slot_x, v: 0.0 });
                            if ui_kit::anim_spring(ctx, &mut sp.x, &mut sp.v, item.slot_x, TAB_SPRING_OMEGA, TAB_SPRING_ZETA) {
                                any_moving = true;
                            }
                        }
                    }

                    // 第二遍：先绘制底层标签（含静默分割线），最后在顶层绘制被拖拽/正在落位的标签
                    let elevated_uid = anim.elevated_uid;
                    let mut elevated_settled = true;
                    let mut prev_inactive_quiet = false;
                    let mut paint_one = |item: &VisDocTab, draw_divider: bool, prev_quiet: bool| -> (bool, f32) {
                        let Some(inter) = interacts.iter().find(|it| it.uid == item.uid) else {
                            return (false, 0.0);
                        };
                        let tr = &inter.tr;
                        let cr = inter.cr.as_ref();
                        let is_self_drag = anim.dragged_uid == Some(item.uid);
                        let lift_t = ui_kit::anim_drag_lift(ctx, egui::Id::new(("wps_doctab_lift", item.uid)), is_self_drag);
                        let visual_x = anim.springs.get(&item.uid).map_or(item.slot_x, |s| s.x);
                        let lift_y = -1.5 * lift_t;
                        let tab = Rect::from_min_size(
                            egui::pos2(visual_x, rect.top() + 5.0 + lift_y),
                            Vec2::new(item.tw, rect.height() - 5.0),
                        );
                        let inactive_pill = Rect::from_min_max(
                            egui::pos2(tab.left() + 1.0, rect.top() + 6.0 + lift_y),
                            egui::pos2(tab.right() - 1.0, rect.bottom() - 5.0 + lift_y),
                        );
                        let tab_cy = if item.active { tab.center().y + 0.5 } else { inactive_pill.center().y };
                        let close = Rect::from_center_size(egui::pos2(tab.right() - 13.0, tab_cy), Vec2::splat(20.0));
                        let tab_hit = if item.pinned {
                            tab
                        } else {
                            Rect::from_min_max(tab.min, egui::pos2(close.left() - 2.0, tab.bottom()))
                        };
                        let hovered = !is_dragging_any && (tr.hovered() || cr.is_some_and(|c| c.hovered()));
                        let tab_hov = ui_kit::anim_hover(
                            ctx,
                            tr.id.with("hov"),
                            !item.active && hovered,
                        );
                        if draw_divider && !any_moving && prev_quiet && !item.active && tab_hov < 0.05 && lift_t < 0.01 {
                            let div_x = visual_x - DOC_TAB_GAP * 0.5;
                            painter.vline(
                                div_x,
                                (inactive_pill.center().y - 7.0)..=(inactive_pill.center().y + 7.0),
                                Stroke::new(1.0_f32, tab_divider_col),
                            );
                        }
                        if item.active {
                            ui_kit::paint_chrome_tab_lifted(&painter, tab, 8.0, 8.0, lift_t, pal.page_bg, chrome_tab_stroke);
                            painter.hline(
                                (tab.left() + 10.0)..=(tab.right() - 10.0),
                                tab.top() + 1.0,
                                Stroke::new(2.0_f32, active_tab_bar_col),
                            );
                        } else {
                            if lift_t > 0.01 {
                                let shadow = ui_kit::surface_shadow(
                                    pal,
                                    (9.0 * lift_t).round().max(2.0) as u8,
                                    (2.0 * lift_t).round() as i8,
                                    lift_t,
                                );
                                if shadow != egui::epaint::Shadow::NONE {
                                    painter.add(shadow.as_shape(inactive_pill, 6.0));
                                }
                            }
                            let hover_bg = ui_kit::lerp_color(Color32::TRANSPARENT, tab_hover_fill, tab_hov);
                            let lifted_surface = ui_kit::lerp_color(tab_hover_fill, pal.page_bg, 0.82);
                            let bg = ui_kit::lerp_color(hover_bg, lifted_surface, lift_t);
                            if bg != Color32::TRANSPARENT {
                                painter.rect_filled(inactive_pill, 7.0, bg);
                            }
                            if lift_t > 0.05 {
                                let border = ui_kit::lerp_color(Color32::TRANSPARENT, pal.card_border, lift_t * 0.9);
                                if border != Color32::TRANSPARENT {
                                    painter.rect_stroke(inactive_pill, 7.0, Stroke::new(1.0_f32, border), egui::StrokeKind::Inside);
                                }
                            }
                        }
                        let text_col = if item.active {
                            fg
                        } else {
                            ui_kit::lerp_color(weak_fg, fg, lift_t * 0.85)
                        };
                        let mut text_left = tab.left() + 12.0;
                        if item.pinned {
                            ui_icons::draw_mono(
                                &painter,
                                Rect::from_center_size(egui::pos2(text_left + 3.0, tab_cy), Vec2::splat(12.0)),
                                Icon::Pin,
                                pal.accent,
                            );
                            text_left += 15.0;
                        }
                        match item.collab {
                            crate::collab_session::TabCollabBadge::Hosting { .. } => {
                                let dot_c = egui::pos2(text_left + 2.0, tab_cy);
                                painter.circle_filled(dot_c, 5.2, pal.accent.gamma_multiply(0.22));
                                painter.circle_filled(dot_c, 3.1, pal.accent);
                                text_left += 13.0;
                            }
                            crate::collab_session::TabCollabBadge::Guest { .. } => {
                                let dot_c = egui::pos2(text_left + 2.0, tab_cy);
                                painter.circle_filled(dot_c, 5.2, pal.info_fg.gamma_multiply(0.22));
                                painter.circle_filled(dot_c, 3.1, pal.info_fg);
                                text_left += 13.0;
                            }
                            crate::collab_session::TabCollabBadge::Disconnected => {
                                let dot_c = egui::pos2(text_left + 2.0, tab_cy);
                                painter.circle_stroke(dot_c, 3.2, Stroke::new(1.4_f32, pal.warn_fg));
                                text_left += 13.0;
                            }
                            crate::collab_session::TabCollabBadge::None => {}
                        }
                        let right_content_edge = if item.pinned { tab.right() - 8.0 } else { close.left() };
                        let is_self_renaming = active_rename
                            .as_ref()
                            .is_some_and(|r| r.doc_uid == item.uid);
                        if is_self_renaming {
                            let edit_left = (text_left - 4.0).max(tab.left() + 6.0);
                            let edit_right = (right_content_edge - 4.0).max(edit_left + 32.0);
                            let edit_rect = Rect::from_center_size(
                                egui::pos2((edit_left + edit_right) * 0.5, tab_cy),
                                Vec2::new(edit_right - edit_left, 22.0),
                            );
                            if let Some(rename) = active_rename.as_mut() {
                                rename_rendered = true;
                                let border_col = if rename.error.is_some() {
                                    pal.err_fg
                                } else {
                                    pal.accent
                                };
                                painter.rect(
                                    edit_rect,
                                    4.0,
                                    pal.grid_bg,
                                    Stroke::new(tokens::stroke::FOCUS, border_col),
                                    egui::StrokeKind::Inside,
                                );
                                let edit_id = egui::Id::new(("wps_doctab_rename_input", item.uid));
                                if rename.request_focus_and_select_all {
                                    let char_len = rename.draft.chars().count();
                                    let mut state = egui::text_edit::TextEditState::load(ctx, edit_id)
                                        .unwrap_or_default();
                                    state.cursor.set_char_range(Some(egui::text::CCursorRange::two(
                                        egui::text::CCursor::new(0),
                                        egui::text::CCursor::new(char_len),
                                    )));
                                    state.store(ctx, edit_id);
                                    ctx.memory_mut(|m| m.request_focus(edit_id));
                                    rename.request_focus_and_select_all = false;
                                    rename.opened_pass = ctx.cumulative_pass_nr();
                                }
                                let esc_before = ctx.input(|i| {
                                    i.key_pressed(Key::Escape) && i.modifiers.is_none()
                                });
                                let out = ui
                                    .scope_builder(
                                        egui::UiBuilder::new().max_rect(edit_rect),
                                        |ui| {
                                            ui_kit::EditField::new(edit_id)
                                                .sized(edit_rect.size())
                                                .output(ui, &mut rename.draft, None, |edit| {
                                                    edit.frame(false)
                                                        .margin(egui::Margin::symmetric(5, 2))
                                                        .vertical_align(egui::Align::Center)
                                                        .font(FontId::proportional(ui_kit::T_BODY))
                                                        .text_color(pal.text)
                                                        .hint_text(
                                                            egui::RichText::new(crate::i18n::pick(
                                                                "输入工作簿名称",
                                                                "Workbook name",
                                                            ))
                                                            .size(ui_kit::T_BODY)
                                                            .color(pal.text_weak),
                                                        )
                                                })
                                        },
                                    )
                                    .inner;
                                let _ = ctx.accesskit_node_builder(out.response.id, |node| {
                                    node.set_label(
                                        crate::i18n::pick("编辑工作簿名称", "Rename workbook")
                                            .to_string(),
                                    );
                                });
                                if out.response.changed() {
                                    rename.error = None;
                                }
                                if let Some(err) = rename.error.as_deref() {
                                    let _ = out.response.clone().on_hover_text(err);
                                }
                                let ime_busy = ui_kit::text_edit_ime_busy(ctx, edit_id);
                                let menu_open = ui_kit::text_edit_context_menu_open(ctx, edit_id)
                                    || ui_kit::any_text_edit_context_menu_open(ctx);
                                let enter_commit =
                                    ui_kit::text_edit_enter_submitted(ui, &out.response);
                                let esc_cancel = !ime_busy
                                    && !menu_open
                                    && (ctx.input_mut(|i| {
                                        i.consume_key(egui::Modifiers::NONE, Key::Escape)
                                    }) || (esc_before
                                        && (out.response.lost_focus() || out.response.has_focus())));
                                let pass = ctx.cumulative_pass_nr();
                                let blur_commit = !esc_cancel
                                    && !enter_commit
                                    && !ime_busy
                                    && !menu_open
                                    && out.response.lost_focus()
                                    && pass > rename.opened_pass;
                                if esc_cancel {
                                    rename_action = Some(DocTabRenameAction::Cancel);
                                } else if enter_commit {
                                    rename_action = Some(DocTabRenameAction::Commit {
                                        keep_open_on_error: true,
                                    });
                                } else if blur_commit {
                                    rename_action = Some(DocTabRenameAction::Commit {
                                        keep_open_on_error: false,
                                    });
                                }
                            }
                        } else {
                            let text_pos = egui::pos2(text_left, tab_cy - item.galley.size().y / 2.0);
                            painter.galley_with_override_text_color(text_pos, item.galley.clone(), text_col);
                            if let Some(label) = &item.state_text {
                                let pos = egui::pos2(right_content_edge - label.size().x - 2.0, tab_cy - label.size().y / 2.0);
                                painter.galley(pos, label.clone(), pal.warn_fg);
                            } else if item.state.is_some() {
                                painter.circle_filled(egui::pos2(right_content_edge - 6.0, tab_cy), 3.0, pal.warn_fg);
                            }
                        }
                        if let Some(cr) = cr {
                            let close_hov = ui_kit::anim_hover(ctx, cr.id.with("hov"), !is_dragging_any && cr.hovered());
                            let close_fill = if !is_dragging_any && cr.is_pointer_button_down_on() {
                                pal.pressed
                            } else {
                                ui_kit::lerp_color(Color32::TRANSPARENT, hover, close_hov)
                            };
                            if close_fill != Color32::TRANSPARENT {
                                painter.rect_filled(close.shrink(1.5), 9.0, close_fill);
                            }
                            let cc = ui_kit::lerp_color(pal.text_weak, pal.text, close_hov);
                            ui_icons::draw_mono(
                                &painter,
                                Rect::from_center_size(close.center(), Vec2::splat(13.0)),
                                Icon::Close,
                                cc,
                            );
                        }
                        let en = crate::i18n::is_en();
                        let mut tab_tip = document_description(&item.title, item.state);
                        if item.pinned {
                            tab_tip.push_str(crate::i18n::pick(" · 已固定", " · Pinned"));
                        }
                        if let Some(collab_note) = item.collab.tooltip_suffix(en) {
                            tab_tip.push_str(" · ");
                            tab_tip.push_str(&collab_note);
                        }
                        ui_kit::a11y_role(tr, &tab_tip, egui::accesskit::Role::Tab, Some(item.active));
                        if let Some(cr) = cr {
                            if ui_kit::is_accesskit_active(ctx) {
                                let close_a11y = if crate::i18n::is_en() {
                                    format!("Close {}", item.title)
                                } else {
                                    format!("关闭 {}", item.title)
                                };
                                ui_kit::a11y_name(cr, &close_a11y, true, None);
                            }
                            ui_kit::focus_ring(ui, cr, close, 9.0);
                        }
                        if !is_self_renaming {
                            ui_kit::focus_ring(ui, tr, if item.active { tab_hit } else { inactive_pill }, 7.0);
                        }
                        if !is_dragging_any && !was_dragging {
                            let right_clicked_tab = !is_self_renaming
                                && !self.chrome.dialog_modal
                                && !self.can_switch_target_for_formula_ref()
                                && self.editor.wiz_pick.is_none()
                                && (tr.secondary_clicked() || cr.is_some_and(|c| c.secondary_clicked()));
                            let close_clicked = cr.is_some_and(|c| {
                                if tab_menu_open {
                                    c.clicked()
                                } else {
                                    c.clone()
                                        .on_hover_text(crate::i18n::pick("关闭此文档 (Ctrl+W)", "Close workbook (Ctrl+W)"))
                                        .clicked()
                                }
                            });
                            if right_clicked_tab {
                                let px = tr
                                    .interact_pointer_pos()
                                    .or_else(|| cr.and_then(|c| c.interact_pointer_pos()))
                                    .or(pointer_pos)
                                    .map_or(tab.left(), |p| p.x);
                                do_open_tab_menu = Some((
                                    crate::doc_tab_menu::DocTabMenuTarget::Tab(item.uid),
                                    egui::pos2(px, rect.bottom()),
                                ));
                            } else if close_clicked {
                                if is_self_renaming {
                                    rename_action = Some(DocTabRenameAction::Cancel);
                                }
                                do_close = Some(item.slot_idx);
                            } else if !is_self_renaming {
                                let mut hover_tip = tab_tip;
                                if !item.collab.is_active()
                                    && item.state != Some(crate::i18n::pick("保存中", "Saving"))
                                {
                                    hover_tip.push_str(crate::i18n::pick(
                                        " · 双击重命名",
                                        " · Double-click to rename",
                                    ));
                                }
                                let tr_tip = if tab_menu_open {
                                    tr.clone()
                                } else {
                                    tr.clone().on_hover_text(hover_tip)
                                };
                                if !item.pinned
                                    && tr_tip.middle_clicked()
                                    && !self.chrome.dialog_modal
                                    && !self.can_switch_target_for_formula_ref()
                                    && self.editor.wiz_pick.is_none()
                                {
                                    do_close = Some(item.slot_idx);
                                } else if tr_tip.double_clicked()
                                    && !self.can_switch_target_for_formula_ref()
                                    && self.editor.wiz_pick.is_none()
                                    && !self.chrome.dialog_modal
                                {
                                    do_start_rename = Some((item.slot_idx, item.uid));
                                } else if tr_tip.clicked() {
                                    do_switch = Some(item.slot_idx);
                                }
                            }
                        }
                        (!item.active && tab_hov < 0.05 && lift_t < 0.01, lift_t)
                    };

                    for item in &vis_items {
                        if elevated_uid == Some(item.uid) {
                            prev_inactive_quiet = false;
                            continue;
                        }
                        let (quiet, _) = paint_one(item, true, prev_inactive_quiet);
                        prev_inactive_quiet = quiet;
                    }
                    if let Some(el_uid) = elevated_uid {
                        if let Some(item) = vis_items.iter().find(|it| it.uid == el_uid) {
                            let (_, lift_t) = paint_one(item, false, false);
                            let dx = anim.springs.get(&el_uid).map_or(0.0, |s| (s.x - item.slot_x).abs());
                            elevated_settled = anim.dragged_uid.is_none() && dx < 0.5 && lift_t < 0.01;
                        }
                    }
                    if elevated_settled && anim.dragged_uid.is_none() {
                        anim.elevated_uid = None;
                    }
                    ctx.data_mut(|d| d.insert_temp(doc_anim_id, anim));

                    let switcher_id = egui::Id::new("title_document_switcher");
                    let switcher_pass = switcher_id.with("pass");
                    if overflow {
                        let button = Rect::from_center_size(egui::pos2(cur_x + 12.0, rect.center().y), Vec2::splat(24.0));
                        let sw_lbl = crate::i18n::pick("切换工作簿", "Switch workbook");
                        let resp = ui.interact(button, switcher_id.with("button"), Sense::click()).on_hover_text(sw_lbl);
                        ui_kit::a11y_name(&resp, sw_lbl, true, None);
                        if resp.clicked() {
                            ui.memory_mut(|m| m.toggle_popup(switcher_id));
                            clear_popup_pass(ctx, switcher_pass);
                        }
                        let sw_open = ui.memory(|m| m.is_popup_open(switcher_id));
                        let sw_hov = ui_kit::anim_hover(
                            ctx,
                            resp.id.with("hov"),
                            sw_open || resp.hovered(),
                        );
                        let sw_bg = ui_kit::lerp_color(Color32::TRANSPARENT, hover, sw_hov);
                        if sw_bg != Color32::TRANSPARENT {
                            painter.rect_filled(button, 5.0, sw_bg);
                        }
                        ui_kit::caret(ui, button.center(), fg);
                        ui_kit::focus_ring(ui, &resp, button, 5.0);
                        if sw_open {
                            let screen = ctx.screen_rect();
                            let pop_w = 272.0;
                            let px = button.left().clamp(screen.left() + 4.0, (screen.right() - pop_w - 4.0).max(4.0));
                            let py = button.bottom() + 4.0;
                            let max_h = (screen.bottom() - py - 8.0).clamp(120.0, 320.0);
                            let mut picked_tab = false;
                            let area = egui::Area::new(switcher_id.with("area"))
                                .order(egui::Order::Foreground)
                                .fixed_pos(egui::pos2(px, py))
                                .default_size(Vec2::new(pop_w, max_h))
                                .show(ctx, |ui| {
                                    ui_kit::popup_frame(ui.style()).show(ui, |ui| {
                                        ui.set_width(pop_w - 12.0);
                                        ui.spacing_mut().item_spacing.y = 2.0;
                                        ui_kit::style_list_scrollbar(ui);
                                        egui::ScrollArea::vertical()
                                            .id_salt("title_doc_switcher_scroll")
                                            .max_height(max_h - 12.0)
                                            .auto_shrink([false, true])
                                            .show(ui, |ui| {
                                                for (i, (_uid, title, state, active, badge, pinned)) in tab_metas.iter().enumerate() {
                                                    let mut text = document_description(title, *state);
                                                    if *pinned {
                                                        text.push_str(crate::i18n::pick(" · 已固定", " · Pinned"));
                                                    }
                                                    if let Some(suffix) = badge.tooltip_suffix(crate::i18n::is_en()) {
                                                        text.push_str(" · ");
                                                        text.push_str(&suffix);
                                                    }
                                                    if ui_kit::combo_option_row(ui, &text, *active, pop_w - 20.0).clicked() {
                                                        do_switch = Some(i);
                                                        picked_tab = true;
                                                    }
                                                }
                                            });
                                    });
                                });
                            if picked_tab || check_outside_dismiss(ctx, switcher_pass, &[button, area.response.rect]) {
                                ui.memory_mut(|m| m.close_popup());
                                clear_popup_pass(ctx, switcher_pass);
                            }
                        } else {
                            clear_popup_pass(ctx, switcher_pass);
                        }
                        cur_x += DOC_ACTION_SLOT;
                    } else if ui.memory(|m| m.is_popup_open(switcher_id)) {
                        ui.memory_mut(|m| m.close_popup());
                        clear_popup_pass(ctx, switcher_pass);
                    }
                    let plus = Rect::from_min_size(egui::pos2(cur_x + 4.0, rect.center().y - 12.0), Vec2::splat(24.0));
                    if plus.right() <= right_limit {
                        let pr = ui.interact(plus, egui::Id::new("wps_tab_plus"), Sense::click());
                        ui_kit::a11y_name(&pr, crate::i18n::pick("新建空白工作簿", "New blank workbook"), true, None);
                        let plus_hov = ui_kit::anim_hover(ctx, pr.id.with("hov"), pr.hovered());
                        let plus_bg = if pr.is_pointer_button_down_on() {
                            pal.pressed
                        } else {
                            ui_kit::lerp_color(Color32::TRANSPARENT, hover, plus_hov)
                        };
                        if plus_bg != Color32::TRANSPARENT {
                            painter.rect_filled(plus, 12.0, plus_bg);
                        }
                        let plus_col = ui_kit::lerp_color(pal.text_weak, pal.text, plus_hov);
                        ui_icons::draw_mono(
                            &painter,
                            Rect::from_center_size(plus.center(), Vec2::splat(13.0)),
                            Icon::Plus,
                            plus_col,
                        );
                        ui_kit::focus_ring(ui, &pr, plus, 12.0);
                        if pr
                            .on_hover_text(crate::i18n::pick("新建空白标签页 (Ctrl+N)", "New blank tab (Ctrl+N)"))
                            .clicked()
                        {
                            new_tab = true;
                        }
                        cur_x = plus.right() + 6.0;
                    }
                } else {
                    ctx.data_mut(|d| d.remove_temp::<DocTabAnimState>(doc_anim_id));
                    painter.text(
                        egui::pos2(rect.left() + 50.0, rect.center().y),
                        Align2::LEFT_CENTER,
                        &self.app.last_title,
                        ui_kit::ui_bold_in(ctx, 14.0),
                        fg,
                    );
                    cur_x = rect.left() + 216.0;
                }

                // 4. 搜索框（窄屏退化为 28×26 放大镜按钮，Ctrl+Q 始终可点击）
                if show_search {
                    let sr = Rect::from_min_size(egui::pos2(sx, rect.center().y - 13.0), Vec2::new(search_w, 26.0));
                    let search = ui.interact(sr, egui::Id::new("title_command_search"), Sense::click());
                    let search_hov = ui_kit::anim_hover(ctx, search.id.with("hov"), search.hovered());
                    let fill = if search.is_pointer_button_down_on() {
                        pal.pressed
                    } else if compact_search {
                        ui_kit::lerp_color(Color32::TRANSPARENT, hover, search_hov)
                    } else {
                        ui_kit::lerp_color(pal.card_bg, pal.hover, search_hov)
                    };
                    if !compact_search {
                        let s_border = ui_kit::lerp_color(pal.card_border, pal.text_muted, search_hov);
                        painter.rect(sr, 6.0, fill, Stroke::new(1.0_f32, s_border), egui::StrokeKind::Inside);
                        ui_icons::draw_mono(
                            &painter,
                            Rect::from_center_size(egui::pos2(sr.left() + 15.0, sr.center().y), Vec2::splat(13.0)),
                            Icon::Find,
                            weak_fg,
                        );
                        painter.text(
                            sr.left_center() + Vec2::new(28.0, 0.0),
                            Align2::LEFT_CENTER,
                            crate::i18n::pick("搜索命令", "Search commands"),
                            FontId::proportional(ui_kit::T_BODY),
                            ui_kit::lerp_color(weak_fg, fg, search_hov * 0.65),
                        );
                        let cap_w = (painter
                            .layout_no_wrap("Ctrl+Q".to_owned(), FontId::monospace(11.0), Color32::PLACEHOLDER)
                            .size()
                            .x
                            + 10.0)
                            .clamp(42.0, 62.0);
                        let cap_r = Rect::from_center_size(
                            egui::pos2(sr.right() - 5.0 - cap_w * 0.5, sr.center().y),
                            Vec2::new(cap_w, 18.0),
                        );
                        ui_kit::paint_keycap(&painter, cap_r, "Ctrl+Q", pal, false);
                    } else {
                        if fill != Color32::TRANSPARENT {
                            painter.rect_filled(sr, 6.0, fill);
                        }
                        ui_icons::draw_mono(
                            &painter,
                            Rect::from_center_size(sr.center(), Vec2::splat(14.0)),
                            Icon::Find,
                            ui_kit::lerp_color(weak_fg, fg, search_hov),
                        );
                    }
                    ui_kit::a11y_name(&search, crate::i18n::pick("搜索命令", "Search commands"), true, None);
                    ui_kit::focus_ring(ui, &search, sr, 6.0);
                    let search = if compact_search {
                        search.on_hover_text(crate::i18n::pick("搜索命令 (Ctrl+Q)", "Search commands (Ctrl+Q)"))
                    } else {
                        search
                    };
                    if search.clicked() {
                        self.chrome.palette_q.clear();
                        self.chrome.palette_open = true;
                    }
                }

                // 5. 账户胶囊
                let aresp = ui.interact(acc, egui::Id::new("account"), Sense::click());
                let acc_hov = ui_kit::anim_hover(ctx, aresp.id.with("hov"), aresp.hovered());
                let acc_bg = if aresp.is_pointer_button_down_on() {
                    pal.pressed
                } else {
                    ui_kit::lerp_color(Color32::TRANSPARENT, hover, acc_hov)
                };
                if acc_bg != Color32::TRANSPARENT {
                    painter.rect_filled(acc, 4.0, acc_bg);
                }
                let ac = egui::pos2(acc.left() + 13.0, acc.center().y);
                let avatar_bg = if dim_inactive {
                    ui_kit::lerp_color(pal.accent_tint, pal.surface_subtle(), 0.55)
                } else {
                    pal.accent_tint
                };
                let avatar_bd = if dim_inactive {
                    pal.card_border
                } else {
                    pal.accent_border()
                };
                let avatar_fg = if dim_inactive {
                    weak_fg
                } else {
                    pal.brand_ink()
                };
                painter.circle_filled(ac, 9.5, avatar_bg);
                painter.circle_stroke(ac, 9.5, Stroke::new(1.0_f32, avatar_bd));
                painter.text(
                    ac,
                    Align2::CENTER_CENTER,
                    user.chars().next().unwrap_or('U').to_uppercase().to_string(),
                    ui_kit::ui_bold_in(ctx, ui_kit::T_SMALL),
                    avatar_fg,
                );
                painter.galley(
                    egui::pos2(ac.x + 14.0, acc.center().y - name_galley.size().y / 2.0),
                    name_galley, fg,
                );
                ui_kit::focus_ring(ui, &aresp, acc, 4.0);
                let acc_tip = if crate::i18n::is_en() {
                    format!("Profile: {user}")
                } else {
                    format!("账户：{user}")
                };
                if ui_kit::is_accesskit_active(ctx) {
                    ui_kit::a11y_name(&aresp, &acc_tip, true, None);
                }
                if aresp.on_hover_text(acc_tip).clicked() {
                    self.dialogs.collab_chart_app.profile_draft = self.app.my_name.clone();
                    self.dialogs.collab_chart_app.profile_msg.clear();
                    self.dialogs.collab_chart_app.profile_open = true;
                }

                // 6. Windows 11 控制三键（最大化按钮上报客户区坐标以启用 Win11 Snap Layouts 贴靠布局浮层）
                let bw = 46.0;
                let maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
                let ppp = ctx.pixels_per_point();
                for (name, x) in [("close", rect.right() - bw), ("max", rect.right() - bw * 2.0), ("min", rect.right() - bw * 3.0)] {
                    let br = Rect::from_min_size(egui::pos2(x, rect.top()), Vec2::new(bw, ui_kit::TITLE_H));
                    if name == "max" {
                        crate::win_chrome::update_caption_metrics(br, ppp, ctx.native_pixels_per_point().unwrap_or(ppp));
                    }
                    let resp = ui.interact(br, egui::Id::new(("winbtn", name)), Sense::click());
                    let is_hovered = resp.hovered()
                        || (name == "max" && crate::win_chrome::maximize_button_nc_hovered());
                    let pressed = resp.is_pointer_button_down_on()
                        || (name == "max" && crate::win_chrome::maximize_button_nc_pressed());
                    // 自绘窗口关闭键松开后才发出关窗请求，按下时仍须接收单元格的最后一笔输入。
                    if name == "close" && !self.chrome.dialog_modal
                        && (pressed || resp.clicked()) && ctx.input(|i| i.pointer.primary_pressed())
                        && let Some(ed) = self.editing.as_ref()
                    {
                        let editor = match ed.spot {
                            crate::EditSpot::Grid => "grid_edit",
                            crate::EditSpot::FormulaBar => "fx_edit",
                        };
                        ui_kit::EditField::keep_focus_on_press(ctx, egui::Id::new(editor));
                    }
                    let wb_hov = ui_kit::anim_hover(ctx, resp.id.with("wb_hov"), is_hovered);
                    let fill = if name == "close" {
                        if pressed {
                            Color32::from_rgb(157, 31, 24)
                        } else {
                            ui_kit::lerp_color(Color32::TRANSPARENT, Color32::from_rgb(196, 43, 28), wb_hov)
                        }
                    } else if pressed {
                        pal.pressed
                    } else {
                        ui_kit::lerp_color(Color32::TRANSPARENT, hover, wb_hov)
                    };
                    if fill != Color32::TRANSPARENT {
                        painter.rect_filled(br, 0.0, fill);
                    }
                    let col = if name == "close" {
                        if pressed {
                            Color32::WHITE
                        } else {
                            ui_kit::lerp_color(fg, Color32::WHITE, wb_hov)
                        }
                    } else {
                        fg
                    };
                    // Align outline edges to physical pixels, including fractional monitor scaling.
                    let snap = |v: f32| (v * ppp).round() / ppp;
                    let line = snap(1.0).max(1.0 / ppp);
                    let size = snap(10.0);
                    let c = br.center();
                    let glyph = Rect::from_min_size(
                        egui::pos2(snap(c.x - size * 0.5), snap(c.y - size * 0.5)),
                        Vec2::splat(size),
                    );
                    let stroke = Stroke::new(line, col);
                    match name {
                        "close" => {
                            let r = glyph.shrink(line * 0.5);
                            painter.line_segment([r.left_top(), r.right_bottom()], stroke);
                            painter.line_segment([r.right_top(), r.left_bottom()], stroke);
                        }
                        "min" => {
                            let min = egui::pos2(glyph.left(), snap(c.y - line * 0.5));
                            painter.rect_filled(Rect::from_min_size(min, Vec2::new(size, line)), 0.0, col);
                        }
                        _ if maximized => {
                            let offset = snap(2.0);
                            let back = Rect::from_min_max(glyph.min + Vec2::new(offset, 0.0),
                                glyph.max - Vec2::new(0.0, offset));
                            let front = back.translate(Vec2::new(-offset, offset));
                            let edge = back.shrink(line * 0.5);
                            painter.add(egui::Shape::line(vec![
                                egui::pos2(edge.left(), front.top()), edge.left_top(),
                                edge.right_top(), edge.right_bottom(), egui::pos2(front.right(), edge.bottom()),
                            ], stroke));
                            painter.rect_stroke(front, 0.0, stroke, egui::StrokeKind::Inside);
                        }
                        _ => {
                            painter.rect_stroke(glyph, 0.0, stroke, egui::StrokeKind::Inside);
                        }
                    }
                    let label = match name {
                        "close" => crate::i18n::pick("关闭窗口", "Close"),
                        "min" => crate::i18n::pick("最小化", "Minimize"),
                        _ if maximized => crate::i18n::pick("还原窗口", "Restore"),
                        _ => crate::i18n::pick("最大化", "Maximize"),
                    };
                    ui_kit::a11y_name(&resp, label, true, None);
                    ui_kit::focus_ring(ui, &resp, br.shrink(3.0), 3.0);
                    if resp.clicked() || (name == "max" && crate::win_chrome::take_maximize_button_click()) {
                        match name {
                            "close" => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
                            "max" => ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized)),
                            _ => ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true)),
                        }
                    }
                }

                // 7. 空白拖动条（支持右键弹出标签栏菜单）
                if cur_x < right_limit - 8.0 {
                    let drag = Rect::from_min_max(egui::pos2(cur_x, rect.top() + 5.0), egui::pos2(right_limit, rect.bottom() - 2.0));
                    let dr = ui.interact(drag, egui::Id::new("title_drag"), Sense::click_and_drag());
                    if dr.drag_started_by(egui::PointerButton::Primary) {
                        ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                    }
                    if dr.double_clicked() {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
                    }
                    if dr.secondary_clicked()
                        && self.workspace.has_open_workbook
                        && !self.chrome.dialog_modal
                        && !self.can_switch_target_for_formula_ref()
                        && self.editor.wiz_pick.is_none()
                    {
                        let px = dr
                            .interact_pointer_pos()
                            .map_or(drag.left(), |p| p.x);
                        do_open_tab_menu = Some((
                            crate::doc_tab_menu::DocTabMenuTarget::Strip,
                            egui::pos2(px, rect.bottom()),
                        ));
                    }
                }
            });

        if let Some(mut rename) = active_rename {
            let edit_id = egui::Id::new(("wps_doctab_rename_input", rename.doc_uid));
            if !rename_rendered {
                ctx.memory_mut(|m| m.surrender_focus(edit_id));
                self.workspace.doc_tab_rename = None;
            } else {
                match rename_action {
                    Some(DocTabRenameAction::Cancel) => {
                        ctx.memory_mut(|m| m.surrender_focus(edit_id));
                        self.workspace.doc_tab_rename = None;
                    }
                    Some(DocTabRenameAction::Commit { keep_open_on_error }) => {
                        let renamed = match crate::doc_io::tabs::start_remote_rename(
                            self,
                            ctx,
                            rename.doc_uid,
                            &rename.draft,
                            rename.source.clone(),
                        ) {
                            Ok(true) => {
                                self.status = "正在检查共享文件是否可以重命名…".into();
                                Ok(())
                            }
                            Ok(false) => crate::doc_io::tabs::rename_bound_tab(
                                self,
                                rename.doc_uid,
                                &rename.draft,
                                rename.source.as_ref(),
                            )
                            .map(|_| ()),
                            Err(err) => Err(err),
                        };
                        match renamed {
                            Ok(_) => {
                                ctx.memory_mut(|m| m.surrender_focus(edit_id));
                                self.workspace.doc_tab_rename = None;
                            }
                            Err(err) => {
                                self.status = err.clone();
                                if keep_open_on_error {
                                    rename.error = Some(err);
                                    rename.opened_pass = ctx.cumulative_pass_nr();
                                    ctx.memory_mut(|m| m.request_focus(edit_id));
                                    self.workspace.doc_tab_rename = Some(rename);
                                    ctx.request_repaint();
                                } else {
                                    ctx.memory_mut(|m| m.surrender_focus(edit_id));
                                    self.workspace.doc_tab_rename = None;
                                }
                            }
                        }
                    }
                    None => {
                        self.workspace.doc_tab_rename = Some(rename);
                    }
                }
            }
        }
        if let Some(uid) = tear_out { self.open_workbook_window(uid); }
        if let Some((from, to)) = do_move {
            self.move_tab(from, to);
        }
        if let Some(i) = do_close {
            self.request_close_tab(i);
        }
        if let Some(i) = do_switch {
            self.workspace.show_start = false;
            self.switch_tab_for_ref(i);
        }
        if new_tab {
            self.command_exec("NewTab", ctx);
        }
        if let Some((slot_idx, uid)) = do_start_rename {
            self.start_doc_tab_inline_rename(ctx, slot_idx, uid);
        }
        if let Some((target, pos)) = do_open_tab_menu {
            if let Some(r) = self.workspace.doc_tab_rename.take() {
                let edit_id = egui::Id::new(("wps_doctab_rename_input", r.doc_uid));
                ctx.memory_mut(|m| m.surrender_focus(edit_id));
            }
            self.chrome.file_menu_open = false;
            self.interaction.ctx_menu = None;
            self.chrome.color_popup = None;
            self.chrome.ribbon_popup = None;
            self.chrome.ribbon_sub = None;
            self.workspace.doc_tab_menu = Some(match target {
                crate::doc_tab_menu::DocTabMenuTarget::Tab(uid) => {
                    crate::doc_tab_menu::DocTabMenuState::for_tab(uid, pos, ctx.cumulative_pass_nr())
                }
                crate::doc_tab_menu::DocTabMenuTarget::Strip => {
                    crate::doc_tab_menu::DocTabMenuState::for_strip(pos, ctx.cumulative_pass_nr())
                }
            });
            ctx.request_repaint();
        }
        self.draw_doc_tab_context_menu(ctx);
    }

    fn start_doc_tab_inline_rename(&mut self, ctx: &egui::Context, slot_idx: usize, uid: u64) {
        if self.editing.is_none() || self.finish_pending_edit() {
            self.workspace.show_start = false;
            if slot_idx != self.workspace.active_tab {
                self.switch_tab(slot_idx);
            }
            match self.can_rename_doc_tab(uid) {
                Ok(()) => {
                    if let Some(initial) = self.initial_tab_rename_draft(uid) {
                        // 不要在 TextEdit 还没画出来的这一 pass 调用 request_focus(edit_id)：
                        // AccessKit 要求本 pass 的 TreeUpdate.focus 必须存在于本 pass 节点表中，
                        // 否则 Windows 侧 accesskit_consumer::Tree::validate_global 会直接 panic。
                        // 丢弃本 pass 立即重跑一轮，让本帧就能画出输入框并聚焦全选。
                        self.workspace.doc_tab_rename =
                            Some(crate::app_state::DocTabRenameState {
                                doc_uid: uid,
                                draft: initial,
                                error: None,
                                request_focus_and_select_all: true,
                                opened_pass: ctx.cumulative_pass_nr(),
                                source: crate::doc_io::tabs::RenameSource::bind(self, ctx, uid),
                            });
                        ctx.request_discard("doc_tab_start_rename");
                        ctx.request_repaint();
                    }
                }
                Err(reason) => {
                    self.status = reason;
                }
            }
        }
    }

    /// 渲染并派发 WPS 顶部文档标签页 / 标签栏空白区右键菜单。
    fn draw_doc_tab_context_menu(&mut self, ctx: &egui::Context) {
        let should_clear = self.workspace.doc_tab_menu.as_ref().is_some_and(|m| {
            !self.workspace.has_open_workbook
                || self.chrome.dialog_modal
                || self.chrome.file_menu_open
                || self.interaction.ctx_menu.is_some()
                || matches!(
                    m.target,
                    crate::doc_tab_menu::DocTabMenuTarget::Tab(uid) if self.find_tab_by_uid(uid).is_none()
                )
        });
        if should_clear {
            self.workspace.doc_tab_menu = None;
        }
        let Some(target) = self.workspace.doc_tab_menu.as_ref().map(|m| m.target) else {
            let mut none_slot = None;
            let _ = crate::doc_tab_menu::show_doc_tab_context_menu(
                ctx,
                &mut none_slot,
                &crate::doc_tab_menu::DocTabMenuSnapshot::default(),
            );
            return;
        };
        let snap = self.build_doc_tab_menu_snapshot(target);
        let mut menu_slot = self.workspace.doc_tab_menu.take();
        let (chosen, rects) =
            crate::doc_tab_menu::show_doc_tab_context_menu(ctx, &mut menu_slot, &snap);
        self.workspace.doc_tab_menu = menu_slot;
        self.interaction.ctx_rects.extend(rects);
        if let Some((act_target, act)) = chosen {
            self.exec_doc_tab_menu_action(act_target, act, ctx);
        }
    }

    fn activate_tab_for_menu(&mut self, uid: u64) -> bool {
        let Some(slot_idx) = self.find_tab_by_uid(uid) else {
            return false;
        };
        if slot_idx != self.workspace.active_tab {
            self.switch_tab(slot_idx);
        }
        if self.doc_uid != uid {
            return false;
        }
        self.workspace.show_start = false;
        true
    }

    fn exec_doc_tab_menu_action(
        &mut self,
        target: crate::doc_tab_menu::DocTabMenuTarget,
        act: crate::doc_tab_menu::DocTabMenuAction,
        ctx: &egui::Context,
    ) {
        use crate::doc_io::tabs::BatchCloseKind;
        use crate::doc_tab_menu::{DocTabMenuAction as A, DocTabMenuTarget as T};

        let target_uid = match target {
            T::Tab(uid) => Some(uid),
            T::Strip => None,
        };
        match act {
            A::NewBlankTab => {
                if let Some(uid) = target_uid {
                    self.open_new_tab_right_of(uid);
                } else {
                    self.command_exec("NewTab", ctx);
                }
            }
            A::OpenFile => self.open_dialog(),
            A::TogglePinTab => {
                if let Some(uid) = target_uid {
                    self.toggle_pin_doc_tab(uid);
                }
            }
            A::RenameTab => {
                if let Some(uid) = target_uid
                    && let Some(slot_idx) = self.find_tab_by_uid(uid)
                {
                    self.start_doc_tab_inline_rename(ctx, slot_idx, uid);
                }
            }
            A::SaveTab => {
                if let Some(uid) = target_uid
                    && self.activate_tab_for_menu(uid)
                {
                    self.save(false);
                }
            }
            A::SaveAsTab => {
                if let Some(uid) = target_uid
                    && self.activate_tab_for_menu(uid)
                {
                    self.save(true);
                }
            }
            A::SaveAllTabs => self.save_all_open_tabs(),
            A::ReloadFromDisk => {
                if let Some(uid) = target_uid {
                    self.reload_doc_tab_from_disk(uid);
                }
            }
            A::RevealInExplorer => {
                if let Some(uid) = target_uid
                    && let Some(path) = self.doc_tab_file_path(uid)
                {
                    crate::ai_agent::reveal_file_in_explorer(&path);
                    self.status = if crate::i18n::is_en() {
                        format!("Opened folder for {}", path.display())
                    } else {
                        format!("已打开文件所在文件夹：{}", path.display())
                    };
                }
            }
            A::CopyFilePath => {
                if let Some(uid) = target_uid
                    && let Some(path) = self.doc_tab_file_path(uid)
                {
                    let text = path.display().to_string();
                    ctx.copy_text(text.clone());
                    self.status = if crate::i18n::is_en() {
                        format!("Copied file path: {text}")
                    } else {
                        format!("已复制文件路径：{text}")
                    };
                }
            }
            A::CopyFileName => {
                if let Some(uid) = target_uid
                    && let Some(name) = self.doc_tab_display_name(uid)
                {
                    ctx.copy_text(name.clone());
                    self.status = if crate::i18n::is_en() {
                        format!("Copied file name: {name}")
                    } else {
                        format!("已复制文件名：{name}")
                    };
                }
            }
            A::CopyFolderPath => {
                if let Some(uid) = target_uid
                    && let Some(path) = self.doc_tab_file_path(uid)
                    && let Some(dir) = path.parent()
                {
                    let text = dir.display().to_string();
                    ctx.copy_text(text.clone());
                    self.status = if crate::i18n::is_en() {
                        format!("Copied folder path: {text}")
                    } else {
                        format!("已复制文件夹路径：{text}")
                    };
                }
            }
            A::OpenInIndependentWindow => {
                if let Some(uid) = target_uid {
                    self.open_workbook_window(uid);
                }
            }
            A::CompareSideBySide => {
                if let Some(uid) = target_uid
                    && self.activate_tab_for_menu(uid)
                {
                    self.open_compare();
                }
            }
            A::SpawnNewWindow => match crate::collab_session::spawn_new_window() {
                Ok(()) => {
                    self.status =
                        crate::i18n::pick("已启动新的独立窗口", "Opened a new window").into();
                }
                Err(e) => self.set_status_warn(e),
            },
            A::ShareCollab => {
                if let Some(uid) = target_uid
                    && self.activate_tab_for_menu(uid)
                {
                    self.dialogs.collab_chart_app.members_open = true;
                }
            }
            A::OpenBackupCenter => {
                if let Some(uid) = target_uid && !self.activate_tab_for_menu(uid) {
                    return;
                }
                self.open_backup_center(Some(
                    crate::backup_center::types::BackupCenterTab::CurrentDoc,
                ));
            }
            A::BackupNow => {
                if let Some(uid) = target_uid
                    && self.activate_tab_for_menu(uid)
                {
                    self.trigger_manual_backup_now(String::new());
                }
            }
            A::OpenVersionHistory => {
                if let Some(uid) = target_uid
                    && self.activate_tab_for_menu(uid)
                    && let Some(path) = self.wb.path.clone()
                {
                    self.open_version_history_sidebar(ctx, &path);
                }
            }
            A::EncryptWorkbook => {
                if let Some(uid) = target_uid
                    && self.activate_tab_for_menu(uid)
                {
                    self.dialogs.security.enc_dlg =
                        Some(crate::doc_io::dialogs::EncryptDialog::set(self.doc_uid));
                }
            }
            A::ProtectSheet => {
                if let Some(uid) = target_uid
                    && self.activate_tab_for_menu(uid)
                {
                    self.open_protect_sheet_dialog();
                }
            }
            A::OpenAuditLog => {
                if let Some(uid) = target_uid
                    && self.activate_tab_for_menu(uid)
                {
                    self.open_audit_panel();
                }
            }
            A::PrintPreview => {
                if let Some(uid) = target_uid
                    && self.activate_tab_for_menu(uid)
                {
                    self.dialogs.page_setup.preview_page = 0;
                    self.dialogs.page_setup.print_preview = true;
                }
            }
            A::ExportPdf => {
                if let Some(uid) = target_uid
                    && self.activate_tab_for_menu(uid)
                {
                    self.export_pdf_dialog();
                }
            }
            A::ExportCleanCopy => {
                if let Some(uid) = target_uid
                    && self.activate_tab_for_menu(uid)
                {
                    self.export_clean_copy_dialog();
                }
            }
            A::ExportCsv => {
                if let Some(uid) = target_uid
                    && self.activate_tab_for_menu(uid)
                {
                    self.dialogs.data.csv_export_dlg = Some(crate::CsvExportDlg::default());
                }
            }
            A::WorkbookInfo => {
                if let Some(uid) = target_uid
                    && self.activate_tab_for_menu(uid)
                {
                    self.app.backstage = true;
                    self.app.backstage_page = 0;
                }
            }
            A::CloseTab => {
                if let Some(uid) = target_uid
                    && let Some(slot_idx) = self.find_tab_by_uid(uid)
                {
                    self.request_close_tab(slot_idx);
                }
            }
            A::CloseOtherTabs => {
                if let Some(uid) = target_uid {
                    self.request_close_tabs_batch(BatchCloseKind::Other(uid));
                }
            }
            A::CloseTabsToLeft => {
                if let Some(uid) = target_uid {
                    self.request_close_tabs_batch(BatchCloseKind::Left(uid));
                }
            }
            A::CloseTabsToRight => {
                if let Some(uid) = target_uid {
                    self.request_close_tabs_batch(BatchCloseKind::Right(uid));
                }
            }
            A::CloseAllTabs => {
                self.request_close_tabs_batch(BatchCloseKind::All);
            }
            A::ReopenClosedTab => {
                self.reopen_last_closed_tab();
            }
        }
    }

    /// WPS 32px 单行合体底栏：左侧 `< >` + 工作表标签 + `+` | 中间可拖分割条 | 右侧表格横向滚动条
    pub(crate) fn draw_wps_bottom_bar(&mut self, ctx: &egui::Context) {
        let (cols, _) = self.view_axes();
        let view_w = (self.interaction.last_view.x - crate::HEAD_W).max(1.0);
        let mut sx = self.doc.view.scroll.x;
        let (sh_id, fx, frozen_w, visual_bounds) = {
            let sh = self.wb.sheet(self.sheet_idx);
            self.caches
                .cf_inputs
                .merges
                .ensure(sh, self.doc_gen, self.workspace.wb_epoch);
            let merges_max = (!sh.merges.is_empty()).then(|| {
                (
                    self.caches.cf_inputs.merges.max_row(),
                    self.caches.cf_inputs.merges.max_col(),
                )
            });
            let (_, fx) =
                crate::structural_ops::effective_freeze_panes(self.doc.view.view_mode, sh.freeze);
            let frozen_w = cols.pos(fx);
            let vb = crate::grid::scroll_bounds::cached_sheet_visual_bounds(
                ctx,
                self.doc_uid,
                self.doc_gen,
                self.workspace.wb_epoch,
                &self.wb,
                self.sheet_idx,
                merges_max,
            );
            (sh.identity, fx, frozen_w, vb)
        };
        self.interaction.wheel_soft_stop.sync_sheet(sh_id);
        let page_total_w = (self.doc.view.view_mode != 0)
            .then(|| {
                self.caches
                    .page_geometry
                    .as_ref()
                    .filter(|(k, _, _)| k.0 == sh_id && k.4 == self.doc.view.view_mode)
                    .map(|(_, _, g)| g.total_w + crate::grid::PAGE_PAD)
            })
            .flatten();
        let make_hbounds = |sel: (u32, u32), sel_end: (u32, u32), cur_sx: f32| -> crate::grid::scroll_bounds::AxisScrollBounds {
            if let Some(pg_w) = page_total_w {
                let body_view = view_w.max(1.0);
                let content_total = pg_w.max(body_view);
                let content_max = (content_total - body_view).max(0.0);
                crate::grid::scroll_bounds::AxisScrollBounds {
                    body_view,
                    content_total,
                    content_max_scroll: content_max,
                    scrollbar_total: content_total.max(cur_sx + body_view),
                    hard_max_scroll: content_max,
                    has_content: true,
                }
            } else {
                crate::grid::scroll_bounds::compute_horizontal_scroll_bounds(
                    &cols,
                    visual_bounds,
                    sel,
                    sel_end,
                    view_w,
                    frozen_w,
                    cur_sx,
                )
            }
        };
        let ratio = self.app.sheet_tab_split_ratio.clamp(0.2, 0.8);

        let pal = crate::theme::palette();
        egui::TopBottomPanel::bottom("tabs")
            .show_separator_line(false)
            .exact_height(if self.workspace.show_start { 0.0 } else { tokens::size::SHEET_TAB_H })
            .frame(egui::Frame::NONE.fill(pal.page_bg))
            .show(ctx, |ui| {
                if self.workspace.show_start {
                    return;
                }
                let rect = ui.max_rect();
                ui.spacing_mut().item_spacing = Vec2::ZERO;
                let hairline = if pal.theme == crate::theme::AppTheme::HighContrast {
                    1.0
                } else {
                    (1.0 / ctx.pixels_per_point()).min(1.0)
                };
                ui.painter().hline(
                    rect.x_range(),
                    rect.top() + hairline * 0.5,
                    Stroke::new(hairline, pal.chrome_separator()),
                );
                let mut goto: Option<usize> = None;
                let mut ren: Option<(u64, String)> = None;
                let mut pending_drop: Option<(SheetTabDropAction, u64, f32)> = None;
                let range_pick = self.dialogs.picking_dialog_range();
                let structure_unavailable = if range_pick {
                    Some(crate::i18n::pick("请先完成区域拾取", "Finish picking a range first"))
                } else {
                    self.sheet_structure_unavailable_reason()
                };
                let can_drag_sheets = structure_unavailable.is_none()
                    && !self.can_switch_target_for_formula_ref()
                    && self.editor.wiz_pick.is_none();

                // 左侧五个控件占 124px，窄窗口下仍给标签留出与原先相同的最小可视宽度。
                let min_split_x = rect.left() + 228.0;
                let split_x = (rect.left() + rect.width() * ratio)
                    .clamp(min_split_x, (rect.right() - 160.0).max(min_split_x));
                let left_rect = Rect::from_min_max(rect.min, egui::pos2(split_x - 4.0, rect.bottom()));
                let split_rect = Rect::from_min_max(egui::pos2(split_x - 4.0, rect.top()), egui::pos2(split_x + 4.0, rect.bottom()));
                let hsb_right = (rect.right() - SB).max(split_x + 24.0);
                let hsb_rect = Rect::from_min_max(egui::pos2(split_x + 4.0, rect.top()), egui::pos2(hsb_right, rect.bottom()));

                let content_left = left_rect.left() + 8.0;
                let content_right = left_rect.right() - 32.0;
                // 左侧 `|<`、`<`、`>`、`>|`、`...`（工作表列表）常驻固定槽位，对齐 Excel/WPS，不随分割条拖动或窗口缩放突然消失/跳动。
                const NAV_WIDTH: f32 = 124.0;
                let scroll_left = content_left + NAV_WIDTH;
                let scroll_rect = Rect::from_min_max(
                    egui::pos2(scroll_left, left_rect.top()),
                    egui::pos2(content_right.max(scroll_left + 1.0), left_rect.bottom()),
                );
                let label_limit = scroll_rect.width().clamp(1.0, 192.0);
                // Cache shaped sheet-tab galleys across frames so 30–100 sheet workbooks avoid
                // re-shaping every tab label on every pointer move / frame. Keyed on DPI, theme,
                // egui font texture atlas identity, and system-font generation so atlas reallocations
                // never leave stale glyph UV coordinates.
                #[derive(Clone, Default)]
                struct SheetTabGalleyCache {
                    ppp_bits: u32,
                    theme: crate::theme::AppTheme,
                    font_atlas: crate::grid_render_cache::FontAtlasId,
                    sys_fonts_gen: u64,
                    tick: u64,
                    entries: std::collections::HashMap<
                        (u64, bool, u32),
                        (String, std::sync::Arc<egui::Galley>, u64),
                    >,
                }
                const TAB_GALLEY_LRU_CAP: usize = 512;
                let tab_galley_cache_id = egui::Id::new("wps_sheet_tab_galley_cache");
                let ppp_bits = ctx.pixels_per_point().to_bits();
                let theme_now = pal.theme;
                let font_atlas_now = crate::grid_render_cache::FontAtlasId::current(ctx);
                let sys_fonts_gen_now = crate::system_fonts::generation();
                // 每帧一次性取出字形缓存本地查表再回写，避免多表滚动画帧里对 `ctx.data_mut` 反复加锁 O(N) 次
                let mut tab_galley_cache = ui.ctx().data_mut(|d| {
                    d.remove_temp::<SheetTabGalleyCache>(tab_galley_cache_id)
                        .unwrap_or_default()
                });
                if tab_galley_cache.ppp_bits != ppp_bits
                    || tab_galley_cache.theme != theme_now
                    || tab_galley_cache.font_atlas != font_atlas_now
                    || tab_galley_cache.sys_fonts_gen != sys_fonts_gen_now
                {
                    tab_galley_cache.ppp_bits = ppp_bits;
                    tab_galley_cache.theme = theme_now;
                    tab_galley_cache.font_atlas = font_atlas_now;
                    tab_galley_cache.sys_fonts_gen = sys_fonts_gen_now;
                    tab_galley_cache.tick = 0;
                    tab_galley_cache.entries.clear();
                }
                let mut cached_tab_label = |ui: &egui::Ui, sheet_id: u64, name: &str, active: bool, max_w: f32| -> std::sync::Arc<egui::Galley> {
                    let key = (sheet_id, active, max_w.to_bits());
                    tab_galley_cache.tick = tab_galley_cache.tick.wrapping_add(1);
                    let now_tick = tab_galley_cache.tick;
                    if let Some(galley) = tab_galley_cache
                        .entries
                        .get_mut(&key)
                        .filter(|(cached_name, _, _)| cached_name == name)
                        .map(|(_, g, stamp)| {
                            *stamp = now_tick;
                            std::sync::Arc::clone(g)
                        })
                    {
                        return galley;
                    }
                    let galley = ui_kit::sheet_tab_label(ui, name, active, max_w);
                    if tab_galley_cache.entries.len() >= TAB_GALLEY_LRU_CAP
                        && !tab_galley_cache.entries.contains_key(&key)
                    {
                        // LRU 淘汰最久未使用的前 1/4 条目，避免 >256 工作表每帧全清重排
                        let mut stamps: Vec<u64> =
                            tab_galley_cache.entries.values().map(|(_, _, st)| *st).collect();
                        let drop_n = (stamps.len() / 4).max(1);
                        let (_, &mut cutoff, _) = stamps.select_nth_unstable(drop_n);
                        tab_galley_cache.entries.retain(|_, (_, _, st)| *st > cutoff);
                    }
                    tab_galley_cache
                        .entries
                        .insert(key, (name.to_owned(), std::sync::Arc::clone(&galley), now_tick));
                    galley
                };
                let mut sheet_tabs: Vec<_> = self.wb.sheets.iter().enumerate()
                    .filter(|(_, sheet)| !sheet.hidden)
                    .map(|(index, sheet)| {
                        let extra = 0.0;
                        SheetTabLayout {
                            index,
                            label: cached_tab_label(ui, sheet.identity, &sheet.name, index == self.sheet_idx, (label_limit - extra).max(1.0)),
                            start: 0.0,
                            extra,
                        }
                    })
                    .collect();
                let mut revealed_active_tab = false;
                let mut tab_end = 0.0;
                for tab in &mut sheet_tabs {
                    let sheet = &self.wb.sheets[tab.index];
                    let active = tab.index == self.sheet_idx;
                    if tab.width() > scroll_rect.width() {
                        tab.label = cached_tab_label(ui, sheet.identity, &sheet.name, active, (scroll_rect.width() - tab.extra).max(1.0));
                    }
                    tab.start = tab_end;
                    tab_end += tab.width();
                    if active {
                        // 仅在切表或标签几何变化时显露活动表，手动浏览其他标签时保留滚动位置。
                        let key = (self.doc_uid, sheet.identity, tab.start.to_bits(), tab_end.to_bits(), scroll_rect.width().to_bits());
                        let id = egui::Id::new("visible_active_sheet_tab");
                        let reveal = ctx.data_mut(|data| {
                            if data.get_temp(id) == Some(key) { return false; }
                            data.insert_temp(id, key);
                            true
                        });
                        if reveal {
                            self.doc.view.tab_scroll = self.doc.view.tab_scroll.max(tab_end - scroll_rect.width()).min(tab.start);
                            revealed_active_tab = true;
                        }
                    }
                }
                ui.ctx().data_mut(|d| d.insert_temp(tab_galley_cache_id, tab_galley_cache));
                let max_tab_scroll = (tab_end - scroll_rect.width()).max(0.0);
                let overflow = max_tab_scroll > 0.5;
                self.doc.view.tab_scroll = self.doc.view.tab_scroll.clamp(0.0, max_tab_scroll);

                // 工作表标签栏平滑滚动状态（按 doc_uid 隔离，多 pass 同帧仅消费一次输入与时间步进）
                let tab_scroll_state_id = egui::Id::new("wps_sheet_tab_scroll_state");
                let mut tab_scroll_state = ctx.data_mut(|d| {
                    d.get_temp::<SheetTabScrollState>(tab_scroll_state_id).unwrap_or_default()
                });
                if tab_scroll_state.doc_uid != self.doc_uid {
                    tab_scroll_state = SheetTabScrollState {
                        doc_uid: self.doc_uid,
                        last_scroll: self.doc.view.tab_scroll,
                        ..Default::default()
                    };
                }
                if revealed_active_tab || (tab_scroll_state.last_scroll - self.doc.view.tab_scroll).abs() > 0.05 {
                    tab_scroll_state.target = None;
                    tab_scroll_state.line_wheel_streak = 0;
                    tab_scroll_state.last_scroll = self.doc.view.tab_scroll;
                }
                let is_first_pass = ctx.output(|o| o.num_completed_passes == 0);
                let smooth_tab_scroll = self.app.prefs.smooth_scroll
                    && pal.theme != crate::theme::AppTheme::HighContrast
                    && !crate::debug_flags::is_set("SC_SHOT")
                    && !crate::debug_flags::is_set("SC_DUMP");
                let (now, stable_dt) = ui.input(|ip| (ip.time, ip.stable_dt));

                // 光标悬停在底部工作表标签栏（含左右翻页/列表/新建区）且标签溢出时，滚轮平滑横向滚动标签条
                let hover_tab_bar = max_tab_scroll > 0.0
                    && !self.chrome.dialog_modal
                    && !self.app.backstage
                    && self.interaction.ctx_menu.is_none()
                    && ui.rect_contains_pointer(left_rect);
                if hover_tab_bar && is_first_pass {
                    let wheel_input = ui.input(|ip| {
                        sheet_tab_wheel_step(
                            &ip.events,
                            ip.raw_scroll_delta,
                            ip.modifiers.command || ip.modifiers.ctrl,
                            self.app.wheel_scroll_lines,
                            scroll_rect.width(),
                        )
                    });
                    if let Some((delta, discrete, is_line_wheel)) = wheel_input {
                        if apply_tab_scroll_impulse(
                            &mut self.doc.view.tab_scroll,
                            &mut tab_scroll_state,
                            delta,
                            discrete,
                            is_line_wheel,
                            smooth_tab_scroll,
                            now,
                            max_tab_scroll,
                        ) {
                            ctx.request_repaint();
                        }
                    }
                }
                if smooth_tab_scroll {
                    if is_first_pass {
                        if advance_tab_smooth_scroll(
                            &mut self.doc.view.tab_scroll,
                            &mut tab_scroll_state.target,
                            max_tab_scroll,
                            stable_dt,
                        ) {
                            ctx.request_repaint();
                        }
                    }
                } else if let Some(dest) = tab_scroll_state.target.take() {
                    self.doc.view.tab_scroll = dest.clamp(0.0, max_tab_scroll);
                }

                // 底栏工作表标签拖拽微动效状态：兄弟标签弹簧让位 + 悬浮拖拽胶囊 + Ctrl+拖拽复制 + 松手丝滑落位
                // 保持“松手才提交一次 swap_sheet_positions / copy_sheet_to”的不变量，不破坏撤销栈与局域网协同协议。
                let sheet_anim_id = egui::Id::new("wps_sheet_tab_anim_state");
                let mut sheet_anim = ctx.data_mut(|d| {
                    d.get_temp::<SheetTabAnimState>(sheet_anim_id).unwrap_or_default()
                });
                if sheet_anim.doc_uid != self.doc_uid {
                    sheet_anim = SheetTabAnimState {
                        doc_uid: self.doc_uid,
                        ..Default::default()
                    };
                }
                if !sheet_anim.offsets.is_empty() {
                    if self.wb.sheets.len() <= 8 {
                        sheet_anim
                            .offsets
                            .retain(|id, _| self.wb.sheets.iter().any(|s| s.identity == *id));
                    } else {
                        let live_ids: std::collections::HashSet<u64> =
                            self.wb.sheets.iter().map(|s| s.identity).collect();
                        sheet_anim.offsets.retain(|id, _| live_ids.contains(id));
                    }
                }

                let (pointer_pos, press_origin, dt, ctrl_copy, primary_down, primary_released, esc_pressed) = ctx.input(|i| {
                    let release_ctrl = i.events.iter().any(|ev| {
                        matches!(
                            ev,
                            egui::Event::PointerButton {
                                button: egui::PointerButton::Primary,
                                pressed: false,
                                modifiers,
                                ..
                            } if modifiers.ctrl || modifiers.command
                        )
                    });
                    (
                        i.pointer.interact_pos(),
                        i.pointer.press_origin(),
                        i.unstable_dt,
                        i.modifiers.ctrl || i.modifiers.command || release_ctrl,
                        i.pointer.primary_down(),
                        i.pointer.button_released(egui::PointerButton::Primary),
                        i.key_pressed(Key::Escape),
                    )
                });
                let mut active_drag_id = if can_drag_sheets {
                    egui::DragAndDrop::payload::<SheetTabDrag>(ctx)
                        .filter(|s| s.doc_uid == self.doc_uid)
                        .map(|s| s.sheet_id)
                } else {
                    None
                };
                if active_drag_id.is_some() && (esc_pressed || (!primary_down && !primary_released)) {
                    egui::DragAndDrop::clear_payload(ctx);
                    if esc_pressed {
                        ctx.input_mut(|i| {
                            let mods = i.modifiers;
                            i.consume_key(mods, Key::Escape);
                        });
                    }
                    active_drag_id = None;
                    sheet_anim.dragged_sheet_id = None;
                }

                // 落点区域覆盖标签滚动区、右侧新建按钮槽位及底栏右延伸区（含上下 12px 水平拖动容差）；拖出至上方网格区释放则取消。
                let tab_drop_rect = Rect::from_min_max(
                    egui::pos2(scroll_rect.left() - 8.0, left_rect.top() - 12.0),
                    egui::pos2(rect.right(), left_rect.bottom() + 12.0),
                );

                // 若上一帧刚完成松手换位或复制，用上一帧视觉 X 与新槽位 X 的差值作为初始弹簧偏移，让松手落位完全无跳变
                if !sheet_anim.pending_settle_x.is_empty() {
                    let pending = std::mem::take(&mut sheet_anim.pending_settle_x);
                    for tab in &sheet_tabs {
                        let sid = self.wb.sheets[tab.index].identity;
                        if let Some(prev_x) = pending.get(&sid) {
                            let new_slot_x = scroll_rect.left() - self.doc.view.tab_scroll + tab.start;
                            sheet_anim.offsets.insert(sid, TabSpring { x: prev_x - new_slot_x, v: 0.0 });
                        }
                    }
                }

                // 拖拽至长标签条左右边缘时自动缓速平移，方便跨多表重排或跨表复制
                if active_drag_id.is_some() && overflow {
                    if let Some(p) = pointer_pos.filter(|p| tab_drop_rect.contains(*p)) {
                        let edge = 26.0;
                        let step_dt = dt.clamp(0.0, 0.05);
                        if p.x < scroll_rect.left() + edge && self.doc.view.tab_scroll > 0.0 {
                            self.doc.view.tab_scroll = (self.doc.view.tab_scroll - 260.0 * step_dt).max(0.0);
                            tab_scroll_state.target = None;
                            ctx.request_repaint();
                        } else if p.x > scroll_rect.right() - edge && self.doc.view.tab_scroll < max_tab_scroll {
                            self.doc.view.tab_scroll = (self.doc.view.tab_scroll + 260.0 * step_dt).min(max_tab_scroll);
                            tab_scroll_state.target = None;
                            ctx.request_repaint();
                        }
                    }
                }

                let from_vis = active_drag_id.and_then(|sid| {
                    sheet_tabs.iter().position(|t| self.wb.sheets[t.index].identity == sid)
                });
                let hover_vis = from_vis.and_then(|from| {
                    if ctrl_copy {
                        return None;
                    }
                    let p = pointer_pos.filter(|p| tab_drop_rect.contains(*p))?;
                    let local_x = p.x - scroll_rect.left() + self.doc.view.tab_scroll;
                    compute_sheet_tab_drop(&sheet_tabs, self.wb.sheets.len(), from, local_x, false)
                        .and_then(|t| t.hover_vis)
                });
                let dragged_w = from_vis.map_or(0.0, |idx| sheet_tabs[idx].width());
                // 仅在拖拽让位或已有未收敛弹簧偏移时才写入/步进 `sheet_anim.offsets`，
                // 静止后自动移除归零条目，彻底消除空闲帧每帧构造 `HashSet<u64>` 与遍历全部标签。
                if from_vis.is_some() || !sheet_anim.offsets.is_empty() {
                    for (vis_i, tab) in sheet_tabs.iter().enumerate() {
                        let sid = self.wb.sheets[tab.index].identity;
                        let target_dx = match (from_vis, hover_vis) {
                            (Some(from), Some(target)) if target > from && vis_i > from && vis_i <= target => -dragged_w,
                            (Some(from), Some(target)) if target < from && vis_i >= target && vis_i < from => dragged_w,
                            _ => 0.0,
                        };
                        if target_dx.abs() > 0.01 || sheet_anim.offsets.contains_key(&sid) {
                            let sp = sheet_anim.offsets.entry(sid).or_default();
                            ui_kit::anim_spring(ctx, &mut sp.x, &mut sp.v, target_dx, TAB_SPRING_OMEGA, TAB_SPRING_ZETA);
                            if target_dx == 0.0 && sp.x.abs() < 0.05 && sp.v.abs() < 0.5 {
                                sheet_anim.offsets.remove(&sid);
                            }
                        }
                    }
                }

                let mut newly_started_drag: Option<(usize, Rect)> = None;
                let mut tab_rects: Vec<(u64, Rect, f32)> = if active_drag_id.is_some() {
                    Vec::with_capacity(sheet_tabs.len())
                } else {
                    Vec::new()
                };
                let mut dragged_source_rect: Option<Rect> = None;
                let tab_scroll_gliding = tab_scroll_state
                    .target
                    .is_some_and(|t| (t - self.doc.view.tab_scroll).abs() > 4.0)
                    || tab_scroll_state.nav_hold.is_some_and(|(_, _, held)| held);
                let suppress_tab_hover = active_drag_id.is_some() || tab_scroll_gliding;

                ui.scope_builder(egui::UiBuilder::new().max_rect(scroll_rect), |ui| {
                    ui.set_clip_rect(scroll_rect);
                    let area = egui::ScrollArea::horizontal()
                        .id_salt("sheet_tabs")
                        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
                        .auto_shrink([false, false])
                        .min_scrolled_width(0.0)
                        .enable_scrolling(false)
                        .horizontal_scroll_offset(self.doc.view.tab_scroll);
                    let out = area.show(ui, |ui| {
                        ui.horizontal(|ui| {
                            // 工作表标签水平虚拟化：只渲染可视滚动区间（±160px 缓冲）内的标签，左右用等宽空白占位保持总宽与滚动坐标精确不变。
                            let overscan = 160.0_f32;
                            let vis_min = (self.doc.view.tab_scroll - overscan).max(0.0);
                            let vis_max = self.doc.view.tab_scroll + scroll_rect.width() + overscan;
                            let (first_vis, last_vis) = if sheet_tabs.len() <= 24 {
                                (0, sheet_tabs.len())
                            } else {
                                let first = sheet_tabs
                                    .partition_point(|t| t.start + t.width() < vis_min)
                                    .min(sheet_tabs.len());
                                let last = sheet_tabs
                                    .partition_point(|t| t.start <= vis_max)
                                    .min(sheet_tabs.len());
                                (first, last.max(first))
                            };
                            let left_skip = sheet_tabs
                                .get(first_vis)
                                .map_or(tab_end, |t| t.start);
                            let vis_end_x = if last_vis > first_vis {
                                let t = &sheet_tabs[last_vis - 1];
                                t.start + t.width()
                            } else {
                                left_skip
                            };
                            let right_skip = (tab_end - vis_end_x).max(0.0);
                            if left_skip > 0.0 {
                                ui.allocate_space(Vec2::new(left_skip, tokens::size::SHEET_TAB_H));
                            }
                            for vis_i in first_vis..last_vis {
                                let tab = &sheet_tabs[vis_i];
                                let i = tab.index;
                                let sid = self.wb.sheets[i].identity;
                                let name = &self.wb.sheets[i].name;
                                let tab_color = self.wb.sheets[i].tab_color;
                                let is_grouped = self.interaction.selected_sheets.len() > 1
                                    && self.interaction.selected_sheets.contains(&i);
                                let is_dragged_tab = active_drag_id == Some(sid);
                                let ghost_source = is_dragged_tab && !ctrl_copy;
                                let visual_dx = if is_dragged_tab {
                                    0.0
                                } else {
                                    sheet_anim.offsets.get(&sid).map_or(0.0, |s| s.x)
                                };
                                // 以稳定的 sheet identity 作为 ID 作用域，防止 >24 表虚拟化窗口滑动时相邻标签的悬停/提示态错位闪烁
                                let resp = ui
                                    .push_id(sid, |ui| {
                                        ui_kit::sheet_tab_animated(
                                            ui,
                                            name,
                                            tab.label.clone(),
                                            self.sheet_idx == i,
                                            is_grouped,
                                            tab_color,
                                            visual_dx,
                                            ghost_source,
                                            suppress_tab_hover,
                                        )
                                    })
                                    .inner;
                                if active_drag_id.is_some() {
                                    tab_rects.push((sid, resp.rect, visual_dx));
                                }
                                if is_dragged_tab {
                                    dragged_source_rect = Some(resp.rect);
                                }
                                if resp.gained_focus() {
                                    resp.scroll_to_me_animation(None, egui::style::ScrollAnimation::none());
                                }
                                if can_drag_sheets && !esc_pressed && resp.drag_started_by(egui::PointerButton::Primary) {
                                    resp.dnd_set_drag_payload(SheetTabDrag { doc_uid: self.doc_uid, sheet_id: sid });
                                    newly_started_drag = Some((vis_i, resp.rect));
                                }
                                if resp.clicked() {
                                    let (ctrl, shift) = ui.input(|ip| (ip.modifiers.command, ip.modifiers.shift));
                                    if range_pick || (!ctrl && !shift) || self.can_switch_target_for_formula_ref() {
                                        self.activate_sheet_tab(i);
                                    } else if !self.finish_pending_edit() {
                                        continue;
                                    } else if ctrl {
                                        if !self.interaction.selected_sheets.contains(&self.sheet_idx) {
                                            self.interaction.selected_sheets = [self.sheet_idx].into();
                                        }
                                        if self.interaction.selected_sheets.contains(&i) {
                                            if self.interaction.selected_sheets.len() > 1 {
                                                self.interaction.selected_sheets.remove(&i);
                                                if i == self.sheet_idx {
                                                    if let Some(&first) = self.interaction.selected_sheets.iter().next() {
                                                        goto = Some(first);
                                                    }
                                                }
                                            }
                                        } else {
                                            self.interaction.selected_sheets.insert(i);
                                            goto = Some(i);
                                        }
                                        if self.interaction.selected_sheets.len() > 1 {
                                            self.status = format!(
                                                "[工作组] 已选中 {} 张工作表（同步编辑）",
                                                self.interaction.selected_sheets.len()
                                            );
                                        } else {
                                            self.interaction.clear_sheet_group();
                                        }
                                    } else {
                                        self.interaction.selected_sheets.clear();
                                        let lo = self.sheet_idx.min(i);
                                        let hi = self.sheet_idx.max(i);
                                        for s in lo..=hi {
                                            if self.wb.sheets.get(s).is_some_and(|sh| !sh.is_hidden()) {
                                                self.interaction.selected_sheets.insert(s);
                                            }
                                        }
                                        goto = Some(i);
                                        if self.interaction.selected_sheets.len() > 1 {
                                            self.status = format!(
                                                "[工作组] 已选中 {} 张工作表（同步编辑）",
                                                self.interaction.selected_sheets.len()
                                            );
                                        } else {
                                            self.interaction.clear_sheet_group();
                                        }
                                    }
                                }
                                if resp.double_clicked() && structure_unavailable.is_none() {
                                    let sheet = self.wb.sheet(i);
                                    ren = Some((sheet.identity, sheet.name.clone()));
                                }
                                if resp.secondary_clicked() && !range_pick {
                                    if self.editing.is_some() && !self.finish_pending_edit() {
                                        return;
                                    }
                                    if let Some(p) = resp.interact_pointer_pos() {
                                        self.interaction.ctx_menu = Some(CtxMenuState {
                                            pos: p,
                                            frame: ui.ctx().cumulative_pass_nr(),
                                            sub: None,
                                            kind: CtxKind::Tab,
                                            idx: i,
                                            key: 0,
                                            sub_key: 0,
                                        });
                                        ui.ctx().request_repaint();
                                    }
                                }
                            }
                            if right_skip > 0.0 {
                                ui.allocate_space(Vec2::new(right_skip, tokens::size::SHEET_TAB_H));
                            }
                        });
                    });
                    if (out.state.offset.x - self.doc.view.tab_scroll).abs() > 0.05 {
                        tab_scroll_state.target = None;
                    }
                    self.doc.view.tab_scroll = out.state.offset.x;
                });

                // 溢出边缘柔和羽化遮罩（非高对比模式），让滑动中的标签自然隐入左右边界而非生硬截断字形
                if pal.theme != crate::theme::AppTheme::HighContrast && scroll_rect.width() > 36.0 {
                    let fade_w = 14.0_f32;
                    let fade_top = scroll_rect.top() + hairline;
                    let fade_bottom = scroll_rect.bottom();
                    let paint_edge_fade = |x0: f32, x1: f32, left_col: Color32, right_col: Color32| {
                        let mut mesh = egui::Mesh::default();
                        let uv = egui::epaint::WHITE_UV;
                        mesh.vertices.extend_from_slice(&[
                            egui::epaint::Vertex { pos: egui::pos2(x0, fade_top), uv, color: left_col },
                            egui::epaint::Vertex { pos: egui::pos2(x1, fade_top), uv, color: right_col },
                            egui::epaint::Vertex { pos: egui::pos2(x1, fade_bottom), uv, color: right_col },
                            egui::epaint::Vertex { pos: egui::pos2(x0, fade_bottom), uv, color: left_col },
                        ]);
                        mesh.indices.extend_from_slice(&[0, 1, 2, 0, 2, 3]);
                        ui.painter().add(egui::Shape::mesh(mesh));
                    };
                    if self.doc.view.tab_scroll > 0.5 {
                        paint_edge_fade(
                            scroll_rect.left(),
                            (scroll_rect.left() + fade_w).min(scroll_rect.right()),
                            pal.page_bg,
                            Color32::TRANSPARENT,
                        );
                    }
                    if self.doc.view.tab_scroll + 0.5 < max_tab_scroll {
                        paint_edge_fade(
                            (scroll_rect.right() - fade_w).max(scroll_rect.left()),
                            scroll_rect.right(),
                            Color32::TRANSPARENT,
                            pal.page_bg,
                        );
                    }
                }

                let effective_drag_vis = if let Some((vis_i, src_rect)) = newly_started_drag {
                    let sid = self.wb.sheets[sheet_tabs[vis_i].index].identity;
                    let start_px = press_origin.or(pointer_pos).map_or(src_rect.center().x, |p| p.x);
                    sheet_anim.dragged_sheet_id = Some(sid);
                    sheet_anim.grab_offset_x = (start_px - src_rect.left()).clamp(0.0, src_rect.width());
                    sheet_anim.pill_x = src_rect.left();
                    dragged_source_rect = Some(src_rect);
                    Some(vis_i)
                } else {
                    from_vis
                };
                let drop_target = effective_drag_vis.and_then(|drag_vis| {
                    let p = pointer_pos.filter(|p| tab_drop_rect.contains(*p))?;
                    let local_x = p.x - scroll_rect.left() + self.doc.view.tab_scroll;
                    compute_sheet_tab_drop(&sheet_tabs, self.wb.sheets.len(), drag_vis, local_x, ctrl_copy)
                });
                let is_sheet_dragging = effective_drag_vis.is_some() && !primary_released;
                let sheet_lift_t = ui_kit::anim_drag_lift(
                    ctx,
                    egui::Id::new(("wps_sheet_drag_lift", self.doc_uid)),
                    is_sheet_dragging,
                );
                let mut drag_overlay: Option<(usize, f32, f32, Option<f32>)> = None;
                if let Some(drag_vis) = effective_drag_vis {
                    let tab = &sheet_tabs[drag_vis];
                    let i = tab.index;
                    let sid = self.wb.sheets[i].identity;
                    let w = tab.width();
                    let min_x = scroll_rect.left() - 2.0;
                    let max_x = if ctrl_copy {
                        (scroll_rect.left() - self.doc.view.tab_scroll + tab_end + 2.0)
                            .min(left_rect.right() - w + 2.0)
                            .max(min_x)
                    } else {
                        (scroll_rect.left() - self.doc.view.tab_scroll + tab_end - w + 2.0)
                            .min(scroll_rect.right() - w + 2.0)
                            .max(min_x)
                    };
                    let default_x = dragged_source_rect
                        .map_or(scroll_rect.left() - self.doc.view.tab_scroll + tab.start, |r| r.left());
                    let pill_x = pointer_pos
                        .map_or(default_x, |p| p.x - sheet_anim.grab_offset_x)
                        .clamp(min_x, max_x);
                    sheet_anim.pill_x = pill_x;

                    if primary_released {
                        let _ = egui::DragAndDrop::take_payload::<SheetTabDrag>(ctx);
                        if let Some(target) = drop_target {
                            pending_drop = Some((target.action, sid, pill_x));
                        }
                        sheet_anim.dragged_sheet_id = None;
                    } else {
                        let ind_x = drop_target.map(|t| {
                            (scroll_rect.left() - self.doc.view.tab_scroll + t.indicator_local_x)
                                .clamp(scroll_rect.left() + 1.5, scroll_rect.right() - 1.5)
                        });
                        drag_overlay = Some((drag_vis, pill_x, w, ind_x));
                    }
                } else {
                    sheet_anim.dragged_sheet_id = None;
                }
                ctx.data_mut(|d| d.insert_temp(sheet_anim_id, sheet_anim));

                // (控件序号, 方向, 是否直达端点, 名称)，按 `|<  <  >  >|` 从左到右排列；只滚动标签条，不切换活动表。
                for (slot, (i, d, to_end, label)) in [
                    (2usize, -1.0_f32, true, crate::i18n::pick("滚动到最左侧工作表标签", "Scroll to first sheet tab")),
                    (0, -1.0, false, crate::i18n::pick("工作表标签左移", "Scroll sheet tabs left")),
                    (1, 1.0, false, crate::i18n::pick("工作表标签右移", "Scroll sheet tabs right")),
                    (3, 1.0, true, crate::i18n::pick("滚动到最右侧工作表标签", "Scroll to last sheet tab")),
                ]
                .into_iter()
                .enumerate()
                {
                    let b = Rect::from_min_size(egui::pos2(content_left + slot as f32 * 24.0, left_rect.top() + 1.0), Vec2::new(24.0, 30.0));
                    let can = if d < 0.0 {
                        self.doc.view.tab_scroll > 0.5
                            || tab_scroll_state.target.is_some_and(|t| t > 0.5)
                    } else {
                        self.doc.view.tab_scroll + 0.5 < max_tab_scroll
                            || tab_scroll_state.target.is_some_and(|t| t + 0.5 < max_tab_scroll)
                    };
                    let sense = if can { Sense::click() } else { Sense::hover() };
                    let resp = ui.interact(b, egui::Id::new(("tabscroll", i)), sense);
                    ui_kit::a11y_name(&resp, label, can, None);
                    let nav_hov = ui_kit::anim_hover(ctx, resp.id.with("hov"), resp.hovered() && can);
                    let nav_bg = if resp.is_pointer_button_down_on() && can {
                        pal.pressed
                    } else {
                        ui_kit::lerp_color(Color32::TRANSPARENT, pal.hover_on_page, nav_hov)
                    };
                    if nav_bg != Color32::TRANSPARENT {
                        ui.painter().rect_filled(b.shrink(4.0), 3.0, nav_bg);
                    }
                    let mut was_continuous_hold = false;
                    if resp.is_pointer_button_down_on() && can && !to_end {
                        match tab_scroll_state.nav_hold {
                            Some((idx, start, held)) if idx == i => {
                                let elapsed = now - start;
                                if elapsed >= 0.24 {
                                    tab_scroll_state.nav_hold = Some((i, start, true));
                                    if is_first_pass {
                                        let hold_secs = (elapsed - 0.24).max(0.0) as f32;
                                        let speed = (420.0 + hold_secs * 700.0).min(960.0);
                                        let step_dt = stable_dt.clamp(0.001, 0.05);
                                        self.doc.view.tab_scroll = (self.doc.view.tab_scroll
                                            + d * speed * step_dt)
                                            .clamp(0.0, max_tab_scroll);
                                        tab_scroll_state.target = None;
                                    }
                                    ctx.request_repaint();
                                } else {
                                    if !held {
                                        ctx.request_repaint_after(std::time::Duration::from_millis(30));
                                    }
                                }
                            }
                            _ => {
                                tab_scroll_state.nav_hold = Some((i, now, false));
                                ctx.request_repaint_after(std::time::Duration::from_millis(30));
                            }
                        }
                    } else if let Some((idx, _, held)) = tab_scroll_state.nav_hold {
                        if idx == i {
                            was_continuous_hold = held;
                            tab_scroll_state.nav_hold = None;
                        }
                    }
                    if resp.clicked() && can && !was_continuous_hold {
                        let anchor = tab_scroll_state
                            .target
                            .unwrap_or(self.doc.view.tab_scroll)
                            .clamp(0.0, max_tab_scroll);
                        let boundary = if to_end {
                            None
                        } else if d < 0.0 {
                            sheet_tabs.iter().rev().find(|tab| tab.start < anchor - 0.5)
                        } else {
                            sheet_tabs.iter().find(|tab| tab.start > anchor + 0.5)
                        };
                        let edge = if d < 0.0 { 0.0 } else { max_tab_scroll };
                        let dest = boundary.map_or(edge, |tab| tab.start).clamp(0.0, max_tab_scroll);
                        if smooth_tab_scroll {
                            tab_scroll_state.target = Some(dest);
                        } else {
                            self.doc.view.tab_scroll = dest;
                            tab_scroll_state.target = None;
                        }
                        ctx.request_repaint();
                    }
                    let c = b.center();
                    let nav_col = if can {
                        ui_kit::lerp_color(pal.text_weak, pal.text, nav_hov)
                    } else {
                        pal.text_muted
                    };
                    if can {
                        ui_kit::focus_ring(ui, &resp, b.shrink(3.0), 3.0);
                        resp.on_hover_text(label);
                    }
                    match (d < 0.0, to_end) {
                        (true, true) => ui_kit::caret_first(ui, c, nav_col),
                        (true, false) => ui_kit::caret_left(ui, c, nav_col),
                        (false, false) => ui_kit::caret_right(ui, c, nav_col),
                        (false, true) => ui_kit::caret_last(ui, c, nav_col),
                    }
                }
                tab_scroll_state.last_scroll = self.doc.view.tab_scroll;
                ctx.data_mut(|d| d.insert_temp(tab_scroll_state_id, tab_scroll_state));
                let list = Rect::from_min_size(egui::pos2(content_left + 96.0, left_rect.top() + 1.0), Vec2::new(24.0, 30.0));
                let resp = ui.interact(list, egui::Id::new("sheet_list_button"), Sense::click());
                ui_kit::a11y_name(&resp, crate::i18n::pick("工作表列表", "Worksheet list"), true, None);
                let list_hov = ui_kit::anim_hover(ctx, resp.id.with("hov"), resp.hovered());
                let list_bg = ui_kit::lerp_color(Color32::TRANSPARENT, pal.hover_on_page, list_hov);
                if list_bg != Color32::TRANSPARENT {
                    ui.painter().rect_filled(list.shrink(2.0), 4.0, list_bg);
                }
                for dx in [-4.0, 0.0, 4.0] {
                    ui.painter().circle_filled(list.center() + Vec2::new(dx, 0.0), 1.3, pal.text);
                }
                ui_kit::focus_ring(ui, &resp, list.shrink(2.0), 4.0);
                if resp
                    .on_hover_text(crate::i18n::pick("打开工作表列表，可搜索表名", "Open worksheet list to search sheets"))
                    .clicked()
                {
                    self.dialogs.cell_sheet.sheet_list_query.clear();
                    self.dialogs.cell_sheet.sheet_list_open = true;
                }

                let plus_x = (scroll_rect.left() + tab_end).min(content_right);
                let nb = Rect::from_min_size(egui::pos2(plus_x, left_rect.top() + 1.0), Vec2::new(28.0, 30.0));
                let can_add = structure_unavailable.is_none();
                let nresp = ui.interact(
                    nb,
                    egui::Id::new("newsheet"),
                    if can_add && !is_sheet_dragging { Sense::click() } else { Sense::hover() },
                );
                ui_kit::a11y_name(&nresp, crate::i18n::pick("新建工作表", "New worksheet"), can_add, None);
                ui_kit::focus_ring(ui, &nresp, nb.shrink(3.0), 3.0);
                let add_hov = ui_kit::anim_hover(
                    ctx,
                    nresp.id.with("hov"),
                    !is_sheet_dragging && nresp.hovered() && can_add,
                );
                let add_bg = if !is_sheet_dragging && nresp.is_pointer_button_down_on() && can_add {
                    pal.pressed
                } else {
                    ui_kit::lerp_color(Color32::TRANSPARENT, pal.hover_on_page, add_hov)
                };
                if add_bg != Color32::TRANSPARENT {
                    ui.painter().rect_filled(nb.shrink2(Vec2::new(2.0, 4.0)), 5.0, add_bg);
                }
                let add_col = if can_add {
                    ui_kit::lerp_color(pal.text_weak, pal.text, add_hov)
                } else {
                    pal.text_muted
                };
                ui_icons::draw_mono(
                    ui.painter(),
                    Rect::from_center_size(nb.center(), Vec2::splat(13.0)),
                    Icon::Plus,
                    add_col,
                );
                if !is_sheet_dragging
                    && nresp
                        .on_hover_text(structure_unavailable.unwrap_or_else(|| crate::i18n::pick("新建工作表", "New worksheet")))
                        .clicked()
                    && can_add
                {
                    let cur = self.sheet_idx;
                    self.insert_sheet_after(cur);
                }

                // 在 `+` 新建按钮之后绘制工作表拖拽悬浮胶囊、复制 `+` 徽标与落点指示条，保证拖至末表右侧时清晰浮于最顶层
                if let Some((drag_vis, pill_x, w, ind_x)) = drag_overlay {
                    let tab = &sheet_tabs[drag_vis];
                    let i = tab.index;
                    let overlay_clip = Rect::from_min_max(
                        egui::pos2(scroll_rect.left() - 6.0, scroll_rect.top() - 6.0),
                        egui::pos2(left_rect.right() + 4.0, scroll_rect.bottom() + 6.0),
                    );
                    let overlay_painter = ui.painter().with_clip_rect(overlay_clip);
                    if let Some(x) = ind_x {
                        ui_kit::paint_sheet_tab_drop_indicator(&overlay_painter, x, scroll_rect, ctrl_copy);
                    }
                    ctx.set_cursor_icon(if ctrl_copy {
                        egui::CursorIcon::Copy
                    } else {
                        egui::CursorIcon::Grabbing
                    });
                    let pill_rect = Rect::from_min_size(
                        egui::pos2(pill_x, scroll_rect.top()),
                        Vec2::new(w, tokens::size::SHEET_TAB_H),
                    );
                    let is_grouped = self.interaction.selected_sheets.len() > 1
                        && self.interaction.selected_sheets.contains(&i);
                    ui_kit::paint_sheet_tab_face(
                        &overlay_painter,
                        pill_rect,
                        tab.label.clone(),
                        self.sheet_idx == i,
                        is_grouped,
                        0.0,
                        sheet_lift_t.max(0.15),
                        self.wb.sheets[i].tab_color,
                    );
                    if ctrl_copy {
                        ui_kit::paint_sheet_tab_copy_badge(&overlay_painter, pill_rect);
                    }
                }

                // 中央可拖动分割条
                let sresp = ui.interact(split_rect, egui::Id::new("sheet_tab_splitter"), Sense::drag());
                if sresp.hovered() || sresp.dragged() {
                    ctx.set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
                }
                let sc = split_rect.center();
                let grip_t = ui_kit::anim_hover(ctx, sresp.id.with("grip_hov"), sresp.hovered() || sresp.dragged());
                let dot_col = ui_kit::lerp_color(pal.text_muted, pal.accent, grip_t);
                for dy in [-4.0f32, 0.0, 4.0] {
                    ui.painter().circle_filled(egui::pos2(sc.x, sc.y + dy), 1.3, dot_col);
                }
                if sresp.dragged() {
                    if let Some(p) = sresp.interact_pointer_pos() {
                        self.app.sheet_tab_split_ratio = ((p.x - rect.left()) / rect.width().max(1.0)).clamp(0.2, 0.8);
                        ctx.request_repaint();
                    }
                }

                // 右侧表格横向滚动条（居中 14px 纤细导轨；光标悬停在下方横向滚动条槽区时滚动滚轮同步推动滚动条与网格，对齐 WPS 行为）
                // 本帧点表签或 `+` 时活动表已换成新表并恢复了它自己的滚动位置，而 `sx` 与边界仍属于旧表，不得写回。
                let same_sheet = self.wb.sheet(self.sheet_idx).identity == sh_id;
                let hover_hsb = same_sheet
                    && !self.chrome.dialog_modal
                    && self.interaction.ctx_menu.is_none()
                    && ui
                        .ctx()
                        .input(|ip| ip.pointer.hover_pos().is_some_and(|p| hsb_rect.contains(p)));
                if hover_hsb {
                    let (ctrl, d, now_secs) =
                        ui.input(|ip| (ip.modifiers.command, ip.raw_scroll_delta, ip.time));
                    if !ctrl {
                        if let Some(delta) = bottom_bar_wheel_scroll_delta(d) {
                            let b = make_hbounds(self.sel, self.sel_end, sx);
                            sx = if page_total_w.is_some() {
                                (sx + delta).clamp(0.0, b.hard_max_scroll)
                            } else {
                                crate::grid::scroll_bounds::apply_wheel_soft_boundary(
                                    sx,
                                    delta,
                                    b.content_max_scroll,
                                    b.hard_max_scroll,
                                    b.has_content,
                                    now_secs,
                                    &mut self.interaction.wheel_soft_stop.x,
                                )
                            };
                            self.interaction.scroll_target = None;
                            ctx.request_repaint();
                        }
                    }
                }
                let hb = make_hbounds(self.sel, self.sel_end, sx);
                let hsb_bar = Rect::from_center_size(
                    hsb_rect.center(),
                    Vec2::new((hsb_rect.width() - 10.0).max(16.0), 14.0),
                );
                let sb_res = {
                    let wb_ref = &self.wb;
                    let sheet_i = self.sheet_idx;
                    let mut tip = |scroll_px: f32, fine: bool| {
                        crate::grid::scroll_bounds::format_horizontal_drag_tooltip(
                            wb_ref,
                            sheet_i,
                            &cols,
                            frozen_w,
                            fx,
                            scroll_px,
                            fine,
                        )
                    };
                    let drag_tooltip: Option<&mut dyn FnMut(f32, bool) -> String> =
                        if self.doc.view.view_mode == 0 && page_total_w.is_none() {
                            Some(&mut tip)
                        } else {
                            None
                        };
                    crate::scrollbar_ex(
                        ui,
                        "hsb",
                        hsb_bar,
                        true,
                        &mut sx,
                        hb.scrollbar_total,
                        hb.body_view,
                        crate::ScrollbarOptions {
                            hard_max: Some(hb.hard_max_scroll),
                            drag_tooltip,
                        },
                    )
                };
                let clamped_sx = sx.clamp(0.0, hb.hard_max_scroll);
                if same_sheet {
                    self.doc.view.scroll.x = clamped_sx;
                }
                if same_sheet && (sb_res.changed || sb_res.dragging) {
                    self.interaction.scroll_target = None;
                    self.interaction
                        .wheel_soft_stop
                        .on_external_scroll(true, clamped_sx, hb.content_max_scroll);
                }

                if let Some((drop_action, dragged_sid, drop_pill_x)) = pending_drop {
                    match drop_action {
                        SheetTabDropAction::Move { from, to } => {
                            if self.swap_sheet_positions(from, to)
                                && self.wb.sheets.get(to).is_some_and(|s| s.identity == dragged_sid)
                            {
                                ctx.data_mut(|d| {
                                    let mut anim = d
                                        .get_temp::<SheetTabAnimState>(sheet_anim_id)
                                        .unwrap_or_default();
                                    if anim.doc_uid == self.doc_uid {
                                        for (rec_sid, rec_rect, rec_dx) in &tab_rects {
                                            let vx = if *rec_sid == dragged_sid {
                                                drop_pill_x
                                            } else {
                                                rec_rect.left() + *rec_dx
                                            };
                                            anim.pending_settle_x.insert(*rec_sid, vx);
                                        }
                                        d.insert_temp(sheet_anim_id, anim);
                                    }
                                });
                            }
                        }
                        SheetTabDropAction::Copy { from, target } => {
                            let prev_len = self.wb.sheets.len();
                            if self.copy_sheet_to(from, target) && self.wb.sheets.len() == prev_len + 1 {
                                let inserted_idx = target.min(prev_len);
                                let new_sid = self.wb.sheets.get(inserted_idx).map(|s| s.identity);
                                ctx.data_mut(|d| {
                                    let mut anim = d
                                        .get_temp::<SheetTabAnimState>(sheet_anim_id)
                                        .unwrap_or_default();
                                    if anim.doc_uid == self.doc_uid {
                                        for (rec_sid, rec_rect, rec_dx) in &tab_rects {
                                            anim.pending_settle_x
                                                .insert(*rec_sid, rec_rect.left() + *rec_dx);
                                        }
                                        if let Some(nsid) = new_sid {
                                            anim.pending_settle_x.insert(nsid, drop_pill_x);
                                        }
                                        d.insert_temp(sheet_anim_id, anim);
                                    }
                                });
                            }
                        }
                    }
                }
                if let Some(i) = goto {
                    if i != self.sheet_idx {
                        self.switch_sheet_view(i);
                    }
                }
                if let Some(target) = ren {
                    self.dialogs.cell_sheet.rename_sheet = Some(target);
                }
            });
    }
}

impl crate::ribbon::ui::CompactRibbonHost for SheetApp {
    fn compact_current_style(&self) -> sheetcore::style::CellStyle {
        if self.is_inline_rich_editing() {
            return self.ribbon_font_style_and_mixed().0;
        }
        self.current_style()
    }

    fn compact_font_size_mixed(&self) -> (bool, bool) {
        if self.is_inline_rich_editing() {
            let (_, m) = self.ribbon_font_style_and_mixed();
            return (m.font, m.size);
        }
        (false, false)
    }

    fn compact_restore_editor_focus(&mut self) {
        if self.is_inline_rich_editing() {
            self.restore_editor_focus_after_popup();
        }
    }

    fn compact_ctl_state(
        &self,
        id: &str,
        cur: &sheetcore::style::CellStyle,
    ) -> crate::ribbon::CtlState {
        self.ctl_state_with_style(id, cur)
    }

    fn compact_is_frozen(&self) -> bool {
        self.wb.sheet(self.sheet_idx).freeze.is_some()
    }

    fn compact_is_ai_open(&self, ctx: &egui::Context) -> bool {
        self.ai.open && ui_kit::workspace_panels::visible(ctx, self.doc_uid, true)
    }

    fn compact_run_action(&mut self, action: &str, ctx: &egui::Context) {
        self.ribbon_action(action, ctx);
    }

    fn compact_toggle_ai(&mut self, ctx: &egui::Context) {
        self.toggle_ai_from_ui(ctx);
    }

    fn compact_toggle_color_popup(&mut self, want_font: bool, pos: egui::Pos2) {
        self.chrome.ribbon_sub = None;
        self.chrome.ribbon_popup = None;
        self.chrome.color_popup_pos = Some(pos);
        self.chrome.color_popup = if self.chrome.color_popup == Some(want_font) {
            None
        } else {
            Some(want_font)
        };
    }

    fn compact_font_combo_state_mut(&mut self) -> (&mut String, &mut bool, &mut bool) {
        (
            &mut self.chrome.font_buf,
            &mut self.chrome.font_menu,
            &mut self.chrome.size_menu,
        )
    }

    fn compact_size_combo_state_mut(&mut self) -> (&mut String, &mut bool, &mut bool) {
        (
            &mut self.chrome.size_buf,
            &mut self.chrome.size_menu,
            &mut self.chrome.font_menu,
        )
    }

    fn compact_set_font(&mut self, font: String) {
        if self.apply_inline_font_name(font.clone()) {
            return;
        }
        let repeat_font = font.clone();
        let before_id = self.undo.top_undo_id();
        let gen_before = self.doc_gen;
        if crate::cell_edit_ops::apply_style_uniform(self, move |s| s.font = font.clone()) {
            let after_id = self.undo.top_undo_id();
            if after_id != before_id {
                self.sync_sel_rows_for_wrap(true, true, None, after_id);
            }
            if self.doc_gen != gen_before {
                self.set_repeat_action(crate::RepeatAction::FontName(repeat_font));
            }
        }
    }

    fn compact_set_font_size(&mut self, size: f32) {
        if !size.is_finite() {
            return;
        }
        if self.apply_inline_font_size(size) {
            return;
        }
        let before_id = self.undo.top_undo_id();
        let gen_before = self.doc_gen;
        if crate::cell_edit_ops::apply_style_uniform(self, move |s| s.size = size) {
            let after_id = self.undo.top_undo_id();
            if after_id != before_id {
                self.sync_sel_rows_for_wrap(true, true, None, after_id);
            }
            if self.doc_gen != gen_before {
                self.set_repeat_action(crate::RepeatAction::FontSize(size));
            }
        }
    }
}

#[cfg(test)]
#[test]
fn backup_time_follows_its_source_even_when_the_result_arrives_parked() {
    use eframe::egui;
    fn has(shape: &egui::Shape, needle: &str) -> bool {
        match shape {
            egui::Shape::Text(t) => t.galley.text().starts_with(needle),
            egui::Shape::Vec(v) => v.iter().any(|s| has(s, needle)),
            _ => false,
        }
    }
    for parked in [false, true] {
        let env = crate::test_env::TestEnv::new("backup-pill-tab");
        env.sc("SC_AUTO_SHARE", "0");
        let ctx = egui::Context::default();
        let mut a = crate::SheetApp::new_with_context(&ctx, None);
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        a.doc.collab.auto_share = false;
        a.app.autosave = false;
        a.app.prefs.backup_enabled = false;
        let uid = a.doc_uid;
        a.wb.sheets[0].set(
            0,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Number(7.),
                formula: None,
            },
        );
        a.app
            .backup_center
            .set_worker_paused_for_test(Some(&ctx), true);
        a.trigger_manual_backup_now(String::new());
        assert!(a.app.backup_center.is_busy());
        let source = a.app.backup_center.doc_key_and_id(uid, None).1;
        if parked {
            a.open_in_new_tab(std::path::PathBuf::new());
        }
        a.app
            .backup_center
            .set_worker_paused_for_test(Some(&ctx), false);
        for _ in 0..2000 {
            if !a.app.backup_center.is_busy() {
                break;
            }
            a.tick_backup_center(&ctx);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(!a.app.backup_center.is_busy());
        if !parked {
            a.open_in_new_tab(std::path::PathBuf::new());
        }
        // Changing the path without a corresponding backup must not carry
        // over the successful draft badge, even if the UID survived Save As.
        assert!(a.app.backup_center.last_backup_hhmm(uid, None).is_some());
        assert!(a.app.backup_center.last_backup_hhmm(uid, Some(&env.path("saved.xlsx"))).is_none());
        let other = a.app.backup_center.doc_key_and_id(a.doc_uid, None).1;
        assert_ne!(source, other);
        let v =
            sheetcore::backup::vault::Vault::open(crate::backup_center::storage_root().unwrap())
                .unwrap();
        let snaps = v.list_snapshots(&source).unwrap();
        let path = env.path("copy.xlsx");
        v.export_snapshot(&source, &snaps[0].snap_id, &path)
            .unwrap();
        assert_eq!(
            sheetcore::xlsx::load(&path).unwrap().sheet(0).value(0, 0),
            sheetcore::Value::Number(7.)
        );
        assert!(v.list_snapshots(&other).unwrap().is_empty());
        for tab in [1, 0, 1] {
            a.switch_tab(tab);
            assert_eq!(a.doc_uid == uid, tab == 0);
            let out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1320., 860.),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| a.draw_backup_status_pill(ui));
                },
            );
            let found = |needle| out.shapes.iter().any(|s| has(&s.shape, needle));
            assert_eq!(found(crate::i18n::pick("已备份 ", "Backed up ")), tab == 0);
            if tab == 1 {
                assert!(found(crate::i18n::pick("备份中心", "Backup")));
            }
        }
    }
}
