//! Modern Fluent-2 / Lucide-grade icon system for CELLAN.
//!
//! All 166 icons are pre-rasterized from clean 24×24 smooth-Bezier, round-cap
//! SVGs (Lucide ISC + matching custom spreadsheet SVGs, see
//! `assets/icons/modern/LICENSE-LUCIDE.txt` and `scripts/build_modern_icons.py`)
//! into two supersampled, stroke-tuned L8 grayscale alpha atlases:
//! - 64×64 per cell (`stroke-width="1.70"`) for 20–32px ribbon & dialog icons
//! - 32×32 per cell (`stroke-width="1.95"`) for crisp 12–18px small icons
//! plus compact disjoint semantic duotone/accent overlay atlases tinted
//! dynamically at runtime from [`crate::theme::ThemePalette`] across Light,
//! EyeCare, Dark, and HighContrast themes.

mod atlas_meta;

use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, Ordering},
};

use eframe::egui::{self, Color32, Painter, Pos2, Rect, TextureHandle, TextureOptions, Vec2};

use crate::theme::{AppTheme, ThemePalette};
use atlas_meta::{
    ACCENT_COLS, ACCENT_ROWS, ColorRole, ColorSpec, MONO_COLS, MONO_ROWS, color_spec, icon_index,
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Icon {
    Open,
    Save,
    SaveAs,
    Print,
    Undo,
    Redo,
    Paste,
    Cut,
    Copy,
    Brush,
    Fill,
    FontColor,
    AlignL,
    AlignC,
    AlignR,
    Top,
    Middle,
    Bottom,
    Wrap,
    Merge,
    Border,
    Currency,
    Percent,
    Comma,
    SortAsc,
    SortDesc,
    Filter,
    Find,
    Chart,
    Image,
    Table,
    Comment,
    Pivot,
    Link,
    Revision,
    Zoom,
    Calc,
    Sheet,
    Share,
    Fx,
    Sum,
    Grid,
    /// 文档标签条左侧的「回开始页」
    Home,
    Close,
    Plus,
    Refresh,
    DecInc,
    DecDec,
    FontGrow,
    FontShrink,
    TextDir,
    HeaderFooter,
    DocLink,
    GroupRows,
    UngroupRows,
    ShowDetail,
    HideDetail,
    Validation,
    SplitColumns,
    RemoveDup,
    Consolidate,
    ImportCsv,
    ImportBook,
    WhatIf,
    OutlineLevels,
    GoalSeek,
    Scenario,
    Eye,
    EyeOff,
    PageLayout,
    PageBreak,
    NormalView,
    ShowHeadings,
    FormulaBar,
    TextSpill,
    ViewPane,
    Pin,
    NewView,
    ZoomSelection,
    FormulaView,
    ErrorCheck,
    NameTag,
    WatchPane,
    Spelling,
    CommentPrev,
    CommentNext,
    ShowComment,
    A11y,
    Online,
    AutoShare,
    Help,
    About,
    Orientation,
    PaperSize,
    PrintGrid,
    PrintHeadings,
    PrintArea,
    PivotRefresh,
    PivotOptions,
    ChartList,
    FolderPlus,
    AppDefault,
    AppAdd,
    PdfExport,
    HostTakeover,
    UpdateCheck,
    FormatCells,
    TextVerticalDraw,
    TextBoxDraw,
    CalcSheet,
    SheetRef,
    FilterReapply,
    SortDialog,
    ShowChanges,
    SheetViewSwitch,
    Zoom100,
    ZoomDialog,
    ZoomIn,
    Unfreeze,
    TableToRange,
    SparkEdit,
    ChartEdit,
    RichText,
    Freeze,
    FreezeRow,
    FreezeCol,
    Lock,
    /// 条件格式：三条彩色数据条
    Cf,
    /// 橡皮擦（清除）
    Eraser,
    /// 清除格式：A + 橡皮
    ClearFmt,
    /// 增加缩进
    IndentInc,
    /// 减少缩进
    IndentDec,
    /// 符号（Ω）
    Symbol,
    /// 简体（「简」字图标）
    ZhS,
    /// 繁体（「繁」字图标）
    ZhT,
    /// 追踪引用单元格：方块 + 指向它的箭头
    TraceIn,
    /// 追踪从属单元格：方块 + 离开它的箭头
    TraceOut,
    /// 迷你图-折线
    SparkLine,
    /// 迷你图-柱形
    SparkColumn,
    /// 迷你图-盈亏
    SparkLoss,
    /// 文本框：带文字线的方框 + 角上的小 T
    TextBox,
    /// 新建文件：空白页 + 绿色加号（和「插入」的纯加号分开）
    NewFile,
    /// 宏：代码页 + 绿色播放三角
    Macro,
    /// 运行宏：绿色播放键
    MacroRun,
    /// VBA 编辑器：代码窗口
    Code,
    /// 并排比较：两页 + 对向箭头
    Compare,
    /// 同步滚动：两页 + 上下双箭头
    SyncScroll,
    /// 标识无效数据：红圈 + 感叹号
    InvalidCircle,
    /// 粘贴仅数值（123 矢量符号）
    PasteValues123,
    /// 删除线（S + 横线）
    StrikeThrough,
    /// 聚光灯（阅读模式）
    Spotlight,
    /// 拆分窗格
    SplitPanes,
    /// 高亮重复项
    HighlightDup,
    /// 拒绝录入重复项
    RejectDup,
    /// 合并相同单元格
    MergeSame,
    /// AI 助手（双四角星）
    AiSparkle,
    /// 插入单元格/行列
    InsertCell,
    /// 删除单元格/行列
    DeleteCell,
    /// 单元格样式卡片
    CellStyle,
    /// 函数分类手册
    FnBook,
    /// 转置粘贴（行列互换）
    Transpose,
    /// 粘贴链接（剪贴板 + 链接环）
    PasteLink,
    /// 粘贴/复制为图片
    PastePic,
    /// 无边框粘贴
    NoBorder,
    /// 保留源列宽
    ColWidth,
    /// 通用设置 / 选项（标准 Lucide 齿轮）
    Settings,
    /// 粘贴值到可见单元格（剪贴板 + 2×2 可见单元格网格）
    PasteValuesVisible,
}

/// 全部图标（保持既有 163 项公开清单兼容；图集覆盖全部 167 个枚举变体）
pub const ALL_ICONS: [Icon; 163] = [
    Icon::Open, Icon::Save, Icon::SaveAs, Icon::Print, Icon::Undo, Icon::Redo,
    Icon::Paste, Icon::Cut, Icon::Copy, Icon::Brush, Icon::Fill, Icon::FontColor,
    Icon::AlignL, Icon::AlignC, Icon::AlignR, Icon::Top, Icon::Middle, Icon::Bottom,
    Icon::Wrap, Icon::Merge, Icon::Border, Icon::Currency, Icon::Percent, Icon::Comma,
    Icon::SortAsc, Icon::SortDesc, Icon::Filter, Icon::Find, Icon::Chart, Icon::Image,
    Icon::Table, Icon::Comment, Icon::Pivot, Icon::Link, Icon::Revision, Icon::Zoom,
    Icon::Calc, Icon::Sheet, Icon::Share, Icon::Fx, Icon::Sum, Icon::Grid,
    Icon::Close, Icon::Plus, Icon::Refresh, Icon::DecInc, Icon::DecDec, Icon::FontGrow,
    Icon::FontShrink, Icon::TextDir, Icon::HeaderFooter, Icon::DocLink, Icon::GroupRows, Icon::UngroupRows,
    Icon::ShowDetail, Icon::HideDetail, Icon::Validation, Icon::SplitColumns, Icon::RemoveDup, Icon::Consolidate,
    Icon::ImportCsv, Icon::ImportBook, Icon::WhatIf, Icon::OutlineLevels, Icon::GoalSeek, Icon::Scenario,
    Icon::Eye, Icon::EyeOff, Icon::PageLayout, Icon::PageBreak, Icon::NormalView, Icon::ShowHeadings,
    Icon::FormulaBar, Icon::TextSpill, Icon::ViewPane, Icon::Pin, Icon::NewView, Icon::ZoomSelection,
    Icon::FormulaView, Icon::ErrorCheck, Icon::NameTag, Icon::WatchPane, Icon::Spelling, Icon::CommentPrev,
    Icon::CommentNext, Icon::ShowComment, Icon::Online, Icon::AutoShare, Icon::Help, Icon::About,
    Icon::Orientation, Icon::PaperSize, Icon::PrintGrid, Icon::PrintHeadings, Icon::PrintArea, Icon::PivotRefresh,
    Icon::PivotOptions, Icon::ChartList, Icon::FolderPlus, Icon::AppDefault, Icon::AppAdd, Icon::PdfExport,
    Icon::HostTakeover, Icon::UpdateCheck, Icon::FormatCells, Icon::TextVerticalDraw, Icon::TextBoxDraw, Icon::CalcSheet,
    Icon::SheetRef, Icon::FilterReapply, Icon::SortDialog, Icon::ShowChanges, Icon::SheetViewSwitch, Icon::ZoomDialog,
    Icon::ZoomIn, Icon::Unfreeze, Icon::TableToRange, Icon::SparkEdit, Icon::ChartEdit, Icon::RichText,
    Icon::Freeze, Icon::FreezeRow, Icon::FreezeCol, Icon::Lock, Icon::Cf, Icon::Eraser,
    Icon::ClearFmt, Icon::IndentInc, Icon::IndentDec, Icon::Symbol, Icon::ZhS, Icon::ZhT,
    Icon::TraceIn, Icon::TraceOut, Icon::SparkLine, Icon::SparkColumn, Icon::SparkLoss, Icon::TextBox,
    Icon::NewFile, Icon::Macro, Icon::MacroRun, Icon::Code, Icon::Compare, Icon::SyncScroll,
    Icon::InvalidCircle, Icon::Home, Icon::PasteValues123, Icon::StrikeThrough,
    Icon::Spotlight, Icon::SplitPanes, Icon::HighlightDup, Icon::RejectDup,
    Icon::MergeSame, Icon::AiSparkle, Icon::InsertCell, Icon::DeleteCell,
    Icon::CellStyle, Icon::FnBook, Icon::Transpose, Icon::PasteLink,
    Icon::PastePic, Icon::NoBorder, Icon::ColWidth,
];

/// 图标总表：给「对照表」和自检用
pub const SHEET_ICONS: [Icon; 46] = [
    Icon::AlignC, Icon::AlignL, Icon::AlignR, Icon::Border, Icon::Bottom, Icon::Brush,
    Icon::Cf, Icon::Chart, Icon::ClearFmt, Icon::Close, Icon::Comma, Icon::Comment,
    Icon::Copy, Icon::Currency, Icon::Cut, Icon::Eraser, Icon::Fill, Icon::Filter,
    Icon::Find, Icon::FontColor, Icon::FontGrow, Icon::FontShrink, Icon::Freeze, Icon::Grid,
    Icon::Image, Icon::IndentDec, Icon::IndentInc, Icon::Link, Icon::Lock, Icon::Merge,
    Icon::Middle, Icon::Open, Icon::Paste, Icon::Percent, Icon::Pivot, Icon::Print,
    Icon::Refresh, Icon::SaveAs, Icon::SortAsc, Icon::SortDesc, Icon::Sum, Icon::Symbol,
    Icon::Table, Icon::Top, Icon::Wrap, Icon::Zoom,
];

pub(crate) const RIBBON_COMMANDS: &str = "cellan_ribbon_commands";

// ---------------------------------------------------------------- Embedded Atlases

const ATLAS_MONO_64_PNG: &[u8] = include_bytes!("../../../../assets/icons/modern/atlas_64.png");
const ATLAS_MONO_32_PNG: &[u8] = include_bytes!("../../../../assets/icons/modern/atlas_32.png");
const ATLAS_ACCENT_64_PNG: &[u8] = include_bytes!("../../../../assets/icons/modern/accent_64.png");
const ATLAS_ACCENT_32_PNG: &[u8] = include_bytes!("../../../../assets/icons/modern/accent_32.png");

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum AtlasSlot {
    Mono64 = 0,
    Mono32 = 1,
    Accent64 = 2,
    Accent32 = 3,
}

impl AtlasSlot {
    const ALL: [Self; 4] = [Self::Mono64, Self::Mono32, Self::Accent64, Self::Accent32];

    /// Prewarm heaviest 64px atlases first so an immediate Frame 1 drawing small 32px
    /// titlebar/toolbar icons first decodes disjoint 32px `OnceLock` slots in parallel.
    const PREWARM_ORDER: [Self; 4] = [
        Self::Accent64,
        Self::Mono64,
        Self::Accent32,
        Self::Mono32,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Mono64 => "cellan_icons_mono_64",
            Self::Mono32 => "cellan_icons_mono_32",
            Self::Accent64 => "cellan_icons_accent_64",
            Self::Accent32 => "cellan_icons_accent_32",
        }
    }

    fn png_bytes(self) -> &'static [u8] {
        match self {
            Self::Mono64 => ATLAS_MONO_64_PNG,
            Self::Mono32 => ATLAS_MONO_32_PNG,
            Self::Accent64 => ATLAS_ACCENT_64_PNG,
            Self::Accent32 => ATLAS_ACCENT_32_PNG,
        }
    }

    fn cache_slot(self) -> &'static OnceLock<Arc<egui::ColorImage>> {
        static MONO_64: OnceLock<Arc<egui::ColorImage>> = OnceLock::new();
        static MONO_32: OnceLock<Arc<egui::ColorImage>> = OnceLock::new();
        static ACCENT_64: OnceLock<Arc<egui::ColorImage>> = OnceLock::new();
        static ACCENT_32: OnceLock<Arc<egui::ColorImage>> = OnceLock::new();

        match self {
            Self::Mono64 => &MONO_64,
            Self::Mono32 => &MONO_32,
            Self::Accent64 => &ACCENT_64,
            Self::Accent32 => &ACCENT_32,
        }
    }

    fn all_decoded() -> bool {
        Self::ALL
            .iter()
            .all(|slot| slot.cache_slot().get().is_some())
    }

    fn decoded(self) -> &'static Arc<egui::ColorImage> {
        self.cache_slot()
            .get_or_init(|| decode_l8_alpha_atlas(self.png_bytes()))
    }
}

static PREWARM_STARTED: AtomicBool = AtomicBool::new(false);

/// Kick off a one-shot background thread to decode the 4 embedded icon atlases into their
/// process-global `OnceLock` slots before the first Ribbon frame renders.
///
/// Non-blocking and idempotent: callers never wait here, repeated calls return immediately via
/// atomic/OnceLock checks, and if Frame 1 arrives before prewarm finishes, `AtlasSlot::decoded()`
/// transparently joins the per-slot `OnceLock` with zero blank icons and zero visual pop-in.
pub(crate) fn prewarm_async() {
    if AtlasSlot::all_decoded() || PREWARM_STARTED.load(Ordering::Acquire) {
        return;
    }
    if PREWARM_STARTED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let spawn_res = std::thread::Builder::new()
        .name("cellan-icon-atlas-prewarm".to_owned())
        .spawn(|| {
            for slot in AtlasSlot::PREWARM_ORDER {
                let _ = slot.decoded();
            }
        });
    if spawn_res.is_err() {
        PREWARM_STARTED.store(false, Ordering::Release);
    }
}

/// Decode a single-channel L8 grayscale alpha atlas into premultiplied white-alpha pixels `(a, a, a, a)`.
fn decode_l8_alpha_atlas(bytes: &'static [u8]) -> Arc<egui::ColorImage> {
    use image::ImageDecoder as _;

    let (width, height, raw) =
        match image::codecs::png::PngDecoder::new(std::io::Cursor::new(bytes)) {
            Ok(decoder) if decoder.color_type() == image::ColorType::L8 => {
                let (w, h) = decoder.dimensions();
                let mut buf = vec![0u8; decoder.total_bytes() as usize];
                decoder
                    .read_image(&mut buf)
                    .expect("embedded modern icon atlas PNG must decode");
                (w as usize, h as usize, buf)
            }
            _ => {
                let luma = image::load_from_memory_with_format(bytes, image::ImageFormat::Png)
                    .expect("embedded modern icon atlas PNG must decode")
                    .into_luma8();
                let (w, h) = (luma.width() as usize, luma.height() as usize);
                (w, h, luma.into_raw())
            }
        };
    let pixels = raw
        .iter()
        .map(|&a| Color32::from_rgba_premultiplied(a, a, a, a))
        .collect();
    Arc::new(egui::ColorImage {
        size: [width, height],
        pixels,
    })
}

fn atlas_texture_id(ctx: &egui::Context, slot: AtlasSlot) -> egui::TextureId {
    let id = egui::Id::new(("cellan_modern_icon_atlas_v1", slot as u8));
    if let Some(handle) = ctx.data(|d| d.get_temp::<TextureHandle>(id)) {
        return handle.id();
    }
    let handle = ctx.load_texture(slot.label(), Arc::clone(slot.decoded()), TextureOptions::LINEAR);
    let tid = handle.id();
    ctx.data_mut(|d| d.insert_temp(id, handle));
    tid
}

/// Choose the 32px stroke-tuned atlas for small physical targets (<=24px) and 64px supersampled atlas above.
#[inline]
fn use_small_atlas(rect: Rect, ppp: f32) -> bool {
    let dev_px = rect.width().min(rect.height()) * ppp.max(1.0);
    dev_px <= 24.0
}

#[inline]
fn cell_uv(index: usize, cols: u32, rows: u32, cell_px: u32) -> Rect {
    let col = (index as u32) % cols;
    let row = (index as u32) / cols;
    let atlas_w = (cols * cell_px) as f32;
    let atlas_h = (rows * cell_px) as f32;
    // Half-texel inset ensures TextureOptions::LINEAR never samples across neighboring cells.
    let x0 = (col * cell_px) as f32 + 0.5;
    let y0 = (row * cell_px) as f32 + 0.5;
    let x1 = ((col + 1) * cell_px) as f32 - 0.5;
    let y1 = ((row + 1) * cell_px) as f32 - 0.5;
    Rect::from_min_max(
        Pos2::new(x0 / atlas_w, y0 / atlas_h),
        Pos2::new(x1 / atlas_w, y1 / atlas_h),
    )
}

#[inline]
fn snapped_square(rect: Rect, ppp: f32) -> Rect {
    let ppp = ppp.max(1.0);
    let raw = rect.width().min(rect.height()).max(1.0);
    let side = (raw * ppp).round().max(1.0) / ppp;
    let min_x = ((rect.center().x - side * 0.5) * ppp).round() / ppp;
    let min_y = ((rect.center().y - side * 0.5) * ppp).round() / ppp;
    Rect::from_min_size(Pos2::new(min_x, min_y), Vec2::splat(side))
}

#[inline]
fn soft_tint(rgb: Color32, alpha: u8) -> Color32 {
    let [r, g, b, _] = rgb.to_srgba_unmultiplied();
    Color32::from_rgba_unmultiplied(r, g, b, alpha)
}

#[inline]
fn resolve_role(role: ColorRole, base_text: Color32, pal: ThemePalette) -> Color32 {
    let dark = pal.theme.is_dark();
    let hc = pal.theme == AppTheme::HighContrast;
    match role {
        ColorRole::Text => base_text,
        ColorRole::TextWeak => pal.text_weak,
        ColorRole::Accent => pal.accent,
        ColorRole::Info => pal.info_fg,
        ColorRole::Warn => pal.warn_fg,
        ColorRole::Err => pal.err_fg,
        ColorRole::AccentSoft => {
            if hc {
                Color32::TRANSPARENT
            } else {
                soft_tint(pal.accent, if dark { 56 } else { 44 })
            }
        }
        ColorRole::InfoSoft => {
            if hc {
                Color32::TRANSPARENT
            } else {
                soft_tint(pal.info_fg, if dark { 52 } else { 40 })
            }
        }
        ColorRole::WarnSoft => {
            if hc {
                Color32::TRANSPARENT
            } else if dark {
                soft_tint(pal.warn_fg, 54)
            } else {
                // Warm amber duotone tint reads cleaner than muddy dark ochre on light surfaces.
                Color32::from_rgba_unmultiplied(245, 176, 36, 52)
            }
        }
        ColorRole::ErrSoft => {
            if hc {
                Color32::TRANSPARENT
            } else {
                soft_tint(pal.err_fg, if dark { 52 } else { 40 })
            }
        }
    }
}

#[inline]
fn paint_quad(p: &Painter, rect: Rect, tid: egui::TextureId, uv: Rect, tint: Color32) {
    p.add(egui::epaint::RectShape::filled(rect, 0.0, tint).with_texture(tid, uv));
}

fn paint_mono(p: &Painter, rect: Rect, icon: Icon, color: Color32) {
    if rect.width() <= 0.0 || rect.height() <= 0.0 {
        return;
    }
    let ppp = p.pixels_per_point().max(1.0);
    let draw_rect = snapped_square(rect, ppp);
    let small = use_small_atlas(draw_rect, ppp);
    let (slot, cell_px) = if small {
        (AtlasSlot::Mono32, 32)
    } else {
        (AtlasSlot::Mono64, 64)
    };
    let tid = atlas_texture_id(p.ctx(), slot);
    let uv = cell_uv(icon_index(icon), MONO_COLS, MONO_ROWS, cell_px);
    paint_quad(p, draw_rect, tid, uv, color);
}

fn paint_semantic(p: &Painter, rect: Rect, icon: Icon, base_text: Color32, pal: ThemePalette) {
    if rect.width() <= 0.0 || rect.height() <= 0.0 {
        return;
    }
    let Some(ColorSpec {
        replace_base,
        layers,
    }) = color_spec(icon)
    else {
        paint_mono(p, rect, icon, base_text);
        return;
    };

    let ppp = p.pixels_per_point().max(1.0);
    let draw_rect = snapped_square(rect, ppp);
    let small = use_small_atlas(draw_rect, ppp);
    let (mono_slot, accent_slot, cell_px) = if small {
        (AtlasSlot::Mono32, AtlasSlot::Accent32, 32)
    } else {
        (AtlasSlot::Mono64, AtlasSlot::Accent64, 64)
    };
    let accent_tid = atlas_texture_id(p.ctx(), accent_slot);

    for layer in layers {
        let tint = resolve_role(layer.role, base_text, pal);
        if tint == Color32::TRANSPARENT {
            continue;
        }
        let uv = cell_uv(layer.cell as usize, ACCENT_COLS, ACCENT_ROWS, cell_px);
        paint_quad(p, draw_rect, accent_tid, uv, tint);
    }

    if !replace_base {
        let mono_tid = atlas_texture_id(p.ctx(), mono_slot);
        let uv = cell_uv(icon_index(icon), MONO_COLS, MONO_ROWS, cell_px);
        paint_quad(p, draw_rect, mono_tid, uv, base_text);
    }
}

/// Curated set of ribbon icons whose color carries semantic meaning inside the ribbon.
#[inline]
fn is_ribbon_semantic(icon: Icon) -> bool {
    use Icon::*;
    matches!(
        icon,
        FontColor
            | Fill
            | Chart
            | Image
            | Cf
            | CellStyle
            | InsertCell
            | DeleteCell
            | ErrorCheck
            | InvalidCircle
            | PdfExport
            | AiSparkle
            | A11y
            | Save
            | Paste
            | Open
            | FolderPlus
            | Share
            | Comment
    )
}

#[cfg(feature = "legacy_png_icons")]
fn use_bitmap() -> bool {
    static FLAG: OnceLock<bool> = OnceLock::new();
    *FLAG.get_or_init(|| {
        std::env::var("SC_ICONS")
            .map(|v| v.eq_ignore_ascii_case("bitmap"))
            .unwrap_or(false)
    })
}

// ---------------------------------------------------------------- Public API

/// 单色绘制：使用调用方指定颜色，严格落在 `rect` 内（状态栏、内联按钮等）。
pub fn draw(p: &Painter, rect: Rect, icon: Icon, color: Color32) {
    paint_mono(p, rect, icon, color);
}

/// 单色绘制：忽略图标内置配色，整枚用 `color`（标签条、标题栏、中性工具图标）。
pub fn draw_mono(p: &Painter, rect: Rect, icon: Icon, color: Color32) {
    paint_mono(p, rect, icon, color);
}

/// 对照表用：单色现代图标（不回落 legacy 位图）。
pub fn draw_vec(p: &Painter, rect: Rect, icon: Icon, color: Color32) {
    paint_mono(p, rect, icon, color);
}

/// 对照表用：语义彩色版（和正式界面一致）。
pub fn draw_vec_color(p: &Painter, rect: Rect, icon: Icon) {
    let pal = crate::theme::palette();
    paint_semantic(p, rect, icon, pal.text, pal);
}

/// 语义彩色模式：启用态呈现主题适配的 Fluent-2 双色/语义强调，禁用态退化为单色灰。
pub fn draw_excel(p: &Painter, rect: Rect, icon: Icon, color: Color32, enabled: bool) {
    #[cfg(feature = "legacy_png_icons")]
    if use_bitmap() && crate::ui_png::draw(p, rect, icon, enabled) {
        return;
    }
    if !enabled {
        paint_mono(p, rect, icon, color);
        return;
    }
    let pal = crate::theme::palette();
    if pal.theme == AppTheme::HighContrast {
        paint_mono(p, rect, icon, color);
        return;
    }
    paint_semantic(p, rect, icon, color, pal);
}

/// 纯矢量绘制几何「形状」图标（重叠圆 + 三角 + 方块），与「文本框」彻底区分。
pub fn draw_shapes_vector(p: &Painter, rect: Rect, color: Color32) {
    let s = rect.width().min(rect.height());
    if s < 6.0 {
        return;
    }
    let sq = Rect::from_center_size(rect.center(), egui::Vec2::splat(s));
    let sw = (s * 0.085).clamp(1.2, 1.8);
    let st = egui::Stroke::new(sw, color);
    // 左上圆形
    p.circle_stroke(
        egui::pos2(sq.left() + s * 0.34, sq.top() + s * 0.34),
        s * 0.22,
        st,
    );
    // 右下圆角方块
    let box_r = Rect::from_min_max(
        egui::pos2(sq.left() + s * 0.46, sq.top() + s * 0.48),
        egui::pos2(sq.right() - s * 0.12, sq.bottom() - s * 0.10),
    );
    p.rect_stroke(box_r, (s * 0.06).max(1.5), st, egui::StrokeKind::Inside);
    // 左下三角形
    let tri = vec![
        egui::pos2(sq.left() + s * 0.12, sq.bottom() - s * 0.14),
        egui::pos2(sq.left() + s * 0.31, sq.top() + s * 0.48),
        egui::pos2(sq.left() + s * 0.48, sq.bottom() - s * 0.14),
    ];
    p.add(egui::Shape::closed_line(tri, st));
}

/// 纯矢量双向交换箭头（替代易缺字豆腐块的 U+21C4 `⇄`）。
pub fn draw_swap_vector(p: &Painter, rect: Rect, color: Color32) {
    let s = rect.width().min(rect.height());
    if s < 6.0 {
        return;
    }
    let sq = Rect::from_center_size(rect.center(), egui::Vec2::splat(s));
    let st = egui::Stroke::new((s * 0.10).clamp(1.1, 1.6), color);
    let y1 = sq.top() + s * 0.34;
    let y2 = sq.top() + s * 0.68;
    let l = sq.left() + s * 0.14;
    let r = sq.right() - s * 0.14;
    let h = s * 0.16;
    // 上向右箭头
    p.line_segment([egui::pos2(l, y1), egui::pos2(r, y1)], st);
    p.line_segment([egui::pos2(r - h, y1 - h), egui::pos2(r, y1)], st);
    p.line_segment([egui::pos2(r - h, y1 + h), egui::pos2(r, y1)], st);
    // 下向左箭头
    p.line_segment([egui::pos2(r, y2), egui::pos2(l, y2)], st);
    p.line_segment([egui::pos2(l + h, y2 - h), egui::pos2(l, y2)], st);
    p.line_segment([egui::pos2(l + h, y2 + h), egui::pos2(l, y2)], st);
}

/// 纯矢量三角形警告图标（替代易缺字的 U+26A0 `⚠`）。
pub fn draw_warn_vector(p: &Painter, rect: Rect, color: Color32) {
    let s = rect.width().min(rect.height());
    if s < 6.0 {
        return;
    }
    let sq = Rect::from_center_size(rect.center(), egui::Vec2::splat(s));
    let st = egui::Stroke::new((s * 0.10).clamp(1.1, 1.6), color);
    let tri = vec![
        egui::pos2(sq.center().x, sq.top() + s * 0.12),
        egui::pos2(sq.right() - s * 0.10, sq.bottom() - s * 0.14),
        egui::pos2(sq.left() + s * 0.10, sq.bottom() - s * 0.14),
    ];
    p.add(egui::Shape::closed_line(tri, st));
    p.line_segment(
        [
            egui::pos2(sq.center().x, sq.top() + s * 0.40),
            egui::pos2(sq.center().x, sq.top() + s * 0.64),
        ],
        st,
    );
    p.circle_filled(
        egui::pos2(sq.center().x, sq.bottom() - s * 0.24),
        (s * 0.065).max(0.9),
        color,
    );
}

/// 纯矢量圆形信息图标（替代易缺字的 U+2139 `ℹ`）。
pub fn draw_info_vector(p: &Painter, rect: Rect, color: Color32) {
    let s = rect.width().min(rect.height());
    if s < 6.0 {
        return;
    }
    let c = rect.center();
    let st = egui::Stroke::new((s * 0.095).clamp(1.1, 1.6), color);
    p.circle_stroke(c, s * 0.40, st);
    p.circle_filled(egui::pos2(c.x, c.y - s * 0.16), (s * 0.065).max(0.9), color);
    p.line_segment(
        [
            egui::pos2(c.x, c.y - s * 0.02),
            egui::pos2(c.x, c.y + s * 0.22),
        ],
        st,
    );
}

fn append_star4_mesh(
    mesh: &mut egui::epaint::Mesh,
    center: Pos2,
    r: f32,
    pinch: f32,
    ppp: f32,
    eval_color: &dyn Fn(Pos2) -> Color32,
) {
    const SEG: usize = 6;
    let k = r * pinch;
    let quads: [(Vec2, Vec2, Vec2); 4] = [
        (Vec2::new(0.0, -r), Vec2::new(k, -k), Vec2::new(r, 0.0)),
        (Vec2::new(r, 0.0), Vec2::new(k, k), Vec2::new(0.0, r)),
        (Vec2::new(0.0, r), Vec2::new(-k, k), Vec2::new(-r, 0.0)),
        (Vec2::new(-r, 0.0), Vec2::new(-k, -k), Vec2::new(0.0, -r)),
    ];
    let mut pts = Vec::with_capacity(SEG * 4);
    for (p0, ctrl, p1) in quads {
        for step in 0..SEG {
            let t = step as f32 / SEG as f32;
            let u = 1.0 - t;
            let rel = p0 * (u * u) + ctrl * (2.0 * u * t) + p1 * (t * t);
            pts.push(center + rel);
        }
    }
    let n = pts.len();
    let half_aa = (0.5 / ppp).min(r * 0.12);
    let mut mid = Vec::with_capacity(n);
    let mut inner = Vec::with_capacity(n);
    let mut outer = Vec::with_capacity(n);
    for i in 0..n {
        let prev = (i + n - 1) % n;
        let next = (i + 1) % n;
        let e0 = pts[i] - pts[prev];
        let e1 = pts[next] - pts[i];
        let n0 = Vec2::new(e0.y, -e0.x).normalized();
        let n1 = Vec2::new(e1.y, -e1.x).normalized();
        let sum = n0 + n1;
        let shift = if sum.length_sq() > 1e-6 {
            let unit = sum.normalized();
            let miter = (1.0 / unit.dot(n0).max(0.55)).clamp(0.75, 1.30);
            unit * (half_aa * miter)
        } else {
            n0 * half_aa
        };
        let in_pt = pts[i] - shift;
        mid.push(egui::pos2(
            center.x + (in_pt.x - center.x) * 0.48,
            center.y + (in_pt.y - center.y) * 0.48,
        ));
        inner.push(in_pt);
        outer.push(pts[i] + shift);
    }

    let center_idx = mesh.vertices.len() as u32;
    mesh.colored_vertex(center, eval_color(center));
    let mid_base = mesh.vertices.len() as u32;
    for &pt in &mid {
        mesh.colored_vertex(pt, eval_color(pt));
    }
    let inner_base = mesh.vertices.len() as u32;
    for &pt in &inner {
        mesh.colored_vertex(pt, eval_color(pt));
    }
    let outer_base = mesh.vertices.len() as u32;
    for &pt in &outer {
        mesh.colored_vertex(pt, Color32::TRANSPARENT);
    }
    for i in 0..n as u32 {
        let next = (i + 1) % (n as u32);
        mesh.add_triangle(center_idx, mid_base + i, mid_base + next);
        mesh.add_triangle(mid_base + i, inner_base + i, inner_base + next);
        mesh.add_triangle(mid_base + i, inner_base + next, mid_base + next);
        mesh.add_triangle(inner_base + i, outer_base + i, outer_base + next);
        mesh.add_triangle(inner_base + i, outer_base + next, inner_base + next);
    }
}

/// 纯矢量实心双四芒星 AI 图标（单色版 / 高对比度回落，任意 DPI 下亚像素羽化抗锯齿）。
pub fn draw_ai_sparkle_vector(p: &Painter, rect: Rect, color: Color32) {
    let s = rect.width().min(rect.height());
    if s < 6.0 || color == Color32::TRANSPARENT {
        return;
    }
    let sq = Rect::from_center_size(rect.center(), Vec2::splat(s));
    let ppp = p.pixels_per_point().max(1.0);
    let mut mesh = egui::epaint::Mesh::default();
    let solid = |_: Pos2| color;
    append_star4_mesh(
        &mut mesh,
        egui::pos2(sq.left() + s * 0.42, sq.top() + s * 0.56),
        s * 0.375,
        0.075,
        ppp,
        &solid,
    );
    append_star4_mesh(
        &mut mesh,
        egui::pos2(sq.left() + s * 0.78, sq.top() + s * 0.23),
        s * 0.18,
        0.085,
        ppp,
        &solid,
    );
    p.add(egui::Shape::mesh(mesh));
}

/// 逐顶点极光渐变双四芒星 AI 图标（蓝紫 `#6366F1` → 电光蓝 `#3B82F6` → 青翠 `#06B6D4`），
/// 与 CELLAN 品牌 Logo 极光色系同源；高对比度模式自动回落到单色。
pub fn draw_ai_sparkle_aurora(
    p: &Painter,
    rect: Rect,
    dark: bool,
    hc_override: Option<Color32>,
) {
    if let Some(hc_col) = hc_override {
        draw_ai_sparkle_vector(p, rect, hc_col);
        return;
    }
    let s = rect.width().min(rect.height());
    if s < 6.0 {
        return;
    }
    let sq = Rect::from_center_size(rect.center(), Vec2::splat(s));
    let ppp = p.pixels_per_point().max(1.0);
    let (c0, c1, c2): ([f32; 3], [f32; 3], [f32; 3]) = if dark {
        (
            [139.0, 146.0, 255.0],
            [96.0, 165.0, 250.0],
            [34.0, 211.0, 238.0],
        )
    } else {
        (
            [99.0, 102.0, 241.0],
            [59.0, 130.0, 246.0],
            [6.0, 182.0, 212.0],
        )
    };
    let eval_aurora = |pt: Pos2| -> Color32 {
        let u = ((pt.x - sq.left()) / s).clamp(0.0, 1.0);
        let v = ((pt.y - sq.top()) / s).clamp(0.0, 1.0);
        let t = (u * 0.58 + (1.0 - v) * 0.42).clamp(0.0, 1.0);
        let (a, b, f) = if t <= 0.52 {
            (c0, c1, t / 0.52)
        } else {
            (c1, c2, (t - 0.52) / 0.48)
        };
        Color32::from_rgb(
            (a[0] + (b[0] - a[0]) * f).round().clamp(0.0, 255.0) as u8,
            (a[1] + (b[1] - a[1]) * f).round().clamp(0.0, 255.0) as u8,
            (a[2] + (b[2] - a[2]) * f).round().clamp(0.0, 255.0) as u8,
        )
    };
    let mut mesh = egui::epaint::Mesh::default();
    append_star4_mesh(
        &mut mesh,
        egui::pos2(sq.left() + s * 0.42, sq.top() + s * 0.56),
        s * 0.375,
        0.075,
        ppp,
        &eval_aurora,
    );
    append_star4_mesh(
        &mut mesh,
        egui::pos2(sq.left() + s * 0.78, sq.top() + s * 0.23),
        s * 0.18,
        0.085,
        ppp,
        &eval_aurora,
    );
    p.add(egui::Shape::mesh(mesh));
}

/// 纯矢量现代净空圆角线性批注气泡图标（像素对齐描边、通透留白，1x 缩放下依然锐利）。
pub fn draw_comment_bubble_vector(p: &Painter, rect: Rect, color: Color32) {
    let s = rect.width().min(rect.height());
    if s < 6.0 || color == Color32::TRANSPARENT {
        return;
    }
    let sq = Rect::from_center_size(rect.center(), Vec2::splat(s));
    let ppp = p.pixels_per_point().max(1.0);
    let snap = |v: f32| ((v * ppp).floor() + 0.5) / ppp;
    let sw = (s * 0.092).clamp(1.2, 1.5);
    let st = egui::Stroke::new(sw, color);

    let l = snap(sq.left() + s * 0.13);
    let r = snap(sq.right() - s * 0.13);
    let t = snap(sq.top() + s * 0.15);
    let b = snap(sq.top() + s * 0.71);
    let cr = (s * 0.15).min((r - l) * 0.35).min((b - t) * 0.35);
    const ARC_STEPS: usize = 4;

    let mut pts = Vec::with_capacity(ARC_STEPS * 4 + 8);
    let push_arc = |pts: &mut Vec<Pos2>, cx: f32, cy: f32, a0: f32, a1: f32, start_idx: usize| {
        for k in start_idx..=ARC_STEPS {
            let frac = k as f32 / ARC_STEPS as f32;
            let a = a0 + (a1 - a0) * frac;
            pts.push(egui::pos2(cx + cr * a.cos(), cy + cr * a.sin()));
        }
    };
    let pi = std::f32::consts::PI;
    let half_pi = std::f32::consts::FRAC_PI_2;
    // 顺时针外轮廓：左上 -> 右上 -> 右下 -> 底边尖尾 -> 左下
    push_arc(&mut pts, l + cr, t + cr, pi, 1.5 * pi, 0);
    push_arc(&mut pts, r - cr, t + cr, -half_pi, 0.0, 0);
    push_arc(&mut pts, r - cr, b - cr, 0.0, half_pi, 0);
    pts.push(egui::pos2(sq.left() + s * 0.44, b));
    pts.push(egui::pos2(sq.left() + s * 0.22, sq.top() + s * 0.87));
    pts.push(egui::pos2(l + cr, b));
    push_arc(&mut pts, l + cr, b - cr, half_pi, pi, 1);

    p.add(egui::Shape::closed_line(pts, st));
}

/// 纯矢量现代双人实时协作图标（替代传统三圆点社交分享符号）。
pub fn draw_collab_users_vector(p: &Painter, rect: Rect, color: Color32) {
    let s = rect.width().min(rect.height());
    if s < 6.0 || color == Color32::TRANSPARENT {
        return;
    }
    let sq = Rect::from_center_size(rect.center(), Vec2::splat(s));
    let sw = (s * 0.095).clamp(1.2, 1.55);
    let st = egui::Stroke::new(sw, color);
    let st_sec = egui::Stroke::new((sw * 0.90).max(1.05), color.gamma_multiply(0.82));
    let pi = std::f32::consts::PI;

    // 主体成员（左前）：圆头 + 平滑肩部拱线
    p.circle_stroke(
        egui::pos2(sq.left() + s * 0.37, sq.top() + s * 0.34),
        s * 0.15,
        st,
    );
    let mut main_shoulder = Vec::with_capacity(9);
    let (mcx, mcy, mrx, mry) = (
        sq.left() + s * 0.37,
        sq.top() + s * 0.81,
        s * 0.24,
        s * 0.23,
    );
    for k in 0..=8 {
        let a = pi + pi * (k as f32 / 8.0);
        main_shoulder.push(egui::pos2(mcx + mrx * a.cos(), mcy + mry * a.sin()));
    }
    p.add(egui::Shape::line(main_shoulder, st));

    // 同伴成员（右后，无重叠交错线段）：半圆弧头 + 右侧肩部弧线
    let mut sec_head = Vec::with_capacity(7);
    let (scx, scy, sr) = (sq.left() + s * 0.67, sq.top() + s * 0.36, s * 0.125);
    for k in 0..=6 {
        let a = -0.42 * pi + 0.90 * pi * (k as f32 / 6.0);
        sec_head.push(egui::pos2(scx + sr * a.cos(), scy + sr * a.sin()));
    }
    p.add(egui::Shape::line(sec_head, st_sec));

    let mut sec_shoulder = Vec::with_capacity(6);
    let (shcx, shcy, shrx, shry) = (
        sq.left() + s * 0.65,
        sq.top() + s * 0.80,
        s * 0.22,
        s * 0.20,
    );
    for k in 0..=5 {
        let a = -0.48 * pi + 0.48 * pi * (k as f32 / 5.0);
        sec_shoulder.push(egui::pos2(shcx + shrx * a.cos(), shcy + shry * a.sin()));
    }
    p.add(egui::Shape::line(sec_shoulder, st_sec));
}

/// Inside the ribbon, reserve color for commands whose color carries semantic meaning.
pub(crate) fn draw_control(ui: &egui::Ui, rect: Rect, icon: Icon, color: Color32, enabled: bool) {
    let pal = crate::theme::palette();
    if !enabled
        || pal.theme == AppTheme::HighContrast
        || !ui.stack().iter().any(|node| node.tags().contains(RIBBON_COMMANDS))
    {
        draw_excel(ui.painter(), rect, icon, color, enabled);
        return;
    }
    #[cfg(feature = "legacy_png_icons")]
    if use_bitmap() && crate::ui_png::draw(ui.painter(), rect, icon, enabled) {
        return;
    }
    if is_ribbon_semantic(icon) {
        paint_semantic(ui.painter(), rect, icon, color, pal);
    } else {
        paint_mono(ui.painter(), rect, icon, color);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL_ENUM_ICONS: [Icon; 167] = [
        Icon::Open, Icon::Save, Icon::SaveAs, Icon::Print, Icon::Undo, Icon::Redo,
        Icon::Paste, Icon::Cut, Icon::Copy, Icon::Brush, Icon::Fill, Icon::FontColor,
        Icon::AlignL, Icon::AlignC, Icon::AlignR, Icon::Top, Icon::Middle, Icon::Bottom,
        Icon::Wrap, Icon::Merge, Icon::Border, Icon::Currency, Icon::Percent, Icon::Comma,
        Icon::SortAsc, Icon::SortDesc, Icon::Filter, Icon::Find, Icon::Chart, Icon::Image,
        Icon::Table, Icon::Comment, Icon::Pivot, Icon::Link, Icon::Revision, Icon::Zoom,
        Icon::Calc, Icon::Sheet, Icon::Share, Icon::Fx, Icon::Sum, Icon::Grid,
        Icon::Home, Icon::Close, Icon::Plus, Icon::Refresh, Icon::DecInc, Icon::DecDec,
        Icon::FontGrow, Icon::FontShrink, Icon::TextDir, Icon::HeaderFooter, Icon::DocLink,
        Icon::GroupRows, Icon::UngroupRows, Icon::ShowDetail, Icon::HideDetail, Icon::Validation,
        Icon::SplitColumns, Icon::RemoveDup, Icon::Consolidate, Icon::ImportCsv, Icon::ImportBook,
        Icon::WhatIf, Icon::OutlineLevels, Icon::GoalSeek, Icon::Scenario, Icon::Eye, Icon::EyeOff,
        Icon::PageLayout, Icon::PageBreak, Icon::NormalView, Icon::ShowHeadings, Icon::FormulaBar,
        Icon::TextSpill, Icon::ViewPane, Icon::Pin, Icon::NewView, Icon::ZoomSelection, Icon::FormulaView,
        Icon::ErrorCheck, Icon::NameTag, Icon::WatchPane, Icon::Spelling, Icon::CommentPrev,
        Icon::CommentNext, Icon::ShowComment, Icon::A11y, Icon::Online, Icon::AutoShare, Icon::Help,
        Icon::About, Icon::Orientation, Icon::PaperSize, Icon::PrintGrid, Icon::PrintHeadings,
        Icon::PrintArea, Icon::PivotRefresh, Icon::PivotOptions, Icon::ChartList, Icon::FolderPlus,
        Icon::AppDefault, Icon::AppAdd, Icon::PdfExport, Icon::HostTakeover, Icon::UpdateCheck,
        Icon::FormatCells, Icon::TextVerticalDraw, Icon::TextBoxDraw, Icon::CalcSheet, Icon::SheetRef,
        Icon::FilterReapply, Icon::SortDialog, Icon::ShowChanges, Icon::SheetViewSwitch, Icon::Zoom100,
        Icon::ZoomDialog, Icon::ZoomIn, Icon::Unfreeze, Icon::TableToRange, Icon::SparkEdit,
        Icon::ChartEdit, Icon::RichText, Icon::Freeze, Icon::FreezeRow, Icon::FreezeCol, Icon::Lock,
        Icon::Cf, Icon::Eraser, Icon::ClearFmt, Icon::IndentInc, Icon::IndentDec, Icon::Symbol,
        Icon::ZhS, Icon::ZhT, Icon::TraceIn, Icon::TraceOut, Icon::SparkLine, Icon::SparkColumn,
        Icon::SparkLoss, Icon::TextBox, Icon::NewFile, Icon::Macro, Icon::MacroRun, Icon::Code,
        Icon::Compare, Icon::SyncScroll, Icon::InvalidCircle, Icon::PasteValues123, Icon::StrikeThrough,
        Icon::Spotlight, Icon::SplitPanes, Icon::HighlightDup, Icon::RejectDup, Icon::MergeSame,
        Icon::AiSparkle, Icon::InsertCell, Icon::DeleteCell, Icon::CellStyle, Icon::FnBook,
        Icon::Transpose, Icon::PasteLink, Icon::PastePic, Icon::NoBorder, Icon::ColWidth,
        Icon::Settings, Icon::PasteValuesVisible,
    ];

    #[test]
    fn public_constants_and_indices_stay_compatible() {
        assert_eq!(ALL_ICONS.len(), 163);
        assert_eq!(SHEET_ICONS.len(), 46);
        assert_eq!(RIBBON_COMMANDS, "cellan_ribbon_commands");
        let mut seen = [false; 167];
        for icon in ALL_ENUM_ICONS {
            let idx = icon_index(icon);
            assert!(idx < 167, "{icon:?} index out of range: {idx}");
            assert!(!seen[idx], "duplicate atlas index {idx} for {icon:?}");
            seen[idx] = true;
        }
        assert!(seen.iter().all(|&b| b));
    }

    #[test]
    fn embedded_atlases_decode_cleanly_within_budget_and_have_non_empty_cells() {
        let total_bytes = ATLAS_MONO_64_PNG.len()
            + ATLAS_MONO_32_PNG.len()
            + ATLAS_ACCENT_64_PNG.len()
            + ATLAS_ACCENT_32_PNG.len();
        assert!(
            total_bytes < 350 * 1024,
            "total embedded icon atlases ({total_bytes} bytes) exceeded 350 KB cap"
        );

        let m64 = AtlasSlot::Mono64.decoded();
        let m32 = AtlasSlot::Mono32.decoded();
        let a64 = AtlasSlot::Accent64.decoded();
        let a32 = AtlasSlot::Accent32.decoded();

        assert_eq!(m64.size, [(MONO_COLS * 64) as usize, (MONO_ROWS * 64) as usize]);
        assert_eq!(m32.size, [(MONO_COLS * 32) as usize, (MONO_ROWS * 32) as usize]);
        assert_eq!(a64.size, [(ACCENT_COLS * 64) as usize, (ACCENT_ROWS * 64) as usize]);
        assert_eq!(a32.size, [(ACCENT_COLS * 32) as usize, (ACCENT_ROWS * 32) as usize]);

        let cell_max_alpha = |img: &egui::ColorImage, idx: usize, cols: u32, cell: u32| -> u8 {
            let cx = ((idx as u32) % cols) * cell;
            let cy = ((idx as u32) / cols) * cell;
            let w = img.size[0];
            let mut max_a = 0u8;
            for y in cy..(cy + cell) {
                for x in cx..(cx + cell) {
                    max_a = max_a.max(img.pixels[y as usize * w + x as usize].a());
                }
            }
            max_a
        };

        for icon in ALL_ENUM_ICONS {
            let idx = icon_index(icon);
            assert!(
                cell_max_alpha(m64, idx, MONO_COLS, 64) >= 160,
                "mono 64 cell for {icon:?} is empty or too faint"
            );
            assert!(
                cell_max_alpha(m32, idx, MONO_COLS, 32) >= 160,
                "mono 32 cell for {icon:?} is empty or too faint"
            );
            if let Some(spec) = color_spec(icon) {
                assert!(!spec.layers.is_empty(), "{icon:?} has empty color_spec");
                for layer in spec.layers {
                    assert!(
                        cell_max_alpha(a64, layer.cell as usize, ACCENT_COLS, 64) >= 120,
                        "accent 64 cell {} for {icon:?} is empty",
                        layer.cell
                    );
                    assert!(
                        cell_max_alpha(a32, layer.cell as usize, ACCENT_COLS, 32) >= 120,
                        "accent 32 cell {} for {icon:?} is empty",
                        layer.cell
                    );
                }
            }
        }
    }

    #[test]
    fn uv_rects_have_half_texel_inset_and_stay_in_unit_square() {
        for cell_px in [32u32, 64u32] {
            for icon in ALL_ENUM_ICONS {
                let uv = cell_uv(icon_index(icon), MONO_COLS, MONO_ROWS, cell_px);
                assert!(uv.min.x > 0.0 && uv.min.y > 0.0);
                assert!(uv.max.x < 1.0 && uv.max.y < 1.0);
                assert!(uv.width() > 0.0 && uv.height() > 0.0);
            }
        }
    }

    #[test]
    fn headless_render_all_icons_across_themes_and_sizes() {
        let orig = crate::theme::current_theme();
        let ctx = egui::Context::default();
        for theme in AppTheme::ALL {
            crate::theme::set_current_theme(theme);
            let pal = crate::theme::palette_for(theme);
            let mut raw = egui::RawInput::default();
            raw.screen_rect = Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 480.0)));
            let out = ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let commands = egui::UiStackInfo::default().with_tag(RIBBON_COMMANDS);
                    ui.scope_builder(egui::UiBuilder::new().ui_stack_info(commands), |ui| {
                        for &sz in &[14.0_f32, 16.0, 24.0, 32.0] {
                            let r = Rect::from_min_size(Pos2::new(8.0, 8.0), Vec2::splat(sz));
                            for icon in ALL_ENUM_ICONS {
                                draw_control(ui, r, icon, pal.text, true);
                                draw_control(ui, r, icon, pal.text_muted, false);
                                draw_mono(ui.painter(), r, icon, pal.text_weak);
                                draw(ui.painter(), r, icon, pal.accent);
                                draw_vec(ui.painter(), r, icon, pal.text);
                                draw_vec_color(ui.painter(), r, icon);
                            }
                        }
                    });
                });
            });
            assert!(!out.shapes.is_empty(), "expected icon shapes for theme {theme:?}");
        }
        crate::theme::set_current_theme(orig);
    }

    #[test]
    fn headless_render_top_bar_vector_icons_across_themes_and_dpis() {
        let orig = crate::theme::current_theme();
        let assert_shapes_finite = |shapes: &[egui::epaint::ClippedShape]| {
            for clipped in shapes {
                match &clipped.shape {
                    egui::Shape::Mesh(mesh) => {
                        assert!(!mesh.vertices.is_empty());
                        assert!(!mesh.indices.is_empty());
                        for v in &mesh.vertices {
                            assert!(v.pos.x.is_finite() && v.pos.y.is_finite());
                        }
                    }
                    egui::Shape::Path(path) => {
                        for pt in &path.points {
                            assert!(pt.x.is_finite() && pt.y.is_finite());
                        }
                    }
                    egui::Shape::Circle(circle) => {
                        assert!(circle.center.x.is_finite() && circle.center.y.is_finite());
                        assert!(circle.radius.is_finite() && circle.radius > 0.0);
                    }
                    egui::Shape::LineSegment { points, .. } => {
                        for pt in points {
                            assert!(pt.x.is_finite() && pt.y.is_finite());
                        }
                    }
                    _ => {}
                }
            }
        };

        for theme in AppTheme::ALL {
            crate::theme::set_current_theme(theme);
            let pal = crate::theme::palette_for(theme);
            for &ppp in &[1.0_f32, 1.25, 1.5, 2.0] {
                let ctx = egui::Context::default();
                ctx.set_pixels_per_point(ppp);

                // Tiny < 6.0 rect must be a clean no-op (no icon shapes emitted in overlay painter)
                let mut raw_tiny = egui::RawInput::default();
                raw_tiny.screen_rect = Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(200.0, 120.0)));
                let mut tiny_count = 0usize;
                let _ = ctx.run(raw_tiny, |ctx| {
                    let layer = egui::LayerId::new(egui::Order::Foreground, egui::Id::new("tiny_vec"));
                    let painter = ctx.layer_painter(layer);
                    let r = Rect::from_min_size(Pos2::new(8.0, 8.0), Vec2::splat(4.0));
                    draw_ai_sparkle_vector(&painter, r, pal.brand_ink());
                    draw_ai_sparkle_aurora(&painter, r, theme.is_dark(), None);
                    draw_ai_sparkle_aurora(&painter, r, theme.is_dark(), Some(pal.info_fg));
                    draw_comment_bubble_vector(&painter, r, pal.text_weak);
                    draw_collab_users_vector(&painter, r, pal.accent);
                    let probe = painter.add(egui::Shape::Noop);
                    tiny_count = probe.0;
                });
                assert_eq!(tiny_count, 0, "tiny < 6px rect should emit zero shapes");

                // Normal sizes must emit finite non-empty vector shapes
                let mut raw = egui::RawInput::default();
                raw.screen_rect = Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(320.0, 200.0)));
                let out = ctx.run(raw, |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        for &sz in &[14.5_f32, 16.0, 24.0, 32.0] {
                            let r = Rect::from_min_size(Pos2::new(12.0, 12.0), Vec2::splat(sz));
                            draw_ai_sparkle_vector(ui.painter(), r, pal.brand_ink());
                            draw_ai_sparkle_aurora(ui.painter(), r, theme.is_dark(), None);
                            draw_ai_sparkle_aurora(
                                ui.painter(),
                                r,
                                theme.is_dark(),
                                Some(pal.info_fg),
                            );
                            draw_comment_bubble_vector(ui.painter(), r, pal.text_weak);
                            draw_collab_users_vector(ui.painter(), r, pal.accent);
                        }
                    });
                });
                assert!(
                    !out.shapes.is_empty(),
                    "expected vector shapes for theme={theme:?} ppp={ppp}"
                );
                assert_shapes_finite(&out.shapes);
            }
        }
        crate::theme::set_current_theme(orig);
    }

    #[test]
    fn decoded_atlases_match_reference_and_prewarm_async_is_nonblocking_and_idempotent() {
        let decode_reference = |bytes: &'static [u8]| -> egui::ColorImage {
            let luma = image::load_from_memory(bytes)
                .expect("reference PNG decode must succeed")
                .to_luma8();
            let size = [luma.width() as usize, luma.height() as usize];
            let pixels = luma
                .as_raw()
                .iter()
                .map(|&a| Color32::from_rgba_premultiplied(a, a, a, a))
                .collect();
            egui::ColorImage { size, pixels }
        };

        // Non-blocking & idempotent under repeated + concurrent calls.
        let t0 = std::time::Instant::now();
        prewarm_async();
        prewarm_async();
        let first_calls_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert!(
            first_calls_ms < 50.0,
            "prewarm_async() must not block synchronously (took {first_calls_ms:.2}ms)"
        );

        let handles: Vec<_> = (0..4)
            .map(|_| std::thread::spawn(prewarm_async))
            .collect();
        for h in handles {
            h.join().expect("concurrent prewarm_async must not panic");
        }

        // Verify bit-for-bit equivalence of direct L8 PNG decode and cached OnceLock images.
        for slot in AtlasSlot::ALL {
            let expected = decode_reference(slot.png_bytes());
            let direct = decode_l8_alpha_atlas(slot.png_bytes());
            assert_eq!(direct.size, expected.size, "size mismatch for {}", slot.label());
            assert_eq!(
                direct.pixels,
                expected.pixels,
                "pixel mismatch for direct decode of {}",
                slot.label()
            );

            let cached_a = slot.decoded();
            let cached_b = slot.decoded();
            assert!(
                Arc::ptr_eq(cached_a, cached_b),
                "cached atlas Arc must stay stable for {}",
                slot.label()
            );
            assert_eq!(cached_a.size, expected.size);
            assert_eq!(cached_a.pixels, expected.pixels);
        }

        assert!(AtlasSlot::all_decoded());
        // Calling prewarm_async again after completion must be a fast no-op.
        let t1 = std::time::Instant::now();
        for _ in 0..32 {
            prewarm_async();
        }
        assert!(
            t1.elapsed().as_secs_f64() * 1000.0 < 10.0,
            "post-warm prewarm_async() must remain a fast no-op"
        );
    }
}
