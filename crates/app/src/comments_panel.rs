//! 批注管理侧边栏、审阅常用语模板、批量操作与「批注汇总」工作表导出（第二期 P2/P3）。

use crate::{SheetApp, cell_name, confirmation::PendingConfirmation, theme, ui_icons::Icon, ui_kit};
use eframe::egui::{self, Align2, Color32, Pos2, Rect, Sense, Stroke, Vec2};
use sheetcore::model::{Cell, CellRef, Sheet, Value};
use sheetcore::notes::{Note, ThreadEntry, ThreadedComment, new_ooxml_guid};
use std::path::PathBuf;

/// Both the sidebar and the sticky editor send the reply before installing
/// its thread and legacy summary. A rejected send must not touch either part.
pub(crate) fn plan_comment_reply(
    sheet: usize,
    pos: (u32, u32),
    old_note: Option<Note>,
    old_thread: Option<ThreadedComment>,
    seed_root: Option<&ThreadEntry>,
    entry: &ThreadEntry,
) -> (sheetcore::undo::MetaEdit, usize) {
    let mut thread = old_thread.clone().unwrap_or_else(|| ThreadedComment {
        r: pos.0,
        c: pos.1,
        resolved: false,
        entries: seed_root.cloned().into_iter().collect(),
    });
    thread.entries.push(entry.clone());
    let count = thread.entries.len();
    let edit = sheetcore::undo::MetaEdit {
        sheet,
        notes: vec![(pos, old_note, Some(thread.summary_note()))],
        threads: vec![(pos, old_thread, Some(thread))],
        ..Default::default()
    };
    (edit, count)
}

/// egui 同一层级内先画已注册的 Area，再画独立图层。用独立的 Background
/// 让引线在网格之后、浮签和弹窗之前显示。编辑器比网格先提交绘制，
/// 直接用默认的 LayerId::background() 会让网格底色盖住引线。
pub(crate) fn comment_leader_painter(ctx: &egui::Context) -> egui::Painter {
    ctx.layer_painter(egui::LayerId::new(
        egui::Order::Background,
        egui::Id::new("comment_leaders"),
    ))
}

/// 批注视觉类型（区分传统黄色便签、讨论型线程批注与已解决线程）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CommentCardKind {
    LegacyNote,
    ThreadedOpen,
    ThreadedResolved,
}

/// 跨 4 套主题（浅色 / 护眼 / 深色 / 高对比）统一的批注卡片表面配色。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CommentSurfacePalette {
    pub(crate) body_bg: Color32,
    pub(crate) header_bg: Color32,
    pub(crate) border: Color32,
    pub(crate) header_fg: Color32,
    pub(crate) badge_bg: Color32,
    pub(crate) badge_fg: Color32,
    pub(crate) accent_bar: Color32,
}

impl CommentCardKind {
    pub(crate) fn badge(self, ui: &mut egui::Ui, surf: CommentSurfacePalette, replies: Option<usize>) {
        let tr = crate::i18n::pick;
        let label = match self {
            Self::ThreadedResolved => tr("已解决", "Resolved"),
            Self::ThreadedOpen => tr("讨论", "Thread"),
            Self::LegacyNote => tr("便签", "Note"),
        };
        let counted = replies.map(|n| format!("{label} · {n}"));
        ui_kit::StatusBadge::new(
            ui, counted.as_deref().unwrap_or(label), surf.badge_bg, surf.border, surf.badge_fg, true,
        ).show(ui);
    }
}

/// 按当前主题与批注类型返回柔和协调的卡片配色：
/// - 线程讨论采用品牌强调色系（随用户所选强调色自适应）；
/// - 传统便签采用柔和暖琥珀色系；
/// - 已解决线程采用克制青翠完成色系；
/// - 高对比度主题严格使用高对比轮廓与前景色。
pub(crate) fn comment_surface_palette(
    pal: theme::ThemePalette,
    kind: CommentCardKind,
) -> CommentSurfacePalette {
    match kind {
        CommentCardKind::ThreadedResolved => match pal.theme.resolve() {
            theme::AppTheme::HighContrast => CommentSurfacePalette {
                body_bg: pal.card_bg,
                header_bg: pal.surface_subtle(),
                border: pal.accent,
                header_fg: pal.accent,
                badge_bg: pal.accent_tint,
                badge_fg: pal.accent,
                accent_bar: pal.accent,
            },
            theme::AppTheme::Dark => CommentSurfacePalette {
                body_bg: Color32::from_rgb(24, 41, 33),
                header_bg: Color32::from_rgb(30, 54, 42),
                border: Color32::from_rgb(64, 132, 96),
                header_fg: Color32::from_rgb(120, 224, 164),
                badge_bg: Color32::from_rgb(32, 68, 49),
                badge_fg: Color32::from_rgb(120, 224, 164),
                accent_bar: Color32::from_rgb(52, 211, 153),
            },
            theme::AppTheme::EyeCare => CommentSurfacePalette {
                body_bg: Color32::from_rgb(228, 243, 232),
                header_bg: Color32::from_rgb(210, 234, 217),
                border: Color32::from_rgb(118, 182, 142),
                header_fg: Color32::from_rgb(14, 102, 52),
                badge_bg: Color32::from_rgb(204, 231, 212),
                badge_fg: Color32::from_rgb(14, 102, 52),
                accent_bar: Color32::from_rgb(22, 148, 84),
            },
            theme::AppTheme::Light | theme::AppTheme::System => CommentSurfacePalette {
                body_bg: Color32::from_rgb(242, 251, 245),
                header_bg: Color32::from_rgb(224, 244, 232),
                border: Color32::from_rgb(134, 198, 158),
                header_fg: Color32::from_rgb(15, 108, 56),
                badge_bg: Color32::from_rgb(218, 242, 228),
                badge_fg: Color32::from_rgb(15, 108, 56),
                accent_bar: Color32::from_rgb(22, 163, 74),
            },
        },
        CommentCardKind::ThreadedOpen => match pal.theme.resolve() {
            theme::AppTheme::HighContrast => CommentSurfacePalette {
                body_bg: pal.card_bg,
                header_bg: pal.surface_subtle(),
                border: pal.info_fg,
                header_fg: pal.info_fg,
                badge_bg: pal.info_bg,
                badge_fg: pal.info_fg,
                accent_bar: pal.info_fg,
            },
            theme::AppTheme::Dark => CommentSurfacePalette {
                body_bg: pal.card_bg.lerp_to_gamma(pal.accent_tint, 0.24),
                header_bg: pal.accent_tint,
                border: pal.accent_border(),
                header_fg: pal.accent,
                badge_bg: pal.accent_tint.lerp_to_gamma(pal.accent, 0.14),
                badge_fg: pal.accent,
                accent_bar: pal.accent,
            },
            theme::AppTheme::EyeCare => CommentSurfacePalette {
                body_bg: pal.card_bg.lerp_to_gamma(pal.accent_tint, 0.28),
                header_bg: pal.accent_tint,
                border: pal.accent_border(),
                header_fg: pal.accent,
                badge_bg: pal.accent_tint,
                badge_fg: pal.accent,
                accent_bar: pal.accent,
            },
            theme::AppTheme::Light | theme::AppTheme::System => CommentSurfacePalette {
                body_bg: pal.card_bg.lerp_to_gamma(pal.accent_tint, 0.34),
                header_bg: pal.accent_tint,
                border: pal.accent_border(),
                header_fg: pal.accent,
                badge_bg: pal.accent_tint,
                badge_fg: pal.accent,
                accent_bar: pal.accent,
            },
        },
        CommentCardKind::LegacyNote => match pal.theme.resolve() {
            theme::AppTheme::HighContrast => CommentSurfacePalette {
                body_bg: pal.card_bg,
                header_bg: pal.surface_subtle(),
                border: pal.warn_border(),
                header_fg: pal.warn_fg,
                badge_bg: pal.warn_bg,
                badge_fg: pal.warn_fg,
                accent_bar: pal.warn_fg,
            },
            theme::AppTheme::Dark => CommentSurfacePalette {
                body_bg: Color32::from_rgb(44, 39, 27),
                header_bg: Color32::from_rgb(58, 50, 32),
                border: Color32::from_rgb(138, 112, 56),
                header_fg: Color32::from_rgb(247, 215, 134),
                badge_bg: Color32::from_rgb(70, 58, 32),
                badge_fg: Color32::from_rgb(247, 215, 134),
                accent_bar: Color32::from_rgb(217, 168, 62),
            },
            theme::AppTheme::EyeCare => CommentSurfacePalette {
                body_bg: Color32::from_rgb(247, 243, 224),
                header_bg: Color32::from_rgb(239, 230, 194),
                border: Color32::from_rgb(198, 174, 114),
                header_fg: Color32::from_rgb(106, 74, 20),
                badge_bg: Color32::from_rgb(236, 224, 180),
                badge_fg: Color32::from_rgb(106, 74, 20),
                accent_bar: Color32::from_rgb(194, 138, 34),
            },
            theme::AppTheme::Light | theme::AppTheme::System => CommentSurfacePalette {
                body_bg: Color32::from_rgb(255, 252, 238),
                header_bg: Color32::from_rgb(253, 243, 206),
                border: Color32::from_rgb(220, 193, 130),
                header_fg: Color32::from_rgb(112, 74, 16),
                badge_bg: Color32::from_rgb(252, 238, 190),
                badge_fg: Color32::from_rgb(112, 74, 16),
                accent_bar: Color32::from_rgb(217, 154, 38),
            },
        },
    }
}

/// 提取批注作者头像单字徽标（支持中英文；拉丁首字母自动大写，空作者回退为 `?`）。
pub(crate) fn author_initial(author: &str) -> String {
    let trimmed = author.trim();
    let Some(first) = trimmed.chars().next() else {
        return "?".to_owned();
    };
    if first.is_ascii_alphabetic() {
        first.to_ascii_uppercase().to_string()
    } else {
        first.to_string()
    }
}

/// 按作者名称确定性映射柔和头像配色 `(fill, border, fg)`（跨运行稳定，兼容全部 4 套主题）。
pub(crate) fn author_avatar_colors(
    author: &str,
    pal: theme::ThemePalette,
) -> (Color32, Color32, Color32) {
    if pal.theme.resolve() == theme::AppTheme::HighContrast {
        return (pal.accent_tint, pal.accent, pal.accent);
    }
    let trimmed = author.trim();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for ch in trimmed.chars() {
        for lc in ch.to_lowercase() {
            let mut buf = [0u8; 4];
            for &b in lc.encode_utf8(&mut buf).as_bytes() {
                hash ^= u64::from(b);
                hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
    }
    let idx = (hash as usize) % 8;
    if pal.theme.is_dark() {
        const DARK_PALETTE: [(Color32, Color32, Color32); 8] = [
            (Color32::from_rgb(33, 55, 92), Color32::from_rgb(76, 128, 206), Color32::from_rgb(159, 204, 255)),
            (Color32::from_rgb(24, 64, 52), Color32::from_rgb(56, 150, 118), Color32::from_rgb(122, 232, 188)),
            (Color32::from_rgb(58, 42, 92), Color32::from_rgb(132, 96, 206), Color32::from_rgb(206, 182, 255)),
            (Color32::from_rgb(74, 52, 24), Color32::from_rgb(172, 124, 52), Color32::from_rgb(252, 212, 132)),
            (Color32::from_rgb(80, 36, 54), Color32::from_rgb(184, 82, 122), Color32::from_rgb(255, 174, 202)),
            (Color32::from_rgb(22, 62, 74), Color32::from_rgb(52, 146, 172), Color32::from_rgb(130, 224, 245)),
            (Color32::from_rgb(42, 46, 94), Color32::from_rgb(102, 112, 212), Color32::from_rgb(180, 190, 255)),
            (Color32::from_rgb(24, 64, 62), Color32::from_rgb(52, 152, 144), Color32::from_rgb(128, 232, 222)),
        ];
        DARK_PALETTE[idx]
    } else if pal.theme.resolve() == theme::AppTheme::EyeCare {
        const EYECARE_PALETTE: [(Color32, Color32, Color32); 8] = [
            (Color32::from_rgb(210, 228, 245), Color32::from_rgb(134, 182, 235), Color32::from_rgb(24, 72, 196)),
            (Color32::from_rgb(200, 238, 218), Color32::from_rgb(104, 206, 162), Color32::from_rgb(4, 106, 76)),
            (Color32::from_rgb(228, 224, 246), Color32::from_rgb(180, 166, 238), Color32::from_rgb(96, 36, 198)),
            (Color32::from_rgb(244, 234, 192), Color32::from_rgb(224, 184, 82), Color32::from_rgb(132, 74, 4)),
            (Color32::from_rgb(245, 220, 224), Color32::from_rgb(232, 150, 164), Color32::from_rgb(172, 16, 54)),
            (Color32::from_rgb(198, 238, 242), Color32::from_rgb(98, 208, 224), Color32::from_rgb(12, 102, 128)),
            (Color32::from_rgb(214, 222, 246), Color32::from_rgb(150, 166, 236), Color32::from_rgb(58, 48, 186)),
            (Color32::from_rgb(196, 240, 230), Color32::from_rgb(88, 210, 190), Color32::from_rgb(13, 104, 96)),
        ];
        EYECARE_PALETTE[idx]
    } else {
        const LIGHT_PALETTE: [(Color32, Color32, Color32); 8] = [
            (Color32::from_rgb(219, 234, 254), Color32::from_rgb(147, 197, 253), Color32::from_rgb(29, 78, 216)),
            (Color32::from_rgb(209, 250, 229), Color32::from_rgb(110, 231, 183), Color32::from_rgb(4, 108, 78)),
            (Color32::from_rgb(237, 233, 254), Color32::from_rgb(196, 181, 253), Color32::from_rgb(109, 40, 217)),
            (Color32::from_rgb(254, 243, 199), Color32::from_rgb(252, 211, 77), Color32::from_rgb(138, 78, 4)),
            (Color32::from_rgb(255, 228, 230), Color32::from_rgb(253, 164, 175), Color32::from_rgb(185, 18, 58)),
            (Color32::from_rgb(207, 250, 254), Color32::from_rgb(103, 232, 249), Color32::from_rgb(14, 110, 138)),
            (Color32::from_rgb(224, 231, 255), Color32::from_rgb(165, 180, 252), Color32::from_rgb(67, 56, 202)),
            (Color32::from_rgb(204, 251, 241), Color32::from_rgb(94, 234, 212), Color32::from_rgb(13, 108, 100)),
        ];
        LIGHT_PALETTE[idx]
    }
}

/// 绘制圆形作者首字头像徽标（用于批注浮签头、侧边栏卡片与线程条目）。
pub(crate) fn paint_author_avatar(
    ctx: &egui::Context,
    painter: &egui::Painter,
    center: Pos2,
    diameter: f32,
    author: &str,
    pal: theme::ThemePalette,
) {
    let (fill, border, fg) = author_avatar_colors(author, pal);
    let r = (diameter * 0.5).max(6.0);
    painter.circle(center, r, fill, Stroke::new(1.0_f32, border));
    let initial = author_initial(author);
    let font_size = (diameter * 0.54).round().clamp(9.0, 12.0);
    let font = ui_kit::medium_in(ctx, font_size);
    let galley = painter.layout_no_wrap(initial, font, fg);
    let tpos = Align2::CENTER_CENTER
        .anchor_size(center + Vec2::new(0.0, -0.3), galley.size())
        .min;
    painter.galley(tpos, galley, fg);
}

/// 作为交互布局控件绘制圆形作者头像（附带完整作者悬停提示）。
pub(crate) fn author_avatar_widget(
    ui: &mut egui::Ui,
    author: &str,
    diameter: f32,
    pal: theme::ThemePalette,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(diameter), Sense::hover());
    paint_author_avatar(ui.ctx(), ui.painter(), rect.center(), diameter, author, pal);
    let trimmed = author.trim();
    if !trimmed.is_empty() && (resp.hovered() || resp.contains_pointer()) {
        resp.on_hover_text(trimmed)
    } else {
        resp
    }
}

/// 内置高频审阅常用语（一键插入批注，支持用户扩展自定义常用语）
pub(crate) const BUILTIN_COMMENT_PHRASES: &[&str] = &[
    "已核对无误",
    "数据待确认",
    "待补充说明",
    "数值有差异，请核查",
    "口径待确认",
    "已处理完成",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) enum CommentStatusFilter {
    #[default]
    All,
    Open,
    Resolved,
    Threaded,
    Legacy,
}

impl CommentStatusFilter {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::All => crate::i18n::pick("全部", "All"),
            Self::Open => crate::i18n::pick("未解决", "Open"),
            Self::Resolved => crate::i18n::pick("已解决", "Resolved"),
            Self::Threaded => crate::i18n::pick("仅讨论", "Threads"),
            Self::Legacy => crate::i18n::pick("仅传统", "Notes"),
        }
    }

    pub(crate) fn tooltip(self) -> Option<&'static str> {
        match self {
            Self::Threaded => Some(crate::i18n::pick(
                "仅显示包含回复的讨论型批注",
                "Show threaded comments with replies only",
            )),
            _ => None,
        }
    }
}

#[derive(Default)]
struct CommentsPanelCache {
    valid: bool,
    data_sig: (u64, u64, usize, bool, usize, u64),
    /// Cell contents and formats the listed values were read with.
    value_sig: u64,
    #[cfg(test)]
    builds: usize,
    all_items: Vec<CommentListItem>,
    haystacks: Vec<String>,
    authors: Vec<String>,
    open_threads: usize,
    resolved_threads: usize,
    filter_valid: bool,
    filter_sig: (CommentStatusFilter, String, String),
    filtered_indices: Vec<usize>,
    has_unresolved: bool,
    card_heights: Vec<f32>,
}

/// 批注便签编辑器的单帧滚动跳转指令
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NoteScrollCmd {
    Top,
    Bottom,
    Match(usize),
}

/// 无堆分配的 128 位文本内容指纹（8 字节块加速 + 双独立哈希），用于批注布局/查找/排版缓存键。
pub(crate) fn text_fingerprint_128(text: &str) -> (usize, u64, u64) {
    let bytes = text.as_bytes();
    let mut h1 = 0xcbf2_9ce4_8422_2325u64;
    let mut h2 = 0x9e37_79b9_7f4a_7c15u64;
    let mut chunks = bytes.chunks_exact(8);
    for chunk in &mut chunks {
        let w = u64::from_le_bytes(chunk.try_into().unwrap());
        h1 ^= w;
        h1 = h1.wrapping_mul(0x0000_0100_0000_01b3);
        h2 = h2.rotate_left(13) ^ w.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        h2 = h2.wrapping_mul(0x94d0_49bb_1331_11eb);
    }
    for &b in chunks.remainder() {
        let v = u64::from(b);
        h1 ^= v;
        h1 = h1.wrapping_mul(0x0000_0100_0000_01b3);
        h2 = h2.rotate_left(7) ^ v;
        h2 = h2.wrapping_mul(0x94d0_49bb_1331_11eb);
    }
    (bytes.len(), h1, h2)
}

/// 批注正文多行输入框 `Arc<Galley>` 记忆化缓存条目。
pub(crate) struct CachedNoteGalley {
    pub(crate) text_sig: (usize, u64, u64),
    pub(crate) wrap_width_bits: u32,
    pub(crate) font_size_bits: u32,
    pub(crate) color: [u8; 4],
    pub(crate) pixels_per_point_bits: u32,
    pub(crate) font_atlas: crate::grid_render_cache::FontAtlasId,
    pub(crate) sys_fonts_gen: u64,
    pub(crate) galley: std::sync::Arc<egui::Galley>,
}

/// 批注窗口布局缓存键。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct NoteLayoutCacheKey {
    text_sig: (usize, u64, u64),
    screen_bits: (u32, u32, u32, u32),
    expanded: bool,
    find_open: bool,
    phrases_manage_open: bool,
    has_thread: bool,
    anchor_bits: Option<(u32, u32)>,
    en: bool,
}

/// 批注便签编辑器的阅读辅助状态（大窗切换、批注内查找、一键回顶/到底）
#[derive(Default)]
pub(crate) struct NoteEditorUiState {
    pub(crate) origin: Option<crate::note_editor_dialog::NoteOrigin>,
    pub(crate) expanded: bool,
    pub(crate) find_open: bool,
    pub(crate) find_query: String,
    pub(crate) find_idx: usize,
    pub(crate) find_focus_requested: bool,
    pub(crate) scroll_cmd: Option<NoteScrollCmd>,
    find_cache_valid: bool,
    find_cache_text_sig: (usize, u64, u64),
    find_cache_query: String,
    find_cache_matches: Vec<(usize, usize)>,
    layout_cache_key: Option<NoteLayoutCacheKey>,
    layout_cache_val: Option<crate::note_editor_dialog::NoteWindowLayout>,
    pub(crate) cached_galley: Option<CachedNoteGalley>,
    pub(crate) thread_heights_key: Option<(usize, u32, u32, usize, u32)>,
    pub(crate) thread_entry_heights: Vec<f32>,
    #[cfg(test)]
    pub(crate) find_cache_builds: u64,
    #[cfg(test)]
    pub(crate) layout_cache_builds: u64,
    #[cfg(test)]
    pub(crate) galley_cache_hits: u64,
}

impl NoteEditorUiState {
    pub(crate) fn reset(&mut self) {
        self.origin = None;
        self.expanded = false;
        self.find_open = false;
        self.find_query.clear();
        self.find_idx = 0;
        self.find_focus_requested = false;
        self.scroll_cmd = None;
        self.clear_find_cache();
        self.layout_cache_key = None;
        self.layout_cache_val = None;
        self.cached_galley = None;
        self.thread_heights_key = None;
        self.thread_entry_heights.clear();
    }

    pub(crate) fn clear_find_cache(&mut self) {
        self.find_cache_valid = false;
        self.find_cache_text_sig = (0, 0, 0);
        self.find_cache_query.clear();
        self.find_cache_matches.clear();
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn cached_window_layout(
        &mut self,
        screen: Rect,
        text: &str,
        expanded: bool,
        find_open: bool,
        phrases_manage_open: bool,
        has_thread: bool,
        anchor: Option<Pos2>,
    ) -> crate::note_editor_dialog::NoteWindowLayout {
        let key = NoteLayoutCacheKey {
            text_sig: text_fingerprint_128(text),
            screen_bits: (
                screen.min.x.to_bits(),
                screen.min.y.to_bits(),
                screen.max.x.to_bits(),
                screen.max.y.to_bits(),
            ),
            expanded,
            find_open,
            phrases_manage_open,
            has_thread,
            anchor_bits: anchor.map(|p| (p.x.to_bits(), p.y.to_bits())),
            en: crate::i18n::is_en(),
        };
        if self.layout_cache_key == Some(key)
            && let Some(cached) = self.layout_cache_val
        {
            return cached;
        }
        let layout = crate::note_editor_dialog::compute_note_window_layout(
            screen,
            text,
            expanded,
            find_open,
            phrases_manage_open,
            has_thread,
            anchor,
        );
        self.layout_cache_key = Some(key);
        self.layout_cache_val = Some(layout);
        #[cfg(test)]
        {
            self.layout_cache_builds = self.layout_cache_builds.saturating_add(1);
        }
        layout
    }

    pub(crate) fn cached_find_matches(&mut self, text: &str) -> &[(usize, usize)] {
        if self.find_query.trim().is_empty() || text.is_empty() {
            if !self.find_cache_matches.is_empty() {
                self.find_cache_matches.clear();
            }
            self.find_cache_valid = false;
            return &[];
        }
        let text_sig = text_fingerprint_128(text);
        if !self.find_cache_valid
            || self.find_cache_query != self.find_query
            || self.find_cache_text_sig != text_sig
        {
            self.find_cache_matches = find_comment_matches(text, &self.find_query);
            self.find_cache_text_sig = text_sig;
            self.find_cache_query.clear();
            self.find_cache_query.push_str(&self.find_query);
            self.find_cache_valid = true;
            #[cfg(test)]
            {
                self.find_cache_builds = self.find_cache_builds.saturating_add(1);
            }
        }
        &self.find_cache_matches
    }
}

/// 在单条批注文本中大小写无关地查找所有匹配，返回原始文本的字符区间 `(start_char, end_char)`
pub(crate) fn find_comment_matches(text: &str, query: &str) -> Vec<(usize, usize)> {
    let q = query.trim();
    if q.is_empty() || text.is_empty() {
        return Vec::new();
    }
    let q_chars: Vec<char> = q.chars().flat_map(char::to_lowercase).collect();
    if q_chars.is_empty() {
        return Vec::new();
    }
    let est_chars = if text.is_ascii() {
        text.len()
    } else {
        text.chars().count()
    };
    let mut lowered: Vec<(char, usize)> = Vec::with_capacity(est_chars);
    for (ci, ch) in text.chars().enumerate() {
        for lch in ch.to_lowercase() {
            lowered.push((lch, ci));
        }
    }
    let mut out = Vec::new();
    let qlen = q_chars.len();
    let mut i = 0;
    while i + qlen <= lowered.len() {
        if (0..qlen).all(|k| lowered[i + k].0 == q_chars[k]) {
            let start_ci = lowered[i].1;
            let end_ci = lowered[i + qlen - 1].1 + 1;
            out.push((start_ci, end_ci));
            i += qlen;
        } else {
            i += 1;
        }
    }
    out
}

/// 侧边栏单条批注超过阈值时默认折叠预览，避免一条几十行的批注霸占整个侧栏视口
#[cfg(test)]
pub(crate) fn comment_needs_collapse(text: &str) -> bool {
    text.split('\n').count() > 6 || text.chars().count() > 220
}

/// 生成侧边栏折叠预览文本（最多 6 行且不超过 200 字符）
pub(crate) fn collapsed_comment_preview(text: &str) -> String {
    let mut out = String::new();
    let mut char_total = 0usize;
    let mut truncated = false;
    for (li, line) in text.split('\n').enumerate() {
        if li >= 6 {
            truncated = true;
            break;
        }
        if li > 0 {
            if char_total + 1 > 200 {
                truncated = true;
                break;
            }
            out.push('\n');
            char_total += 1;
        }
        for ch in line.chars() {
            if char_total >= 200 {
                truncated = true;
                break;
            }
            out.push(ch);
            char_total += 1;
        }
        if truncated {
            break;
        }
    }
    if truncated {
        let trimmed = out.trim_end();
        let mut s = trimmed.to_string();
        s.push('…');
        s
    } else {
        out
    }
}

pub(crate) enum ReplyRoot {
    Thread(String),
    Note(sheetcore::notes::Note),
}

impl ReplyRoot {
    fn matches(&self, sh: &sheetcore::Sheet, key: CellRef) -> bool {
        match self {
            Self::Thread(id) => sh.threads.get(&key).and_then(|t| t.entries.first()).is_some_and(|e| &e.id == id),
            Self::Note(note) => !sh.threads.contains_key(&key) && sh.notes.get(&key) == Some(note),
        }
    }
}

/// 只在请求和执行删除时取一次命中集，不复制卡片正文。每张表的版本还要
/// 覆盖原位置换了批注、回复变化，以及确认前后合并范围的变化。
#[derive(PartialEq)]
pub(crate) struct CommentDeleteTarget {
    doc_uid: u64,
    active_sheet: u64,
    scope_all: bool,
    filter: (CommentStatusFilter, String, String),
    sheets: Vec<(u64, u64, u64, u64)>,
    coords: Vec<(usize, u32, u32)>,
}

/// 自定义常用语数量上限。
pub(crate) const MAX_CUSTOM_COMMENT_PHRASES: usize = 40;

/// 添加自定义常用语的结果分类，便于界面保留草稿并展示准确提示。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AddPhraseOutcome {
    Added,
    Empty,
    Duplicate,
    LimitReached,
}

/// 批注侧边栏与常用语模板状态
pub(crate) struct CommentsPanelState {
    pub(crate) scope_all_sheets: bool,
    pub(crate) query: String,
    pub(crate) status_filter: CommentStatusFilter,
    pub(crate) author_filter: String,
    pub(crate) confirm_batch_delete: PendingConfirmation<CommentDeleteTarget>,
    pub(crate) confirm_delete_one: Option<(usize, u32, u32)>,
    pub(crate) custom_phrases: Vec<String>,
    pub(crate) phrases_loaded: bool,
    pub(crate) phrases_manage_open: bool,
    pub(crate) new_phrase_buf: String,
    pub(crate) phrase_notice: Option<AddPhraseOutcome>,
    pub(crate) expanded_cards: std::collections::HashSet<(usize, u32, u32)>,
    cache: CommentsPanelCache,
}

impl Default for CommentsPanelState {
    fn default() -> Self {
        Self {
            scope_all_sheets: false,
            query: String::new(),
            status_filter: CommentStatusFilter::All,
            author_filter: String::new(),
            confirm_batch_delete: PendingConfirmation::default(),
            confirm_delete_one: None,
            custom_phrases: Vec::new(),
            phrases_loaded: false,
            phrases_manage_open: false,
            new_phrase_buf: String::new(),
            phrase_notice: None,
            expanded_cards: std::collections::HashSet::new(),
            cache: CommentsPanelCache::default(),
        }
    }
}

/// 批注列表中的单条结构化视图（统一传统批注与 Excel 365 线程批注）
#[derive(Clone, Debug)]
pub(crate) struct CommentListItem {
    pub(crate) sheet_idx: usize,
    pub(crate) sheet_name: String,
    pub(crate) row: u32,
    pub(crate) col: u32,
    pub(crate) cell_addr: String,
    pub(crate) cell_value: String,
    pub(crate) cell_value_snip: String,
    pub(crate) is_thread: bool,
    pub(crate) resolved: bool,
    pub(crate) author: String,
    pub(crate) text: String,
    pub(crate) reply_count: usize,
    pub(crate) entries: Vec<ThreadEntry>,
    pub(crate) line_count: usize,
    pub(crate) needs_collapse: bool,
    pub(crate) needs_expanded_scroll: bool,
    pub(crate) collapsed_preview: String,
    pub(crate) base_height_collapsed: f32,
    pub(crate) base_height_expanded: f32,
}

impl CommentListItem {
    fn precompute_display_fields(
        cell_value: &str,
        text: &str,
    ) -> (String, usize, bool, bool, String, f32, f32) {
        let cell_value_snip = if cell_value.is_empty() {
            String::new()
        } else {
            cell_value.chars().take(36).collect()
        };
        let mut line_count = 1usize;
        let mut char_count = 0usize;
        let mut cur_line_chars = 0usize;
        let mut est_lines_raw = 0.0f32;
        if !text.is_empty() {
            for ch in text.chars() {
                char_count += 1;
                if ch == '\n' {
                    est_lines_raw += (cur_line_chars as f32 / 24.0).ceil().max(1.0);
                    cur_line_chars = 0;
                    line_count += 1;
                } else {
                    cur_line_chars += 1;
                }
            }
            est_lines_raw += (cur_line_chars as f32 / 24.0).ceil().max(1.0);
        } else {
            est_lines_raw = 1.0;
        }
        let needs_collapse = line_count > 6 || char_count > 220;
        let needs_expanded_scroll = needs_collapse && (line_count > 16 || char_count > 550);
        let collapsed_preview = if needs_collapse {
            collapsed_comment_preview(text)
        } else {
            String::new()
        };
        let extra_val = if cell_value.is_empty() { 0.0 } else { 18.0 };
        let extra_toggle = if needs_collapse { 20.0 } else { 0.0 };
        let base_height_collapsed =
            66.0 + extra_val + extra_toggle + est_lines_raw.clamp(1.0, 6.0) * 16.5;
        let base_height_expanded =
            66.0 + extra_val + extra_toggle + est_lines_raw.clamp(1.0, 14.0) * 16.5;
        (
            cell_value_snip,
            line_count,
            needs_collapse,
            needs_expanded_scroll,
            collapsed_preview,
            base_height_collapsed,
            base_height_expanded,
        )
    }
}

/// ISO-8601 UTC 时间戳（用于线程回复与批注元数据）
pub(crate) fn iso_utc_now() -> String {
    let ts_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format_unix_secs_utc(ts_secs, true)
}

/// 面向普通用户的可读批注时间戳前缀（使用东八区 UTC+8 显示，格式 `[YYYY-MM-DD HH:MM 作者] `）
pub(crate) fn format_comment_timestamp(author: &str) -> String {
    let ts_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
        .saturating_add(8 * 3600);
    let stamp = format_unix_secs_utc(ts_secs, false);
    let who = author.trim();
    if who.is_empty() {
        format!("[{stamp}] ")
    } else {
        format!("[{stamp} {who}] ")
    }
}

fn format_unix_secs_utc(ts_secs: u64, iso_with_seconds: bool) -> String {
    let days = (ts_secs / 86_400) as i64;
    let rem = ts_secs % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y + i64::from(m <= 2);
    if iso_with_seconds {
        format!(
            "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
            rem / 3600,
            (rem % 3600) / 60,
            rem % 60
        )
    } else {
        format!("{y:04}-{m:02}-{d:02} {:02}:{:02}", rem / 3600, (rem % 3600) / 60)
    }
}

fn custom_phrases_path() -> Option<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)?;
    Some(base.join("CELLAN").join("comment_phrases.json"))
}

impl CommentsPanelState {
    pub(crate) fn ensure_phrases_loaded(&mut self) {
        if self.phrases_loaded {
            return;
        }
        self.phrases_loaded = true;
        let Some(path) = custom_phrases_path() else {
            return;
        };
        if let Ok(raw) = std::fs::read_to_string(&path)
            && let Ok(list) = serde_json::from_str::<Vec<String>>(&raw)
        {
            self.custom_phrases = list
                .into_iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .take(MAX_CUSTOM_COMMENT_PHRASES)
                .collect();
        }
    }

    pub(crate) fn save_custom_phrases(&self) {
        let Some(path) = custom_phrases_path() else {
            return;
        };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(data) = serde_json::to_string_pretty(&self.custom_phrases) {
            let _ = std::fs::write(&path, data);
        }
    }

    pub(crate) fn try_add_custom_phrase(&mut self, phrase: &str) -> AddPhraseOutcome {
        self.ensure_phrases_loaded();
        let clean = phrase.trim();
        if clean.is_empty() {
            return AddPhraseOutcome::Empty;
        }
        if BUILTIN_COMMENT_PHRASES.contains(&clean)
            || self.custom_phrases.iter().any(|p| p == clean)
        {
            return AddPhraseOutcome::Duplicate;
        }
        if self.custom_phrases.len() >= MAX_CUSTOM_COMMENT_PHRASES {
            return AddPhraseOutcome::LimitReached;
        }
        self.custom_phrases.push(clean.to_string());
        self.phrase_notice = None;
        self.save_custom_phrases();
        AddPhraseOutcome::Added
    }

    pub(crate) fn add_custom_phrase(&mut self, phrase: &str) -> bool {
        self.try_add_custom_phrase(phrase) == AddPhraseOutcome::Added
    }

    pub(crate) fn remove_custom_phrase(&mut self, idx: usize) -> bool {
        self.ensure_phrases_loaded();
        if idx >= self.custom_phrases.len() {
            return false;
        }
        self.custom_phrases.remove(idx);
        self.phrase_notice = None;
        self.save_custom_phrases();
        true
    }
}

/// 在批注文本末尾智能拼接短语/时间戳（避免黏连，保留已有换行）
pub(crate) fn append_comment_snippet(buf: &mut String, snippet: &str) {
    if snippet.is_empty() {
        return;
    }
    if !buf.is_empty() && !buf.ends_with('\n') && !buf.ends_with(' ') {
        if snippet.starts_with('[') {
            buf.push('\n');
        } else {
            buf.push(' ');
        }
    }
    buf.push_str(snippet);
}

fn quote_sheet_ref(name: &str) -> String {
    let needs_quote = name.is_empty()
        || name.chars().any(|ch| {
            !ch.is_alphanumeric() && ch != '_' && !('\u{4E00}'..='\u{9FFF}').contains(&ch)
        });
    if needs_quote {
        format!("'{}'", name.replace('\'', "''"))
    } else {
        name.to_string()
    }
}

impl SheetApp {
    pub(crate) fn comment_author_default(&self) -> String {
        if self.app.my_name.trim().is_empty() {
            "CELLAN".to_string()
        } else {
            self.app.my_name.trim().to_string()
        }
    }

    pub(crate) fn toggle_comments_panel(&mut self, ctx: &egui::Context) {
        use crate::app_state::{CloseReason, RightSidebarSlot};
        if self.is_non_ai_sidebar_open(RightSidebarSlot::Comments) {
            if !crate::ui_kit::workspace_panels::visible(ctx, self.doc_uid, false) {
                crate::ui_kit::workspace_panels::reveal(ctx, self.doc_uid, false);
                return;
            }
            self.close_non_ai_sidebar(RightSidebarSlot::Comments, CloseReason::UserDismiss);
            self.status = "已关闭批注管理面板".into();
        } else {
            self.open_non_ai_sidebar(RightSidebarSlot::Comments);
            self.status = "已打开批注管理面板".into();
        }
    }

    fn commented_cell_value(&self, sh: &sheetcore::model::Sheet, r: u32, c: u32) -> String {
        sh.get(r, c)
            .filter(|cell| !cell.is_blank())
            .map(|cell| {
                let st = self.wb.styles.get(sh.style_of(r, c));
                sheetcore::style::format_value_in(self.wb.date_system, &cell.value, &st.format)
            })
            .unwrap_or_default()
    }

    /// Reads the cell values shown on the cards again, leaving the comments themselves alone.
    /// Returns whether a card changed its height.
    fn refresh_comment_values(&self, items: &mut [CommentListItem]) -> bool {
        let mut resized = false;
        for item in items {
            let Some(sh) = self.wb.sheets.get(item.sheet_idx) else { continue };
            let value = self.commented_cell_value(sh, item.row, item.col);
            if value != item.cell_value {
                let (snip, _, _, _, _, collapsed, expanded) =
                    CommentListItem::precompute_display_fields(&value, &item.text);
                resized |= collapsed != item.base_height_collapsed;
                item.cell_value = value;
                item.cell_value_snip = snip;
                item.base_height_collapsed = collapsed;
                item.base_height_expanded = expanded;
            }
        }
        resized
    }

    /// 汇总当前工作表或整个工作簿的全部批注与线程会话（按 sheet, row, col 有序去重）
    pub(crate) fn collect_comment_items(&self, scope_all_sheets: bool) -> Vec<CommentListItem> {
        let mut items = Vec::new();
        let sheet_range: Vec<usize> = if scope_all_sheets {
            (0..self.wb.sheets.len()).collect()
        } else {
            vec![self.sheet_idx]
        };
        for si in sheet_range {
            let Some(sh) = self.wb.sheets.get(si) else {
                continue;
            };
            let keys = self.sheet_comment_keys(si);
            for (r, c) in keys {
                let key = CellRef::new(r, c);
                let cell_value = self.commented_cell_value(sh, r, c);
                let cell_addr = cell_name(r, c);
                if let Some(tc) = sh.threads.get(&key) {
                    let text = tc.summary_text();
                    let (
                        cell_value_snip,
                        line_count,
                        needs_collapse,
                        needs_expanded_scroll,
                        collapsed_preview,
                        base_height_collapsed,
                        base_height_expanded,
                    ) = CommentListItem::precompute_display_fields(&cell_value, &text);
                    items.push(CommentListItem {
                        sheet_idx: si,
                        sheet_name: sh.name.clone(),
                        row: r,
                        col: c,
                        cell_addr,
                        cell_value,
                        cell_value_snip,
                        is_thread: true,
                        resolved: tc.resolved,
                        author: tc.root_author().to_string(),
                        text,
                        reply_count: tc.entries.len().saturating_sub(1),
                        entries: tc.entries.clone(),
                        line_count,
                        needs_collapse,
                        needs_expanded_scroll,
                        collapsed_preview,
                        base_height_collapsed,
                        base_height_expanded,
                    });
                } else if let Some(n) = sh.notes.get(&key) {
                    let (
                        cell_value_snip,
                        line_count,
                        needs_collapse,
                        needs_expanded_scroll,
                        collapsed_preview,
                        base_height_collapsed,
                        base_height_expanded,
                    ) = CommentListItem::precompute_display_fields(&cell_value, &n.text);
                    items.push(CommentListItem {
                        sheet_idx: si,
                        sheet_name: sh.name.clone(),
                        row: r,
                        col: c,
                        cell_addr,
                        cell_value,
                        cell_value_snip,
                        is_thread: false,
                        resolved: false,
                        author: n.author.clone(),
                        text: n.text.clone(),
                        reply_count: 0,
                        entries: Vec::new(),
                        line_count,
                        needs_collapse,
                        needs_expanded_scroll,
                        collapsed_preview,
                        base_height_collapsed,
                        base_height_expanded,
                    });
                }
            }
        }
        items
    }

    pub(crate) fn validate_thread_limits(
        total_entries: usize,
        texts: &[&str],
        authors: &[&str],
    ) -> Result<(), String> {
        if total_entries > sheetcore::sync::MAX_THREAD_ENTRIES {
            return Err(format!(
                "单格批注线程最多支持 {} 条发言，无法继续添加",
                sheetcore::sync::MAX_THREAD_ENTRIES
            ));
        }
        for &t in texts {
            if t.len() > sheetcore::sync::MAX_THREAD_ENTRY_TEXT_BYTES {
                return Err("单条批注内容超过 64 KB 上限，无法保存".into());
            }
        }
        for &a in authors {
            if a.len() > sheetcore::sync::MAX_SHORT_TEXT {
                return Err("批注作者名称过长，无法保存".into());
            }
        }
        Ok(())
    }

    pub(super) fn thread_change_allowed(&mut self, needed: bool) -> bool {
        if needed && self.net.as_ref().is_some_and(|net| !net.supports_thread_changes()) {
            self.set_status_warn("此操作会更改批注会话，请先升级协作主持人再重试");
            return false;
        }
        true
    }

    pub(super) fn thread_edit_fits(&mut self, before: Option<&ThreadedComment>, after: Option<&ThreadedComment>) -> bool {
        if self.net.is_some() && !sheetcore::sync::thread_snapshots_fit(before.into_iter().chain(after)) {
            self.status = "批注会话过长，本次更改超出协作同步上限".into();
            return false;
        }
        true
    }

    pub(super) fn thread_rects_allowed(&mut self, sheet: usize, rects: &[(u32, u32, u32, u32)]) -> bool {
        if self.net.as_ref().is_none_or(|net| net.supports_thread_changes()) { return true; }
        let sh = self.wb.sheet(sheet);
        let touched = sh.threads.keys().any(|key| {
            let (top, left, bottom, right) = sh.merge_at(key.row, key.col)
                .unwrap_or((key.row, key.col, key.row, key.col));
            rects.iter().any(|&(r1, c1, r2, c2)| top <= r2 && bottom >= r1 && left <= c2 && right >= c1)
        });
        self.thread_change_allowed(touched)
    }

    pub(super) fn broadcast_thread_change(
        &mut self, sheet: usize, row: u32, col: u32, before: Option<&ThreadedComment>,
        after: Option<&ThreadedComment>, before_note: Option<&Note>, legacy_note: Option<&Note>,
    ) -> bool {
        if self.net.is_none() { return true; }
        self.send_ordered_sheet_meta(sheet, sheetcore::sync::SheetMetaKind::ThreadChange {
            row, col, before: before.cloned().map(Box::new), after: after.cloned().map(Box::new),
            before_note: before.is_none().then(|| before_note.cloned().map(Box::new)).flatten(),
            legacy_note: legacy_note.cloned().map(Box::new),
        })
    }

    /// Sends comment changes in order and returns the cells that were not sent. With
    /// `stop_on_failure`, nothing after the first failure is sent, so the caller can apply
    /// exactly the cells the room received.
    pub(super) fn send_comment_diffs_ordered(
        &mut self,
        sheet: usize,
        notes: &[((u32, u32), Option<Note>, Option<Note>)],
        threads: &[((u32, u32), Option<ThreadedComment>, Option<ThreadedComment>)],
        stop_on_failure: bool,
    ) -> std::collections::BTreeSet<(u32, u32)> {
        let mut unsent = std::collections::BTreeSet::new();
        if self.net.is_none() {
            return unsent;
        }
        let note_targets: std::collections::HashMap<_, _> = notes
            .iter()
            .map(|(pos, b, a)| (*pos, (b.as_ref(), a.as_ref())))
            .collect();
        let thread_cells: std::collections::HashSet<_> =
            threads.iter().map(|(pos, _, _)| *pos).collect();
        for &(pos, _, ref note) in notes {
            if !thread_cells.contains(&pos) {
                if stop_on_failure && !unsent.is_empty() {
                    unsent.insert(pos);
                    continue;
                }
                let kind = match note {
                    Some(n) => sheetcore::sync::SheetMetaKind::Note {
                        row: pos.0,
                        col: pos.1,
                        author: n.author.clone(),
                        text: Some(n.text.clone()),
                    },
                    None => sheetcore::sync::SheetMetaKind::Note {
                        row: pos.0,
                        col: pos.1,
                        author: String::new(),
                        text: None,
                    },
                };
                if !self.send_ordered_sheet_meta(sheet, kind) {
                    unsent.insert(pos);
                }
            }
        }
        for &(pos, ref before, ref after) in threads {
            if stop_on_failure && !unsent.is_empty() {
                unsent.insert(pos);
                continue;
            }
            let (old, new) = note_targets.get(&pos).copied().unwrap_or_default();
            let legacy = if after.is_none() { new } else { None };
            let kind = sheetcore::sync::SheetMetaKind::ThreadChange {
                row: pos.0,
                col: pos.1,
                before: before.clone().map(Box::new),
                after: after.clone().map(Box::new),
                before_note: before.is_none().then(|| old.cloned().map(Box::new)).flatten(),
                legacy_note: legacy.cloned().map(Box::new),
            };
            if !self.send_ordered_sheet_meta(sheet, kind) {
                unsent.insert(pos);
            }
        }
        unsent
    }

    pub(super) fn broadcast_comment_diffs(
        &mut self,
        sheet: usize,
        notes: &[((u32, u32), Option<Note>, Option<Note>)],
        threads: &[((u32, u32), Option<ThreadedComment>, Option<ThreadedComment>)],
    ) -> bool {
        self.send_comment_diffs_ordered(sheet, notes, threads, false).is_empty()
    }

    /// 写入/更新单元格批注（统一撤销 + 协作广播；供侧边栏、查找替换与 AI 工具复用）
    pub(crate) fn set_comment_cell(
        &mut self,
        sheet: usize,
        r: u32,
        c: u32,
        text: &str,
        author_override: Option<&str>,
        as_thread: bool,
    ) -> Result<bool, String> {
        if sheet >= self.wb.sheets.len() {
            return Err("目标工作表不存在".into());
        }
        let (r, c) = self
            .wb
            .sheet(sheet)
            .merge_at(r, c)
            .map(|(mr1, mc1, _, _)| (mr1, mc1))
            .unwrap_or((r, c));
        if !self.preflight_comment_write_on(sheet, &[(r, c)], "设置批注") {
            return Err(self.status.clone());
        }
        let cleaned = text.trim_end_matches(&['\r', '\n'][..]).to_string();
        if cleaned.trim().is_empty() {
            return Ok(self.batch_delete_comments(&[(sheet, r, c)], "删除批注") > 0);
        }
        let key = CellRef::new(r, c);
        let old_note = self.wb.sheet(sheet).notes.get(&key).cloned();
        let old_thread = self.wb.sheet(sheet).threads.get(&key).cloned();
        let author = author_override
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .map(str::to_string)
            .or_else(|| {
                old_note
                    .as_ref()
                    .map(|n| n.author.trim().to_string())
                    .filter(|a| !a.is_empty())
            })
            .or_else(|| {
                old_thread
                    .as_ref()
                    .map(|tc| tc.root_author().trim().to_string())
                    .filter(|a| !a.is_empty())
            })
            .unwrap_or_else(|| self.comment_author_default());

        let new_thread = if let Some(mut tc) = old_thread.clone() {
            if let Some(first) = tc.entries.first_mut() {
                first.text = cleaned.clone();
            } else {
                tc.entries.push(ThreadEntry {
                    id: new_ooxml_guid(),
                    author: author.clone(),
                    timestamp: iso_utc_now(),
                    text: cleaned.clone(),
                });
            }
            Some(tc)
        } else if as_thread {
            Some(ThreadedComment {
                r,
                c,
                resolved: false,
                entries: vec![ThreadEntry {
                    id: new_ooxml_guid(),
                    author: author.clone(),
                    timestamp: iso_utc_now(),
                    text: cleaned.clone(),
                }],
            })
        } else {
            None
        };

        let projected_entries = new_thread.as_ref().map_or(0, |tc| tc.entries.len());
        if let Err(err) =
            Self::validate_thread_limits(projected_entries, &[cleaned.as_str()], &[author.as_str()])
        {
            self.status = err.clone();
            return Err(err);
        }

        let effective_text = new_thread
            .as_ref()
            .map(|tc| tc.summary_text())
            .unwrap_or_else(|| cleaned.clone());
        let new_note = Note {
            r,
            c,
            text: effective_text,
            author,
        };
        let changed_note = old_note.as_ref() != Some(&new_note);
        let changed_thread = old_thread != new_thread;
        if changed_thread && (!self.thread_change_allowed(true) || !self.thread_edit_fits(old_thread.as_ref(), new_thread.as_ref())) { return Err(self.status.clone()); }
        if !changed_note && !changed_thread {
            return Ok(false);
        }
        let synced = if changed_thread {
            self.broadcast_thread_change(sheet, r, c, old_thread.as_ref(), new_thread.as_ref(), old_note.as_ref(), None)
        } else {
            self.broadcast_note_meta(sheet, r, c, Some(&new_note))
        };
        if !synced {
            let err = format!("{} 的批注未能同步到协作成员，已保留原批注", cell_name(r, c));
            self.status = err.clone();
            return Err(err);
        }
        let label = if old_note.is_some() || old_thread.is_some() {
            "编辑批注"
        } else {
            "新建批注"
        };
        let edit = sheetcore::undo::MetaEdit {
            sheet,
            notes: vec![((r, c), old_note, Some(new_note))],
            threads: if changed_thread {
                vec![((r, c), old_thread, new_thread)]
            } else {
                Vec::new()
            },
            ..Default::default()
        };
        self.wb.apply_accepted_comments(&edit);
        let _delegated_scope = self
            .net
            .is_some()
            .then(crate::collab_session::scoped_delegated_pre_broadcast_meta_verified);
        self.commit_meta_tx(
            label,
            (sheet, r, c),
            edit,
            sheetcore::tx::RecalcScope::None,
            false,
            Vec::new(),
        );
        self.status = format!("已保存 {} 的批注", cell_name(r, c));
        Ok(true)
    }

    pub(crate) fn begin_panel_reply(&mut self, si: usize, r: u32, c: u32) {
        let sh = self.wb.sheet(si);
        let key = CellRef::new(r, c);
        let root = sh.threads.get(&key).and_then(|t| t.entries.first())
            .map(|entry| ReplyRoot::Thread(entry.id.clone()))
            .or_else(|| sh.notes.get(&key).cloned().map(ReplyRoot::Note));
        self.doc.comments.reply_target = root.map(|root| (sh.identity, key, root));
        self.doc.comments.reply_draft.clear();
    }

    fn replying_to(&self, si: usize, r: u32, c: u32) -> bool {
        self.doc.comments.reply_target.as_ref().is_some_and(|(id, at, root)| {
            *at == CellRef::new(r, c) && self.wb.sheets.get(si)
                .is_some_and(|sh| sh.identity == *id && root.matches(sh, *at))
        })
    }

    /// A name prompt may have stayed open across a tab change or sheet reordering.
    pub(crate) fn send_panel_reply(&mut self, doc_uid: u64, sheet_id: u64, r: u32, c: u32, draft: &str) {
        if self.doc_uid != doc_uid
            || self.doc.comments.reply_draft != draft
        {
            return;
        }
        let Some(si) = self.wb.sheets.iter().position(|s| s.identity == sheet_id) else { return };
        if !self.replying_to(si, r, c) {
            self.set_status_warn(crate::i18n::pick("原批注已不存在", "The original comment no longer exists"));
            return;
        }
        // reply_comment_cell resolves a merged address to the top-left cell.
        // A draft belongs to its original thread even if the area merged later.
        if self.covered_by_merge(si, r, c, "回复", "replying") {
            return;
        }
        match self.reply_comment_cell(si, r, c, draft, None) {
            Ok(_) => {
                self.doc.comments.reply_target = None;
                self.doc.comments.reply_draft.clear();
            }
            Err(err) => self.set_status_warn(err),
        }
    }

    /// A record kept under a merged area cannot be reached through the grid, which resolves the
    /// address to the top-left cell and so to another record.
    fn covered_by_merge(&mut self, si: usize, r: u32, c: u32, action: &str, action_en: &str) -> bool {
        let covered = self
            .wb
            .sheet(si)
            .merge_at(r, c)
            .is_some_and(|(top, left, _, _)| (top, left) != (r, c));
        if covered {
            self.set_status_warn(crate::i18n::pick(
                &format!("原批注所在单元格已合并，请先取消合并再{action}"),
                &format!("The original cell has been merged. Unmerge it before {action_en}."),
            ));
        }
        covered
    }

    /// 向指定单元格追加线程回复（若原先为传统批注则平滑升级为线程会话）
    pub(crate) fn reply_comment_cell(
        &mut self,
        sheet: usize,
        r: u32,
        c: u32,
        reply_text: &str,
        author_override: Option<&str>,
    ) -> Result<usize, String> {
        if sheet >= self.wb.sheets.len() {
            return Err("目标工作表不存在".into());
        }
        let reply_clean = reply_text.trim();
        if reply_clean.is_empty() {
            return Err("回复内容不能为空".into());
        }
        let (r, c) = self
            .wb
            .sheet(sheet)
            .merge_at(r, c)
            .map(|(mr1, mc1, _, _)| (mr1, mc1))
            .unwrap_or((r, c));
        if !self.preflight_comment_write_on(sheet, &[(r, c)], "回复批注") {
            return Err(self.status.clone());
        }
        let key = CellRef::new(r, c);
        let old_note = self.wb.sheet(sheet).notes.get(&key).cloned();
        let old_thread = self.wb.sheet(sheet).threads.get(&key).cloned();
        let author = author_override
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| self.comment_author_default());
        let ts = iso_utc_now();

        let seed_root = if old_thread.is_none() {
            old_note.as_ref().and_then(|on| {
                (!on.text.trim().is_empty()).then(|| ThreadEntry {
                    id: new_ooxml_guid(),
                    author: if on.author.trim().is_empty() {
                        author.clone()
                    } else {
                        on.author.trim().to_string()
                    },
                    timestamp: ts.clone(),
                    text: on.text.clone(),
                })
            })
        } else {
            None
        };
        let projected_len = old_thread
            .as_ref()
            .map(|tc| tc.entries.len())
            .unwrap_or_else(|| usize::from(seed_root.is_some()))
            + 1;
        let mut check_texts: Vec<&str> = vec![reply_clean];
        let mut check_authors: Vec<&str> = vec![author.as_str()];
        if let Some(ref root) = seed_root {
            check_texts.push(root.text.as_str());
            check_authors.push(root.author.as_str());
        }
        if let Err(err) =
            Self::validate_thread_limits(projected_len, &check_texts, &check_authors)
        {
            self.status = err.clone();
            return Err(err);
        }

        let new_entry = ThreadEntry {
            id: new_ooxml_guid(),
            author,
            timestamp: ts,
            text: reply_clean.to_string(),
        };

        let (edit, count) = plan_comment_reply(
            sheet, (r, c), old_note, old_thread, seed_root.as_ref(), &new_entry,
        );
        if !self.broadcast_thread_reply_meta(sheet, r, c, seed_root, new_entry) {
            let err = format!(
                "{} 的线程回复未能同步（可能已达 {} 条上限或连接已断开），已保留原批注",
                cell_name(r, c),
                sheetcore::sync::MAX_THREAD_ENTRIES
            );
            self.status = err.clone();
            return Err(err);
        }
        self.wb.apply_accepted_comments(&edit);
        let _delegated_scope = self
            .net
            .is_some()
            .then(crate::collab_session::scoped_delegated_pre_broadcast_meta_verified);
        self.commit_meta_tx(
            "回复批注线程",
            (sheet, r, c),
            edit,
            sheetcore::tx::RecalcScope::None,
            false,
            Vec::new(),
        );
        self.status = format!("已在 {} 添加线程回复", cell_name(r, c));
        Ok(count)
    }

    /// Compute the replacement only for accepted requests. A rejected room
    /// message must not convert a legacy note, even transiently.
    fn stage_comment_resolution(
        &mut self,
        sheet: usize,
        r: u32,
        c: u32,
        before: Option<&ThreadedComment>,
        seed_root: Option<ThreadEntry>,
        resolved: bool,
    ) -> Option<ThreadedComment> {
        if self.net.is_some()
            && !self.send_ordered_sheet_meta(
                sheet,
                sheetcore::sync::SheetMetaKind::ThreadResolve {
                    row: r,
                    col: c,
                    seed_root: seed_root.clone().map(Box::new),
                    resolved,
                },
            )
        {
            return None;
        }
        let mut after = before.cloned().unwrap_or_else(|| ThreadedComment {
            r,
            c,
            resolved,
            entries: seed_root.into_iter().collect(),
        });
        after.resolved = resolved;
        Some(after)
    }

    /// 按批注的存储坐标更新状态。批注面板已给出原键，格编辑器在打开时已定位锚点。
    pub(crate) fn set_comment_resolved(
        &mut self,
        sheet: usize,
        r: u32,
        c: u32,
        resolved: bool,
    ) -> Result<bool, String> {
        if sheet >= self.wb.sheets.len() {
            return Err("目标工作表不存在".into());
        }
        if !self.preflight_comment_write_on(sheet, &[(r, c)], "更新批注状态") {
            return Err(self.status.clone());
        }
        let key = CellRef::new(r, c);
        let old_note = self.wb.sheet(sheet).notes.get(&key).cloned();
        let old_thread = self.wb.sheet(sheet).threads.get(&key).cloned();
        if old_thread.is_none() && old_note.is_none() {
            return Ok(false);
        }
        if let Some(ref tc) = old_thread
            && tc.resolved == resolved
        {
            return Ok(false);
        }
        let default_author = self.comment_author_default();
        let seed_root = if old_thread.is_none() {
            old_note.as_ref().map(|n| ThreadEntry {
                id: new_ooxml_guid(),
                author: if n.author.trim().is_empty() {
                    default_author.clone()
                } else {
                    n.author.trim().to_string()
                },
                timestamp: iso_utc_now(),
                text: n.text.clone(),
            })
        } else {
            None
        };
        if let Some(ref root) = seed_root {
            if let Err(err) =
                Self::validate_thread_limits(1, &[root.text.as_str()], &[root.author.as_str()])
            {
                self.status = err.clone();
                return Err(err);
            }
        }
        let Some(new_tc) =
            self.stage_comment_resolution(sheet, r, c, old_thread.as_ref(), seed_root, resolved)
        else {
            let err = format!(
                "{} 的批注状态未能同步到协作成员，已保留原批注",
                cell_name(r, c)
            );
            self.status = err.clone();
            return Err(err);
        };
        let new_note = new_tc.summary_note();
        let edit = sheetcore::undo::MetaEdit {
            sheet,
            notes: vec![((r, c), old_note, Some(new_note))],
            threads: vec![((r, c), old_thread, Some(new_tc))],
            ..Default::default()
        };
        self.wb.apply_accepted_comments(&edit);
        let _delegated_scope = self
            .net
            .is_some()
            .then(crate::collab_session::scoped_delegated_pre_broadcast_meta_verified);
        self.commit_meta_tx(
            if resolved {
                "标记批注已解决"
            } else {
                "重新打开批注"
            },
            (sheet, r, c),
            edit,
            sheetcore::tx::RecalcScope::None,
            false,
            Vec::new(),
        );
        self.status = format!(
            "已将 {} 批注标记为{}",
            cell_name(r, c),
            if resolved { "已解决" } else { "未解决" }
        );
        Ok(true)
    }

    /// 合并格内不同坐标仍可能各有批注。按表、行、列去重，不能用合并锚点替换命中项。
    fn comment_targets_by_sheet(
        &self,
        targets: &[(usize, u32, u32)],
    ) -> std::collections::BTreeMap<usize, Vec<(u32, u32)>> {
        let mut by_sheet: std::collections::BTreeMap<usize, Vec<(u32, u32)>> =
            std::collections::BTreeMap::new();
        for &(si, r, c) in targets {
            if si < self.wb.sheets.len() {
                by_sheet.entry(si).or_default().push((r, c));
            }
        }
        for coords in by_sheet.values_mut() {
            coords.sort_unstable();
            coords.dedup();
        }
        by_sheet
    }

    fn commit_note_batch(
        &mut self,
        label: &str,
        first_focus: Option<(usize, u32, u32)>,
        note_edit: sheetcore::undo::NoteUndoEdit,
        failed: usize,
        note_cov_before: &[(usize, bool, bool, bool)],
    ) {
        let was_delegated_eligible = !note_cov_before.is_empty();
        if let Some(focus) = first_focus
            && !note_edit.is_empty()
        {
            let _delegated_scope = (self.net.is_some() && failed == 0)
                .then(crate::collab_session::scoped_delegated_pre_broadcast_cell_action);
            let note_cov_edit = (was_delegated_eligible && failed == 0).then(|| note_edit.clone());
            self.commit_fill_notes_tx(
                sheetcore::undo::Action {
                    label: label.into(),
                    deltas: Vec::new(),
                    focus,
                    merges: None,
                    snap_before: None,
                    snap_after: None,
                    by_site: 0,
                    pictures: None,
                    shapes: None,
                    refresh_sizes: None,
                },
                Some(note_edit),
                false,
                sheetcore::tx::RecalcScope::None,
                false,
                &[],
                false,
            );
            if let Some(note_cov_edit) = note_cov_edit {
                self.mark_note_undo_edit_record_metadata_synced(&note_cov_edit, note_cov_before);
            }
        }
    }

    fn apply_comment_batch_sheet(
        &mut self,
        edits: sheetcore::undo::MetaEdit,
        batch: &mut sheetcore::undo::NoteUndoEdit,
    ) {
        self.wb.apply_accepted_comments(&edits);
        let si = edits.sheet;
        batch
            .notes
            .extend(edits.notes.into_iter().map(|(pos, b, a)| (si, pos, b, a)));
        batch
            .threads
            .extend(edits.threads.into_iter().map(|(pos, b, a)| (si, pos, b, a)));
    }

    /// 批量标记一批批注为已解决/未解决（按工作表合并撤销步，同步广播）
    pub(crate) fn batch_set_comments_resolved(
        &mut self,
        targets: &[(usize, u32, u32)],
        resolved: bool,
    ) -> usize {
        let default_author = self.comment_author_default();
        let by_sheet = self.comment_targets_by_sheet(targets);
        let label = if resolved {
            "批量标记批注已解决"
        } else {
            "批量重新打开批注"
        };
        if by_sheet
            .iter()
            .any(|(&si, coords)| !self.preflight_comment_write_on(si, coords, label))
        {
            return 0;
        }
        let sheet_indices: Vec<usize> = by_sheet.keys().copied().collect();
        let was_delegated_eligible = self.net.is_some()
            && self.tasks.saving.is_none()
            && self.is_delegated_or_live_remote_guest()
            && self.only_shared_or_pending_outbox_edits();
        let note_cov_before = if was_delegated_eligible {
            self.capture_record_meta_coverage(&sheet_indices)
        } else {
            Vec::new()
        };
        let mut failed = 0;
        let mut first = None;
        let mut edit = sheetcore::undo::NoteUndoEdit::default();
        let ts = iso_utc_now();
        for (si, coords) in by_sheet {
            let mut accepted = sheetcore::undo::MetaEdit {
                sheet: si,
                ..Default::default()
            };
            for (r, c) in coords {
                let sh = self.wb.sheet(si);
                let key = CellRef::new(r, c);
                let old_note = sh.notes.get(&key).cloned();
                let old_thread = sh.threads.get(&key).cloned();
                if old_note.is_none() && old_thread.is_none() {
                    continue;
                }
                if let Some(ref tc) = old_thread
                    && tc.resolved == resolved
                {
                    continue;
                }
                let seed_root = if old_thread.is_none() {
                    let n = old_note.as_ref().unwrap();
                    Some(ThreadEntry {
                        id: new_ooxml_guid(),
                        author: if n.author.trim().is_empty() {
                            default_author.clone()
                        } else {
                            n.author.trim().to_string()
                        },
                        timestamp: ts.clone(),
                        text: n.text.clone(),
                    })
                } else {
                    None
                };
                if let Some(root) = seed_root.as_ref()
                    && Self::validate_thread_limits(1, &[&root.text], &[&root.author]).is_err()
                {
                    failed += 1;
                    continue;
                }
                let Some(new_tc) = self.stage_comment_resolution(
                    si,
                    r,
                    c,
                    old_thread.as_ref(),
                    seed_root,
                    resolved,
                ) else {
                    failed += 1;
                    continue;
                };
                accepted
                    .notes
                    .push(((r, c), old_note, Some(new_tc.summary_note())));
                accepted.threads.push(((r, c), old_thread, Some(new_tc)));
                first.get_or_insert((si, r, c));
            }
            self.apply_comment_batch_sheet(accepted, &mut edit);
        }
        let total_changed = edit.threads.len();
        self.commit_note_batch(label, first, edit, failed, &note_cov_before);
        if failed > 0 {
            self.status =
                format!("已更新 {total_changed} 条批注，另有 {failed} 条未同步，保留原值");
        } else if total_changed > 0 {
            self.status = format!(
                "已批量将 {total_changed} 条批注标记为{}",
                if resolved { "已解决" } else { "未解决" }
            );
        }
        total_changed
    }

    /// 批量删除多格批注与线程（按工作表合并为原子撤销步并同步广播）
    pub(crate) fn batch_delete_comments(
        &mut self,
        targets: &[(usize, u32, u32)],
        label: &str,
    ) -> usize {
        let by_sheet = self.comment_targets_by_sheet(targets);
        let changes_thread = by_sheet.iter().any(|(&si, coords)| coords.iter().any(|&(r, c)|
            self.wb.sheet(si).threads.contains_key(&CellRef::new(r, c))));
        if !self.thread_change_allowed(changes_thread) { return 0; }
        if by_sheet.iter().any(|(&si, coords)| !self.preflight_comment_write_on(si, coords, label)) {
            return 0;
        }
        let sheet_indices: Vec<usize> = by_sheet.keys().copied().collect();
        let was_delegated_eligible = self.net.is_some()
            && self.tasks.saving.is_none()
            && self.is_delegated_or_live_remote_guest()
            && self.only_shared_or_pending_outbox_edits();
        let note_cov_before = if was_delegated_eligible {
            self.capture_record_meta_coverage(&sheet_indices)
        } else {
            Vec::new()
        };
        let mut failed = 0;
        let mut total_deleted = 0;
        let mut first = None;
        let mut edit = sheetcore::undo::NoteUndoEdit::default();
        for (si, coords) in by_sheet {
            let sh = self.wb.sheet(si);
            let sid = sh.identity;
            let mut note_diffs = Vec::new();
            let mut thread_diffs = Vec::new();
            for &(r, c) in &coords {
                let key = CellRef::new(r, c);
                if let Some(n) = sh.notes.get(&key) {
                    note_diffs.push(((r, c), Some(n.clone()), None));
                }
                if let Some(t) = sh.threads.get(&key) {
                    thread_diffs.push(((r, c), Some(t.clone()), None));
                }
            }
            let unsent = self.send_comment_diffs_ordered(si, &note_diffs, &thread_diffs, false);
            failed += unsent.len();
            let mut accepted = sheetcore::undo::MetaEdit {
                sheet: si,
                ..Default::default()
            };
            // Pinned cards are view state. Only discard them for actual
            // removals confirmed by the room, never for a stale target.
            for (r, c) in coords {
                if unsent.contains(&(r, c)) {
                    continue;
                }
                let key = CellRef::new(r, c);
                let live = self.wb.sheet(si);
                if !live.notes.contains_key(&key) && !live.threads.contains_key(&key) {
                    continue;
                }
                self.doc.comments.pinned_comments.remove(&(sid, key));
                self.doc.comments.comment_card_offsets.remove(&(sid, key));
                self.doc.comments.hidden_in_show_all.remove(&(sid, key));
                first.get_or_insert((si, r, c));
                total_deleted += 1;
            }
            note_diffs.retain(|(pos, _, _)| !unsent.contains(pos));
            thread_diffs.retain(|(pos, _, _)| !unsent.contains(pos));
            accepted.notes = note_diffs;
            accepted.threads = thread_diffs;
            self.apply_comment_batch_sheet(accepted, &mut edit);
        }
        self.commit_note_batch(label, first, edit, failed, &note_cov_before);
        if failed > 0 {
            self.status =
                format!("已删除 {total_deleted} 条批注，另有 {failed} 条未同步，保留原值");
            return total_deleted;
        }
        if total_deleted > 0 {
            self.status = format!("已删除 {total_deleted} 条批注");
        }
        total_deleted
    }

    /// 查找/替换中的「批注替换」：更新单格传统批注或线程条目正文（完整撤销 + 协作广播）
    pub(crate) fn replace_comment_text_at(
        &mut self,
        sheet: usize,
        r: u32,
        c: u32,
        needle: &str,
        replace: &str,
        whole_cell: bool,
        match_case: bool,
    ) -> Result<bool, String> {
        if sheet >= self.wb.sheets.len() || needle.is_empty() {
            return Ok(false);
        }
        let replace_one = |src: &str| -> String {
            if whole_cell {
                let eq = if match_case {
                    src == needle
                } else {
                    src.to_lowercase() == needle.to_lowercase()
                };
                if eq {
                    replace.to_string()
                } else {
                    src.to_string()
                }
            } else {
                sheetcore::search::replace_in_text(src, needle, replace, match_case)
            }
        };

        crate::find_replace::replace_comment_with(self, sheet, r, c, replace_one)
    }

    /// 普通与通配符替换共用预检。所有替换结果与各表写入权限全部通过检查后才广播并写入，
    /// 并将跨工作表的批注/线程修改合并为单步原子撤销项。
    pub(super) fn replace_all_comments_with_opts(&mut self) -> usize {
        let needle = self.find.find.clone();
        if needle.is_empty() {
            return 0;
        }
        let opts = self.search_opts();
        let replace = self.find.replace.clone();
        let replacer = sheetcore::search::CompiledReplace::new(&needle, &replace, &opts);
        let mut scratch = sheetcore::search::ReplaceScratch::default();
        let mut replace_one = |src: &str| replacer.replace_with_scratch(src, &mut scratch);
        let mut by_sheet = std::collections::BTreeMap::<usize, Vec<_>>::new();
        let mut seen = std::collections::HashSet::<(usize, u32, u32)>::new();
        for hit in self.find_hits() {
            let (si, r, c) = (hit.sheet, hit.row, hit.col);
            if !seen.insert((si, r, c)) {
                continue;
            }
            let key = CellRef::new(r, c);
            let sh = self.wb.sheet(si);
            let old_note = sh.notes.get(&key).cloned();
            let old_thread = sh.threads.get(&key).cloned();
            let mut new_thread = old_thread.clone();
            let new_note = if let Some(tc) = &mut new_thread {
                for entry in &mut tc.entries {
                    entry.text = replace_one(&entry.text);
                }
                if Some(&*tc) == old_thread.as_ref() {
                    continue;
                }
                if !self.thread_change_allowed(true)
                    || !self.thread_edit_fits(old_thread.as_ref(), Some(tc))
                {
                    return 0;
                }
                let texts: Vec<_> = tc.entries.iter().map(|e| e.text.as_str()).collect();
                let authors: Vec<_> = tc.entries.iter().map(|e| e.author.as_str()).collect();
                if let Err(err) = Self::validate_thread_limits(tc.entries.len(), &texts, &authors) {
                    self.status = err;
                    return 0;
                }
                tc.summary_note()
            } else if let Some(mut note) = old_note.clone() {
                let next = replace_one(&note.text);
                if next == note.text {
                    continue;
                }
                if let Err(err) = Self::validate_thread_limits(0, &[&next], &[&note.author]) {
                    self.status = err;
                    return 0;
                }
                note.text = next;
                note
            } else {
                continue;
            };
            by_sheet.entry(si).or_default().push(((r, c), old_note, new_note, old_thread, new_thread));
        }
        if by_sheet.is_empty() {
            self.status = format!("未在批注中找到可替换的「{needle}」");
            return 0;
        }
        for changes in by_sheet.values_mut() {
            changes.sort_unstable_by_key(|change| change.0);
        }
        // 原子预检：在修改任何工作表或发送任何广播之前，检查全部涉及工作表的对象权限、写入权限与协作锁。
        for (&si, changes) in &by_sheet {
            let coords: Vec<_> = changes.iter().map(|change| change.0).collect();
            if !self.preflight_comment_write_on(si, &coords, "全部替换批注") {
                return 0;
            }
        }
        let sheet_indices: Vec<usize> = by_sheet.keys().copied().collect();
        let was_delegated_eligible = self.net.is_some()
            && self.tasks.saving.is_none()
            && self.is_delegated_or_live_remote_guest()
            && self.only_shared_or_pending_outbox_edits();
        let note_cov_before = if was_delegated_eligible {
            self.capture_record_meta_coverage(&sheet_indices)
        } else {
            Vec::new()
        };
        let mut total = 0usize;
        let mut failed = 0usize;
        let mut reason = String::new();
        let mut note_edit = sheetcore::undo::NoteUndoEdit::default();
        let mut first_focus: Option<(usize, u32, u32)> = None;
        for (si, changes) in by_sheet {
            let mut sheet_changed = false;
            for ((r, c), old_note, new_note, old_thread, new_thread) in changes {
                // 协作按格发送。只提交成功入队的格子，失败的格子保留原值和撤销历史。
                let synced = if let Some(tc) = new_thread.as_ref() {
                    self.broadcast_thread_change(si, r, c, old_thread.as_ref(), Some(tc), old_note.as_ref(), None)
                } else {
                    self.broadcast_note_meta(si, r, c, Some(&new_note))
                };
                if !synced {
                    failed += 1;
                    reason = format!("{} 的批注未能同步到协作成员", cell_name(r, c));
                    continue;
                }
                let sh = self.wb.sheet_mut(si);
                let key = CellRef::new(r, c);
                if old_note.as_ref() != Some(&new_note) {
                    sh.notes.insert(key, new_note.clone());
                    sh.notes_dirty = true;
                    note_edit.notes.push((si, (r, c), old_note, Some(new_note)));
                }
                if let Some(tc) = new_thread {
                    sh.threads.insert(key, tc.clone());
                    sh.threads_dirty = true;
                    note_edit.threads.push((si, (r, c), old_thread, Some(tc)));
                }
                first_focus.get_or_insert((si, r, c));
                sheet_changed = true;
                total += 1;
            }
            if sheet_changed {
                self.wb.sheet_mut(si).bump_display_style_revision();
            }
        }
        self.commit_note_batch(
            "全部替换批注",
            first_focus,
            note_edit,
            failed,
            &note_cov_before,
        );
        self.status = if failed > 0 {
            format!("已替换 {total} 条批注，另有 {failed} 条未修改（{reason}）")
        } else if total > 0 {
            format!("已在 {total} 条批注中完成替换")
        } else {
            format!("未在批注中找到可替换的「{needle}」")
        };
        total
    }

    /// 一键生成「批注汇总」工作表（带超链接回跳、表头样式、自动筛选与首行冻结，可撤销）
    pub(crate) fn export_comments_summary_sheet(&mut self, scope_all_sheets: bool) -> Option<usize> {
        if !self.finish_edit_for_sheet_command() || !self.can_change_sheets() {
            return None;
        }
        let items = self.collect_comment_items(scope_all_sheets);
        if items.is_empty() {
            self.status = if scope_all_sheets {
                "当前工作簿没有任何批注可导出".into()
            } else {
                "当前工作表没有任何批注可导出".into()
            };
            return None;
        }
        let prev_focus = (self.sheet_idx, self.sel.0, self.sel.1);
        let base_name = "批注汇总";
        let mut sheet_name = base_name.to_string();
        let mut suffix = 2usize;
        while self
            .wb
            .sheets
            .iter()
            .any(|s| s.name.eq_ignore_ascii_case(&sheet_name))
        {
            sheet_name = format!("{base_name} ({suffix})");
            suffix += 1;
        }

        let border_thin = sheetcore::style::Border {
            style: 1,
            color: [203, 213, 225],
        };
        let all_borders = [border_thin; 4];
        let mut hdr_st = sheetcore::style::CellStyle::default();
        hdr_st.bold = true;
        hdr_st.fill = Some([30, 58, 138]);
        hdr_st.color = [255, 255, 255];
        hdr_st.halign = 2;
        hdr_st.valign = 2;
        hdr_st.border = all_borders;
        let hdr_sid = self.wb.styles.intern(hdr_st);

        let make_row_style = |zebra: bool, link: bool, wrap: bool, center: bool| {
            let mut st = sheetcore::style::CellStyle::default();
            if zebra {
                st.fill = Some([248, 250, 252]);
            }
            if link {
                st.color = [29, 78, 216];
                st.underline = true;
            }
            st.wrap = wrap;
            st.halign = if center { 2 } else { 1 };
            st.valign = 1;
            st.border = all_borders;
            st
        };
        let body_l = [
            self.wb.styles.intern(make_row_style(false, false, false, false)),
            self.wb.styles.intern(make_row_style(true, false, false, false)),
        ];
        let body_c = [
            self.wb.styles.intern(make_row_style(false, false, false, true)),
            self.wb.styles.intern(make_row_style(true, false, false, true)),
        ];
        let body_link = [
            self.wb.styles.intern(make_row_style(false, true, false, true)),
            self.wb.styles.intern(make_row_style(true, true, false, true)),
        ];
        let body_wrap = [
            self.wb.styles.intern(make_row_style(false, false, true, false)),
            self.wb.styles.intern(make_row_style(true, false, true, false)),
        ];

        let mut sh = Sheet::new_blank(&sheet_name);
        let headers = [
            ("序号", 56.0f32),
            ("工作表", 116.0),
            ("单元格", 76.0),
            ("单元格当前值", 142.0),
            ("类型", 84.0),
            ("状态", 78.0),
            ("作者", 98.0),
            ("回复数", 68.0),
            ("批注 / 讨论内容", 360.0),
        ];
        sh.rows.set(0, 26.0);
        for (ci, (title, width)) in headers.iter().enumerate() {
            let c = ci as u32;
            sh.cols.set(c, *width);
            sh.set(
                0,
                c,
                Cell {
                    value: Value::Text((*title).into()),
                    formula: None,
                },
            );
            sh.set_style(0, c, hdr_sid);
        }

        for (i, item) in items.iter().enumerate() {
            let r = (i + 1) as u32;
            let z = i % 2;
            let kind_str = if item.is_thread { "线程批注" } else { "传统批注" };
            let status_str = if !item.is_thread {
                "-"
            } else if item.resolved {
                "已解决"
            } else {
                "未解决"
            };
            let reply_num = item.reply_count as f64;
            let cells: [(Value, u16); 9] = [
                (Value::Number((i + 1) as f64), body_c[z]),
                (Value::Text(item.sheet_name.clone().into()), body_l[z]),
                (Value::Text(item.cell_addr.clone().into()), body_link[z]),
                (Value::Text(item.cell_value.clone().into()), body_l[z]),
                (Value::Text(kind_str.into()), body_c[z]),
                (Value::Text(status_str.into()), body_c[z]),
                (Value::Text(item.author.clone().into()), body_l[z]),
                (Value::Number(reply_num), body_c[z]),
                (Value::Text(item.text.clone().into()), body_wrap[z]),
            ];
            for (ci, (val, sid)) in cells.into_iter().enumerate() {
                sh.set(r, ci as u32, Cell { value: val, formula: None });
                sh.set_style(r, ci as u32, sid);
            }
            // 点击「单元格」列可直接跳回原批注格
            let loc = format!("{}!{}", quote_sheet_ref(&item.sheet_name), item.cell_addr);
            sh.hyperlinks.insert(
                (r, 2),
                sheetcore::hyperlinks::Hyperlink {
                    target: String::new(),
                    location: loc,
                    tooltip: format!("跳转到 {}!{}", item.sheet_name, item.cell_addr),
                    external: false,
                    span: (0, 0),
                    attributes: Vec::new(),
                },
            );
            let lines = item.text.lines().count().max(1) as f32;
            let wrap_extra = (item.text.chars().count() as f32 / 26.0).ceil();
            let row_h = (lines.max(wrap_extra) * 18.0 + 8.0).clamp(22.0, 140.0);
            sh.rows.set(r, row_h);
        }
        sh.hyperlinks_dirty = true;
        sh.styles_dirty = true;
        sh.layout_dirty = true;
        sh.freeze = Some((1, 0));
        sh.filter = Some(sheetcore::sort_filter::Filter::new(
            0,
            0,
            items.len() as u32,
            8,
        ));
        sh.filter_dirty = true;

        let index = self.wb.sheets.len();
        let was_collab = self.net.is_some();
        let intent = sheetcore::tx::TxIntent::from_sheet_tab(
            sheetcore::tx::SheetTabIntent::Append { sheet: Box::new(sh) },
        );
        if self
            .execute_local_tx(intent, Some("导出批注汇总".into()), prev_focus)
            .is_err()
        {
            if !was_collab {
                self.status = "无法创建批注汇总工作表".into();
            }
            return None;
        }
        if !was_collab {
            self.status = format!(
                "已生成「{sheet_name}」（共 {} 条批注，点击单元格列可回跳）",
                items.len()
            );
        }
        Some(index)
    }

    fn comment_delete_target(&self, cache: &CommentsPanelCache) -> CommentDeleteTarget {
        let mut sheets = Vec::new();
        let mut coords = Vec::with_capacity(cache.filtered_indices.len());
        let mut last = None;
        for &index in &cache.filtered_indices {
            let item = &cache.all_items[index];
            if last != Some(item.sheet_idx) {
                let sh = self.wb.sheet(item.sheet_idx);
                sheets.push((sh.identity, sh.notes.revision(), sh.threads.revision(), sh.merges_revision()));
                last = Some(item.sheet_idx);
            }
            coords.push((item.sheet_idx, item.row, item.col));
        }
        CommentDeleteTarget {
            doc_uid: self.doc_uid,
            active_sheet: self.wb.sheet(self.sheet_idx).identity,
            scope_all: self.comments_panel.scope_all_sheets,
            filter: cache.filter_sig.clone(),
            sheets,
            coords,
        }
    }

    /// 右侧「批注管理」悬浮卡片侧边栏（搜索、按状态/作者筛选、点击跳转、行内快速回复、批量解决/删除、导出汇总表）
    pub(crate) fn draw_comments_panel(&mut self, ctx: &egui::Context) {
        use crate::app_state::{CloseReason, RightSidebarSlot};
        if !self.is_non_ai_sidebar_open(RightSidebarSlot::Comments) {
            return;
        }
        self.comments_panel.ensure_phrases_loaded();
        let scope_all = self.comments_panel.scope_all_sheets;
        let (notes_sig, value_sig): (u64, u64) = {
            use std::hash::{Hash, Hasher};
            let mut values = 0xcbf2_9ce4_8422_2325u64;
            let mut h = 0xcbf2_9ce4_8422_2325u64;
            let mix = |h: &mut u64, v: u64| {
                *h ^= v;
                *h = h.wrapping_mul(0x0000_0100_0000_01b3);
            };
            let range = if scope_all {
                0..self.wb.sheets.len()
            } else {
                self.sheet_idx..(self.sheet_idx + 1).min(self.wb.sheets.len())
            };
            for si in range {
                let sh = &self.wb.sheets[si];
                mix(&mut h, sh.identity);
                mix(&mut h, sh.notes.revision());
                mix(&mut h, sh.threads.revision());
                let mut name = std::collections::hash_map::DefaultHasher::new();
                sh.name.hash(&mut name);
                mix(&mut h, name.finish());
                mix(&mut values, sh.cell_revision());
                mix(&mut values, sh.display_style_revision());
            }
            mix(&mut values, self.doc_gen);
            (h, values)
        };
        let data_sig = (
            self.workspace.wb_epoch,
            self.doc_uid,
            self.sheet_idx,
            scope_all,
            self.wb.sheets.len(),
            notes_sig,
        );
        let was_confirming = self.comments_panel.confirm_batch_delete.requested().is_some();
        let mut cache = std::mem::take(&mut self.comments_panel.cache);
        if !cache.valid || cache.data_sig != data_sig {
            self.comments_panel.confirm_batch_delete.clear();
            self.comments_panel.confirm_delete_one = None;
            let all_items = self.collect_comment_items(scope_all);
            let open_threads = all_items.iter().filter(|i| i.is_thread && !i.resolved).count();
            let resolved_threads = all_items.iter().filter(|i| i.is_thread && i.resolved).count();
            let mut authors: Vec<String> = all_items
                .iter()
                .map(|i| i.author.trim().to_string())
                .filter(|a| !a.is_empty())
                .collect();
            authors.sort();
            authors.dedup();
            let haystacks: Vec<String> = all_items
                .iter()
                .map(|item| {
                    let mut s = String::with_capacity(
                        item.cell_addr.len()
                            + item.sheet_name.len()
                            + item.author.len()
                            + item.text.len()
                            + 8,
                    );
                    s.push_str(&item.cell_addr);
                    s.push('\x1f');
                    s.push_str(&item.sheet_name);
                    s.push('\x1f');
                    s.push_str(&item.author);
                    s.push('\x1f');
                    s.push_str(&item.text);
                    for e in &item.entries {
                        s.push('\x1f');
                        s.push_str(&e.author);
                        s.push('\x1f');
                        s.push_str(&e.text);
                    }
                    s.to_lowercase()
                })
                .collect();
            cache.valid = true;
            #[cfg(test)]
            {
                cache.builds += 1;
            }
            cache.data_sig = data_sig;
            cache.value_sig = value_sig;
            cache.all_items = all_items;
            cache.haystacks = haystacks;
            cache.authors = authors;
            cache.open_threads = open_threads;
            cache.resolved_threads = resolved_threads;
            cache.filter_valid = false;
        } else if cache.value_sig != value_sig {
            if self.refresh_comment_values(&mut cache.all_items) {
                cache.filter_valid = false;
            }
            cache.value_sig = value_sig;
        }
        if !self.comments_panel.author_filter.is_empty()
            && !cache
                .authors
                .iter()
                .any(|a| a == &self.comments_panel.author_filter)
        {
            self.comments_panel.author_filter.clear();
            cache.filter_valid = false;
        }
        let q_trim = self.comments_panel.query.trim();
        let filters_edited = cache.filter_sig.0 != self.comments_panel.status_filter
            || cache.filter_sig.1 != self.comments_panel.author_filter
            || cache.filter_sig.2 != q_trim;
        if filters_edited {
            self.comments_panel.confirm_batch_delete.clear();
            self.comments_panel.confirm_delete_one = None;
        }
        if !cache.filter_valid || filters_edited {
            let status_filter = self.comments_panel.status_filter;
            let author_filter = self.comments_panel.author_filter.as_str();
            let q_low = q_trim.to_lowercase();
            let mut filtered_indices = Vec::new();
            let mut has_unresolved = false;
            for (idx, item) in cache.all_items.iter().enumerate() {
                match status_filter {
                    CommentStatusFilter::All => {}
                    CommentStatusFilter::Open => {
                        if item.is_thread && item.resolved {
                            continue;
                        }
                    }
                    CommentStatusFilter::Resolved => {
                        if !item.is_thread || !item.resolved {
                            continue;
                        }
                    }
                    CommentStatusFilter::Threaded => {
                        if !item.is_thread {
                            continue;
                        }
                    }
                    CommentStatusFilter::Legacy => {
                        if item.is_thread {
                            continue;
                        }
                    }
                }
                if !author_filter.is_empty() && item.author.trim() != author_filter {
                    continue;
                }
                if !q_low.is_empty() && !cache.haystacks[idx].contains(&q_low) {
                    continue;
                }
                if !item.is_thread || !item.resolved {
                    has_unresolved = true;
                }
                filtered_indices.push(idx);
            }
            cache.card_heights = filtered_indices
                .iter()
                .map(|&idx| {
                    let it = &cache.all_items[idx];
                    if it.needs_collapse
                        && !self
                            .comments_panel
                            .expanded_cards
                            .contains(&(it.sheet_idx, it.row, it.col))
                    {
                        it.base_height_collapsed
                    } else {
                        it.base_height_expanded
                    }
                })
                .collect();
            cache.filtered_indices = filtered_indices;
            cache.has_unresolved = has_unresolved;
            cache.filter_sig.0 = status_filter;
            cache.filter_sig.1.clear();
            cache.filter_sig.1.push_str(author_filter);
            cache.filter_sig.2.clear();
            cache.filter_sig.2.push_str(q_trim);
            cache.filter_valid = true;
        }
        let total_count = cache.all_items.len();
        let open_threads = cache.open_threads;
        let resolved_threads = cache.resolved_threads;
        let filtered_len = cache.filtered_indices.len();
        let has_unresolved = cache.has_unresolved;

        enum PanelAction {
            Close,
            Jump(usize, u32, u32),
            Edit(usize, u32, u32),
            TogglePin(usize, u32, u32),
            SetResolved(usize, u32, u32, bool),
            DeleteOne(usize, u32, u32),
            CopyText(String, String),
            SendReply(usize, u32, u32, String),
            NewAtSelection,
            ExportSummary(bool),
            BatchResolve(Vec<(usize, u32, u32)>, bool),
            BatchDelete,
        }

        let mut actions: Vec<PanelAction> = Vec::new();
        let edit_blocked = self.is_edit_blocked();
        if edit_blocked {
            self.comments_panel.confirm_batch_delete.clear();
        }
        let cur_sheet = self.sheet_idx;
        let cur_sel = self.sel;
        let en = crate::i18n::is_en();
        let tr = crate::i18n::pick;
        let pal = crate::theme::palette();
        let count_pill_txt = (total_count > 0).then(|| {
            if en {
                format!("{total_count}")
            } else {
                format!("{total_count} 条")
            }
        });

        let mini_action_btn = |ui: &mut egui::Ui,
                               label: &str,
                               fg: Color32,
                               hover_bg: Color32|
         -> egui::Response {
            let font = egui::FontId::proportional(ui_kit::T_SMALL);
            let galley = ui
                .painter()
                .layout_no_wrap(label.to_owned(), font, Color32::PLACEHOLDER);
            let (rect, resp) = ui.allocate_exact_size(
                Vec2::new(galley.size().x + 10.0, 20.0),
                Sense::click(),
            );
            if resp.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            let hov_t = ui_kit::anim_hover(ui.ctx(), resp.id.with("cmini"), resp.hovered());
            let bg = if resp.is_pointer_button_down_on() {
                pal.pressed
            } else {
                ui_kit::lerp_color(Color32::TRANSPARENT, hover_bg, hov_t)
            };
            if bg != Color32::TRANSPARENT {
                ui.painter().rect_filled(rect, 4.0, bg);
            }
            let tpos = egui::Align2::CENTER_CENTER
                .anchor_size(rect.center(), galley.size())
                .min;
            ui.painter().galley_with_override_text_color(tpos, galley, fg);
            ui_kit::focus_ring(ui, &resp, rect, 4.0);
            ui_kit::a11y_name(&resp, label, true, None);
            resp
        };

        let danger_confirm_btn = |ui: &mut egui::Ui, label: &str| -> egui::Response {
            let font = ui_kit::medium_in(ui.ctx(), ui_kit::T_SMALL);
            let galley = ui
                .painter()
                .layout_no_wrap(label.to_owned(), font, Color32::PLACEHOLDER);
            let (rect, resp) = ui.allocate_exact_size(
                Vec2::new(galley.size().x + 12.0, 20.0),
                Sense::click(),
            );
            if resp.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            let hov_t = ui_kit::anim_hover(ui.ctx(), resp.id.with("cdelc"), resp.hovered());
            let bg = ui_kit::lerp_color(pal.err_fg, pal.err_fg.gamma_multiply(0.86), hov_t);
            ui.painter().rect_filled(rect, 4.0, bg);
            let tpos = egui::Align2::CENTER_CENTER
                .anchor_size(rect.center(), galley.size())
                .min;
            ui.painter()
                .galley_with_override_text_color(tpos, galley, pal.on_err());
            ui_kit::focus_ring(ui, &resp, rect, 4.0);
            ui_kit::a11y_name(&resp, label, true, None);
            resp
        };

        ui_kit::side_panel_card("comments_sidebar_panel", 352.0, 288.0..=480.0)
            .with_header()
            .show(ctx, |ui, _inner_w| {
                let panel_rect = ui.max_rect();
                ui.spacing_mut().item_spacing = Vec2::ZERO;

                let hdr_rect = ui_kit::side_panel_header(
                    ui,
                    Icon::Comment,
                    pal.warn_bg,
                    pal.warn_border(),
                    pal.warn_fg,
                    tr("批注管理", "Comments"),
                    count_pill_txt
                        .as_deref()
                        .map(|txt| (txt, pal.warn_bg, pal.warn_border(), pal.warn_fg)),
                    |ui| {
                        if ui_kit::close_icon_button(ui, tr("关闭批注面板", "Close Comments"))
                            .clicked()
                        {
                            actions.push(PanelAction::Close);
                        }
                        if !edit_blocked
                            && total_count > 0
                            && ui_kit::pill(
                                ui,
                                tr("+ 新建", "+ New"),
                                tr(
                                    "在当前选中格新建/编辑批注 (Shift+F2)",
                                    "Add or edit comment at active cell (Shift+F2)",
                                ),
                            )
                            .clicked()
                        {
                            actions.push(PanelAction::NewAtSelection);
                        }
                        if total_count > 0
                            && ui_kit::pill(
                                ui,
                                tr("导出汇总", "Export"),
                                tr(
                                    "一键生成带超链接的「批注汇总」工作表",
                                    "Generate a Comments Summary sheet with cell hyperlinks",
                                ),
                            )
                            .clicked()
                        {
                            actions.push(PanelAction::ExportSummary(
                                self.comments_panel.scope_all_sheets,
                            ));
                        }
                    },
                );

                let Some(mut body_ui) = ui_kit::side_panel_body(ui, panel_rect, hdr_rect) else {
                    return;
                };
                let body_rect = body_ui.max_rect();
                body_ui.spacing_mut().item_spacing = Vec2::ZERO;

                // A short pane must leave room for at least the first result.
                let empty_scope = total_count == 0 && self.comments_panel.query.is_empty();
                let mut draw_filters = |ui: &mut egui::Ui| egui::Frame::NONE
                    .fill(pal.card_bg)
                    .inner_margin(egui::Margin::symmetric(10, if body_rect.height() < 120.0 { 3 } else { 8 }))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width().max(80.0));
                        ui.spacing_mut().item_spacing.y = 6.0;
                        // 范围切换 + 作者下拉
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            if ui_kit::compact_toggle_button(
                                ui,
                                tr("当前表", "Sheet"),
                                !self.comments_panel.scope_all_sheets,
                            )
                            .clicked()
                            {
                                self.comments_panel.scope_all_sheets = false;
                                self.comments_panel.confirm_batch_delete.clear();
                                self.comments_panel.confirm_delete_one = None;
                            }
                            if ui_kit::compact_toggle_button(
                                ui,
                                tr("全工作簿", "Workbook"),
                                self.comments_panel.scope_all_sheets,
                            )
                            .clicked()
                            {
                                self.comments_panel.scope_all_sheets = true;
                                self.comments_panel.confirm_batch_delete.clear();
                                self.comments_panel.confirm_delete_one = None;
                            }
                            if empty_scope { return; }
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let all_authors = tr("全部作者", "All Authors");
                                    let author_lbl = if self.comments_panel.author_filter.is_empty() {
                                        all_authors
                                    } else {
                                        self.comments_panel.author_filter.as_str()
                                    };
                                    let mut picked_author: Option<String> = None;
                                    ui_kit::combo_box_custom(
                                        ui,
                                        "comments_panel_author",
                                        author_lbl,
                                        116.0,
                                        |ui, close| {
                                            if ui_kit::combo_option_row(
                                                ui,
                                                all_authors,
                                                self.comments_panel.author_filter.is_empty(),
                                                104.0,
                                            )
                                            .clicked()
                                            {
                                                picked_author = Some(String::new());
                                                *close = true;
                                            }
                                            for a in &cache.authors {
                                                let selected =
                                                    self.comments_panel.author_filter == *a;
                                                if ui_kit::combo_option_row(ui, a, selected, 104.0)
                                                    .clicked()
                                                {
                                                    picked_author = Some(a.clone());
                                                    *close = true;
                                                }
                                            }
                                        },
                                    );
                                    if let Some(a) = picked_author {
                                        if self.comments_panel.author_filter != a {
                                            self.comments_panel.author_filter = a;
                                            self.comments_panel.confirm_batch_delete.clear();
                                            self.comments_panel.confirm_delete_one = None;
                                        }
                                    }
                                },
                            );
                        });
                        if empty_scope { return; }
                        // 搜索框
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if !self.comments_panel.query.is_empty()
                                        && ui_kit::compact_button(ui, tr("清空", "Clear"))
                                            .on_hover_text(tr("清空搜索条件", "Clear search"))
                                            .clicked()
                                    {
                                        self.comments_panel.query.clear();
                                        self.comments_panel.confirm_batch_delete.clear();
                                        self.comments_panel.confirm_delete_one = None;
                                    }
                                    let q_resp = ui_kit::compact_text_input(
                                        ui, Some(egui::Id::new("comments_panel_search_query")),
                                        &mut self.comments_panel.query,
                                        tr("搜索批注内容、作者或单元格…", "Search comment text, author, or cell…"),
                                    );
                                    if q_resp.changed() {
                                        self.comments_panel.confirm_batch_delete.clear();
                                        self.comments_panel.confirm_delete_one = None;
                                        ctx.request_repaint();
                                    }
                                },
                            );
                        });

                        // 状态过滤芯片
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
                            for st in [
                                CommentStatusFilter::All,
                                CommentStatusFilter::Open,
                                CommentStatusFilter::Resolved,
                                CommentStatusFilter::Threaded,
                                CommentStatusFilter::Legacy,
                            ] {
                                let active = self.comments_panel.status_filter == st;
                                let mut resp = ui_kit::compact_toggle_button(ui, st.label(), active);
                                if let Some(tip) = st.tooltip() {
                                    resp = resp.on_hover_text(tip);
                                }
                                if resp.clicked() {
                                    self.comments_panel.status_filter = st;
                                    self.comments_panel.confirm_batch_delete.clear();
                                    self.comments_panel.confirm_delete_one = None;
                                }
                            }
                        });

                        // 统计与批量操作条
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new(if en {
                                    format!(
                                        "Showing {}/{} · Open {} · Resolved {}",
                                        filtered_len, total_count, open_threads, resolved_threads
                                    )
                                } else {
                                    format!(
                                        "显示 {}/{} · 未解决 {} · 已解决 {}",
                                        filtered_len, total_count, open_threads, resolved_threads
                                    )
                                })
                                .size(11.0)
                                .color(pal.text_weak),
                            );
                        });

                        if !edit_blocked && filtered_len > 0 {
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                                // 同一帧更换了筛选条件时，两个批量命令都须等待新命中集。
                                if self.comments_panel.scope_all_sheets != scope_all
                                    || self.comments_panel.status_filter != cache.filter_sig.0
                                    || self.comments_panel.author_filter != cache.filter_sig.1
                                    || self.comments_panel.query.trim() != cache.filter_sig.2
                                {
                                    return;
                                }
                                if has_unresolved
                                    && ui_kit::compact_button(ui, tr("批量标已解决", "Resolve All"))
                                    .on_hover_text(tr(
                                        "将当前筛选结果全部标记为已解决（可撤销）",
                                        "Mark all filtered comments as resolved (undoable)",
                                    ))
                                    .clicked()
                                {
                                    let all_coords: Vec<(usize, u32, u32)> = cache
                                        .filtered_indices
                                        .iter()
                                        .map(|&idx| {
                                            let i = &cache.all_items[idx];
                                            (i.sheet_idx, i.row, i.col)
                                        })
                                        .collect();
                                    actions.push(PanelAction::BatchResolve(all_coords, true));
                                }
                                if self.comments_panel.confirm_batch_delete.requested().is_some() {
                                    if danger_confirm_btn(
                                        ui,
                                        &if en {
                                            format!("Confirm Delete ({filtered_len})")
                                        } else {
                                            format!("确认删除 {} 条", filtered_len)
                                        },
                                    )
                                    .clicked() && ctx.output(|o| o.num_completed_passes == 0)
                                    {
                                        actions.push(PanelAction::BatchDelete);
                                    }
                                    if ui_kit::compact_button(ui, tr("取消", "Cancel")).clicked() {
                                        self.comments_panel.confirm_batch_delete.clear();
                                    }
                                } else if mini_action_btn(
                                    ui,
                                    tr("批量删除", "Delete All"),
                                    pal.err_fg,
                                    pal.err_bg,
                                )
                                .on_hover_text(tr(
                                    "删除当前筛选出的全部批注（单步可撤销）",
                                    "Delete all filtered comments (single undo step)",
                                ))
                                .clicked() && !was_confirming
                                {
                                    let target = self.comment_delete_target(&cache);
                                    self.comments_panel.confirm_batch_delete.request(target);
                                    self.comments_panel.confirm_delete_one = None;
                                }
                            });
                        }
                    });
                if body_rect.height() < 230.0 && !empty_scope {
                    egui::ScrollArea::vertical()
                        .id_salt("comments_panel_filters")
                        .auto_shrink([false, true])
                        .min_scrolled_height(28.0)
                        .max_height((body_rect.height() * 0.55).max(28.0))
                        .show(&mut body_ui, &mut draw_filters);
                } else {
                    draw_filters(&mut body_ui);
                }

                let sep_r = body_ui.available_rect_before_wrap();
                body_ui.painter().line_segment(
                    [
                        egui::pos2(sep_r.left(), sep_r.top()),
                        egui::pos2(sep_r.right(), sep_r.top()),
                    ],
                    Stroke::new(1.0_f32, pal.chrome_separator()),
                );
                body_ui.add_space(1.0);

                // 批注卡片滚动列表（超过 60 条自动启用按视口裁剪的虚拟滚动）
                let mut draw_card = |ui: &mut egui::Ui, item: &CommentListItem| -> f32 {
                    let is_selected =
                        item.sheet_idx == cur_sheet && (item.row, item.col) == cur_sel;
                    let sheet_id = self
                        .wb
                        .sheets
                        .get(item.sheet_idx)
                        .map(|s| s.identity)
                        .unwrap_or(0);
                    let pinned = self
                        .doc
                        .comments
                        .pinned_comments
                        .contains(&(sheet_id, CellRef::new(item.row, item.col)));
                    let card_kind = if item.is_thread && item.resolved {
                        CommentCardKind::ThreadedResolved
                    } else if item.is_thread {
                        CommentCardKind::ThreadedOpen
                    } else {
                        CommentCardKind::LegacyNote
                    };
                    let surf = comment_surface_palette(pal, card_kind);
                    let card_bg = if is_selected {
                        surf.header_bg.lerp_to_gamma(surf.body_bg, 0.35)
                    } else {
                        surf.body_bg
                    };
                    let card_border = if is_selected {
                        surf.accent_bar
                    } else {
                        surf.border
                    };

                    let card_resp = egui::Frame::NONE
                        .fill(card_bg)
                        .stroke(Stroke::new(if is_selected { 1.5 } else { 1.0_f32 }, card_border))
                        .corner_radius(crate::tokens::surface::CARD_R)
                        .shadow(ui_kit::card_shadow(
                            pal,
                            crate::tokens::elevation::CARD.0,
                            crate::tokens::elevation::CARD.1,
                        ))
                        .inner_margin(egui::Margin::symmetric(10, 8))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            // 卡片头：右侧优先保留类型/状态徽标，左侧头像 + 坐标跳转 + 截断作者名绝不挤压徽标
                            let row_w = ui.available_width();
                            ui.allocate_ui_with_layout(
                                Vec2::new(row_w, 22.0),
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0;
                                    card_kind.badge(ui, surf, item.is_thread.then_some(item.reply_count));
                                    let left_w = ui.available_width().max(48.0);
                                    ui.allocate_ui_with_layout(
                                        Vec2::new(left_w, 22.0),
                                        egui::Layout::left_to_right(egui::Align::Center),
                                        |ui| {
                                            ui.spacing_mut().item_spacing.x = 6.0;
                                            let avatar_author = if item.author.trim().is_empty() {
                                                "CELLAN"
                                            } else {
                                                item.author.as_str()
                                            };
                                            author_avatar_widget(ui, avatar_author, 20.0, pal);
                                            let loc_lbl = if self.comments_panel.scope_all_sheets {
                                                format!("{}!{}", item.sheet_name, item.cell_addr)
                                            } else {
                                                item.cell_addr.clone()
                                            };
                                            if mini_action_btn(ui, &loc_lbl, surf.header_fg, surf.header_bg)
                                                .on_hover_text(tr("定位到该单元格", "Jump to cell"))
                                                .clicked()
                                            {
                                                actions.push(PanelAction::Jump(
                                                    item.sheet_idx,
                                                    item.row,
                                                    item.col,
                                                ));
                                            }
                                            if !item.author.trim().is_empty() {
                                                let max_author_w = ui.available_width().max(18.0);
                                                let mut ajob = egui::text::LayoutJob::simple_singleline(
                                                    item.author.trim().to_owned(),
                                                    ui_kit::medium_in(ctx, ui_kit::T_SMALL),
                                                    pal.text,
                                                );
                                                ajob.wrap = egui::text::TextWrapping::truncate_at_width(max_author_w);
                                                ui.add(egui::Label::new(ajob));
                                            }
                                        },
                                    );
                                },
                            );

                            if !item.cell_value_snip.is_empty() {
                                ui.label(
                                    egui::RichText::new(if en {
                                        format!("Value: {}", item.cell_value_snip)
                                    } else {
                                        format!("格值: {}", item.cell_value_snip)
                                    })
                                    .size(11.0)
                                    .color(pal.text_weak),
                                );
                            }

                            // 正文（支持选中复制，双击跳转定位；超长批注默认 6 行折叠，展开后支持独立滚动条）
                            let card_key = (item.sheet_idx, item.row, item.col);
                            let long_body = item.needs_collapse;
                            let expanded = !long_body
                                || self.comments_panel.expanded_cards.contains(&card_key);
                            let line_count = item.line_count;
                            let mut render_body = |ui: &mut egui::Ui, txt: &str| {
                                let body_resp = ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(txt).size(12.0).color(pal.text),
                                    )
                                    .selectable(true)
                                    .wrap(),
                                );
                                if body_resp.double_clicked() {
                                    actions.push(PanelAction::Jump(
                                        item.sheet_idx,
                                        item.row,
                                        item.col,
                                    ));
                                }
                            };
                            if !expanded {
                                render_body(ui, &item.collapsed_preview);
                            } else if item.needs_expanded_scroll {
                                ui.scope(|ui| {
                                    let orig_widgets = ui.visuals().widgets.clone();
                                    ui_kit::style_list_scrollbar(ui);
                                    egui::ScrollArea::vertical()
                                        .id_salt((
                                            "comments_panel_card_scroll",
                                            item.sheet_idx,
                                            item.row,
                                            item.col,
                                        ))
                                        .max_height(240.0)
                                        .auto_shrink([false, true])
                                        .scroll_bar_visibility(
                                            egui::scroll_area::ScrollBarVisibility::AlwaysVisible,
                                        )
                                        .show(ui, |ui| {
                                            ui.visuals_mut().widgets = orig_widgets;
                                            render_body(ui, &item.text);
                                        });
                                });
                            } else {
                                render_body(ui, &item.text);
                            }
                            if long_body {
                                let toggle_lbl = if expanded {
                                    if en {
                                        format!("Collapse ({line_count} lines)")
                                    } else {
                                        format!("收起（共 {line_count} 行）")
                                    }
                                } else if en {
                                    format!("Expand ({line_count} lines)")
                                } else {
                                    format!("展开全文（共 {line_count} 行）")
                                };
                                if mini_action_btn(ui, &toggle_lbl, pal.info_fg, pal.info_bg)
                                    .clicked()
                                {
                                    if expanded {
                                        self.comments_panel.expanded_cards.remove(&card_key);
                                    } else {
                                        self.comments_panel.expanded_cards.insert(card_key);
                                    }
                                }
                            }

                            // 底部快捷动作条
                            ui.add_space(4.0);
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
                                if mini_action_btn(ui, tr("复制", "Copy"), pal.text_weak, pal.hover)
                                    .clicked()
                                {
                                    actions.push(PanelAction::CopyText(
                                        item.cell_addr.clone(),
                                        item.text.clone(),
                                    ));
                                }
                                if mini_action_btn(
                                    ui,
                                    if pinned {
                                        tr("取消固定", "Unpin")
                                    } else {
                                        tr("固定", "Pin")
                                    },
                                    if pinned { pal.info_fg } else { pal.text_weak },
                                    if pinned { pal.info_bg } else { pal.hover },
                                )
                                .clicked()
                                {
                                    actions.push(PanelAction::TogglePin(
                                        item.sheet_idx,
                                        item.row,
                                        item.col,
                                    ));
                                }
                                if !edit_blocked {
                                    if mini_action_btn(ui, tr("编辑", "Edit"), pal.text, pal.hover)
                                        .clicked()
                                    {
                                        actions.push(PanelAction::Edit(
                                            item.sheet_idx,
                                            item.row,
                                            item.col,
                                        ));
                                    }
                                    let is_replying = self.replying_to(item.sheet_idx, item.row, item.col);
                                    if mini_action_btn(
                                        ui,
                                        if is_replying {
                                            tr("收起回复", "Hide Reply")
                                        } else {
                                            tr("回复", "Reply")
                                        },
                                        pal.info_fg,
                                        pal.info_bg,
                                    )
                                    .clicked()
                                    {
                                        if is_replying {
                                            self.doc.comments.reply_target = None;
                                            self.doc.comments.reply_draft.clear();
                                        } else {
                                            self.begin_panel_reply(item.sheet_idx, item.row, item.col);
                                        }
                                    }
                                    let next_res = !(item.is_thread && item.resolved);
                                    if mini_action_btn(
                                        ui,
                                        if next_res {
                                            tr("标记解决", "Resolve")
                                        } else {
                                            tr("重开", "Reopen")
                                        },
                                        pal.accent,
                                        pal.accent_tint,
                                    )
                                    .clicked()
                                    {
                                        actions.push(PanelAction::SetResolved(
                                            item.sheet_idx,
                                            item.row,
                                            item.col,
                                            next_res,
                                        ));
                                    }
                                    let is_confirming_del =
                                        self.comments_panel.confirm_delete_one == Some(card_key);
                                    if is_confirming_del {
                                        if danger_confirm_btn(ui, tr("确认删除", "Confirm Delete"))
                                            .clicked()
                                        {
                                            self.comments_panel.confirm_delete_one = None;
                                            actions.push(PanelAction::DeleteOne(
                                                item.sheet_idx,
                                                item.row,
                                                item.col,
                                            ));
                                        }
                                        if mini_action_btn(
                                            ui,
                                            tr("取消", "Cancel"),
                                            pal.text_weak,
                                            pal.hover,
                                        )
                                        .clicked()
                                        {
                                            self.comments_panel.confirm_delete_one = None;
                                        }
                                    } else if mini_action_btn(
                                        ui,
                                        tr("删除", "Delete"),
                                        pal.err_fg,
                                        pal.err_bg,
                                    )
                                    .on_hover_text(tr(
                                        "删除该批注线程（点击后需二次确认）",
                                        "Delete this comment thread (requires confirmation)",
                                    ))
                                    .clicked()
                                    {
                                        self.comments_panel.confirm_delete_one = Some(card_key);
                                        self.comments_panel.confirm_batch_delete.clear();
                                    }
                                }
                            });

                            // 行内快速回复框
                            if !edit_blocked
                                && self.replying_to(item.sheet_idx, item.row, item.col)
                            {
                                ui.add_space(5.0);
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0;
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            let send_clicked =
                                                ui_kit::compact_primary_button(ui, tr("发送", "Send")).clicked();
                                            let reply_edit_id = egui::Id::new((
                                                "comments_panel_reply_draft",
                                                self.doc_uid,
                                                self.wb.sheet(item.sheet_idx).identity,
                                                item.row,
                                                item.col,
                                            ));
                                            let r_resp = ui_kit::compact_text_input(
                                                ui, Some(reply_edit_id), &mut self.doc.comments.reply_draft,
                                                tr("输入回复，Enter 发送…", "Write a reply, press Enter to send…"),
                                            );
                                            let enter_send = ui_kit::text_edit_enter_submitted(ui, &r_resp);
                                            if (send_clicked || enter_send)
                                                && !self.doc.comments.reply_draft.trim().is_empty()
                                            {
                                                let draft = self.doc.comments.reply_draft.clone();
                                                actions.push(PanelAction::SendReply(
                                                    item.sheet_idx,
                                                    item.row,
                                                    item.col,
                                                    draft,
                                                ));
                                            }
                                        },
                                    );
                                });
                            }
                        });
                    let cr = card_resp.response.rect;
                    if cr.height() > 16.0 {
                        let bar = Rect::from_min_max(
                            egui::pos2(cr.left() + 1.0, cr.top() + 8.0),
                            egui::pos2(cr.left() + 3.5, cr.bottom() - 8.0),
                        );
                        ui.painter().rect_filled(bar, 1.5, surf.accent_bar);
                    }
                    cr.height().max(48.0)
                };

                let scroll_h = body_ui.available_height().max(1.0);
                let mut empty_new_clicked = false;
                body_ui.scope(|ui| {
                    let orig_widgets = ui.visuals().widgets.clone();
                    ui_kit::style_list_scrollbar(ui);
                    if filtered_len == 0 {
                        egui::ScrollArea::vertical()
                            .id_salt("comments_sidebar_scroll")
                            .min_scrolled_height(16.0)
                            .max_height(scroll_h)
                            .auto_shrink([false, false])
                            .scroll_bar_visibility(
                                egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded,
                            )
                            .show(ui, |ui| {
                                ui.visuals_mut().widgets = orig_widgets;
                                egui::Frame::NONE
                                    .inner_margin(egui::Margin::symmetric(10, if scroll_h < 60.0 { 1 } else { 8 }))
                                    .show(ui, |ui| {
                                        ui.spacing_mut().item_spacing.y = 8.0;
                                        let empty_cta = (total_count == 0 && !edit_blocked)
                                            .then_some(tr("+ 新建批注", "+ New Comment"));
                                        let empty_detail = if total_count == 0 {
                                            if edit_blocked {
                                                tr(
                                                    "当前只读状态下暂不可新建批注",
                                                    "Comments cannot be added in read-only mode",
                                                )
                                            } else {
                                                tr(
                                                    "按 Shift+F2 或点击下方按钮为当前单元格添加批注",
                                                    "Press Shift+F2 or click below to add a comment",
                                                )
                                            }
                                        } else {
                                            tr(
                                                "尝试清空搜索关键字或切换状态/作者筛选",
                                                "Try clearing the search query or changing filters",
                                            )
                                        };
                                        if ui_kit::state_view_with_action(
                                            ui,
                                            ui_kit::StateKind::Empty,
                                            Icon::Comment,
                                            if total_count == 0 {
                                                tr("暂无批注", "No Comments Yet")
                                            } else {
                                                tr("没有匹配的批注", "No Matching Comments")
                                            },
                                            empty_detail,
                                            empty_cta,
                                        ) {
                                            empty_new_clicked = true;
                                        }
                                    });
                            });
                    } else {
                        egui::ScrollArea::vertical()
                            .id_salt("comments_sidebar_scroll")
                            .min_scrolled_height(16.0)
                            .max_height(scroll_h)
                            .auto_shrink([false, false])
                            .scroll_bar_visibility(
                                egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded,
                            )
                            .show_viewport(ui, |ui, viewport| {
                                ui.visuals_mut().widgets = orig_widgets;
                                egui::Frame::NONE
                                    .inner_margin(egui::Margin::symmetric(10, 8))
                                    .show(ui, |ui| {
                                        let gap = 8.0f32;
                                        ui.spacing_mut().item_spacing.y = gap;
                                        let vis_lo = (viewport.min.y - 160.0).max(0.0);
                                        let vis_hi = viewport.max.y + 160.0;
                                        let mut y = 8.0f32;
                                        let mut first = filtered_len;
                                        for pos in 0..filtered_len {
                                            let h = cache.card_heights[pos];
                                            if y + h >= vis_lo {
                                                first = pos;
                                                break;
                                            }
                                            y += h + gap;
                                        }
                                        let top_space = (y - 8.0).max(0.0);
                                        if top_space > 0.0 {
                                            ui.add_space(top_space);
                                        }
                                        let mut pos = first;
                                        while pos < filtered_len && y <= vis_hi {
                                            let idx = cache.filtered_indices[pos];
                                            let item = &cache.all_items[idx];
                                            let actual_h = ui
                                                .push_id(
                                                    ("comment_card", item.sheet_idx, item.row, item.col),
                                                    |ui| draw_card(ui, item),
                                                )
                                                .inner;
                                            cache.card_heights[pos] = actual_h;
                                            y += actual_h + gap;
                                            pos += 1;
                                        }
                                        if pos < filtered_len {
                                            let rem_h: f32 = cache.card_heights[pos..]
                                                .iter()
                                                .map(|&h| h + gap)
                                                .sum();
                                            if rem_h > 0.0 {
                                                ui.add_space(rem_h);
                                            }
                                        }
                                    });
                            });
                    }
                });
                drop(draw_card);
                if empty_new_clicked {
                    actions.push(PanelAction::NewAtSelection);
                }
            });
        self.comments_panel.cache = cache;

        for act in actions {
            match act {
                PanelAction::Close => {
                    self.close_non_ai_sidebar(RightSidebarSlot::Comments, CloseReason::UserDismiss);
                }
                PanelAction::Jump(si, r, c) => {
                    if self.sel_blocked_on(si, r, c) {
                        self.block_selection();
                    } else if si == self.sheet_idx || self.switch_sheet_view(si) {
                        if self.apply_selection_span((r, c), (r, c), false) {
                            self.doc.view.extra_sel.clear();
                            self.ensure_visible();
                            let sid = self.wb.sheet(self.sheet_idx).identity;
                            let (ar, ac) = self.note_anchor(r, c);
                            self.reveal_comment_display(sid, CellRef::new(ar, ac));
                        }
                    }
                }
                PanelAction::Edit(si, r, c) => {
                    if !self.preflight_comment_write_on(si, &[(r, c)], "编辑批注") {
                        continue;
                    }
                    if self.covered_by_merge(si, r, c, "编辑", "editing") {
                        continue;
                    }
                    if self.sel_blocked_on(si, r, c) {
                        self.block_selection();
                        continue;
                    }
                    let (ar, ac) = self.wb.sheet(si).merge_at(r, c).map_or((r, c), |rect| (rect.0, rect.1));
                    if !self.finish_note_for_target(Some(ctx), si, ar, ac) {
                        continue;
                    }
                    if si == self.sheet_idx || self.switch_sheet_view(si) {
                        if self.apply_selection_span((r, c), (r, c), false) {
                            self.doc.view.extra_sel.clear();
                            self.ensure_visible();
                            self.open_note_editor(Some(ctx));
                        }
                    }
                }
                PanelAction::TogglePin(si, r, c) => {
                    if self.covered_by_merge(si, r, c, "固定显示", "pinning") {
                        continue;
                    }
                    if si != self.sheet_idx {
                        let _ = self.switch_sheet_view(si);
                    }
                    self.toggle_pin_comment(si, r, c);
                }
                PanelAction::SetResolved(si, r, c, res) => {
                    let _ = self.set_comment_resolved(si, r, c, res);
                }
                PanelAction::DeleteOne(si, r, c) => {
                    self.batch_delete_comments(&[(si, r, c)], "删除批注");
                }
                PanelAction::CopyText(addr, txt) => {
                    ctx.copy_text(txt);
                    self.status = format!("已复制 {addr} 的批注");
                }
                PanelAction::SendReply(si, r, c, draft) => {
                    if self.needs_display_name_onboarding() {
                        self.open_name_onboarding(
                            crate::app_state::NameOnboardingAction::ReplyComment {
                                sheet_id: self.wb.sheet(si).identity,
                                doc_uid: self.doc_uid,
                                row: r,
                                col: c,
                                text: draft,
                            },
                        );
                    } else {
                        self.send_panel_reply(self.doc_uid, self.wb.sheet(si).identity, r, c, &draft);
                    }
                }
                PanelAction::NewAtSelection => {
                    self.open_note_editor(Some(ctx));
                }
                PanelAction::ExportSummary(all) => {
                    self.export_comments_summary_sheet(all);
                }
                PanelAction::BatchResolve(coords, res) => {
                    self.batch_set_comments_resolved(&coords, res);
                }
                PanelAction::BatchDelete => {
                    let target = self.comment_delete_target(&self.comments_panel.cache);
                    if self.comments_panel.confirm_batch_delete.take_matching(&target) {
                        self.batch_delete_comments(&target.coords, "批量删除批注");
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod ux_safety_onboarding_tests {
    use super::*;
    use crate::small_dialogs::workspace_info::NameOnboardingChoice;

    #[test]
    fn display_name_onboarding_triggers_once_and_continues_comment_and_share_actions() {
        let _env = crate::test_env::TestEnv::new("ux-safety-name-onboarding");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;

        // Fresh profile without user_name requires onboarding
        assert!(app.app.prefs.user_name.is_empty());
        assert!(!app.app.prefs.name_onboarded);
        assert!(app.needs_display_name_onboarding());

        // 1. Opening comment editor pauses on onboarding modal
        app.sel = (1, 1);
        app.sel_end = (1, 1);
        app.open_note_editor(Some(&ctx));
        assert!(app.dialogs.note.note_edit.is_none(), "引导完成前不得直接弹出批注编辑框");
        assert!(app.dialogs.collab_chart_app.name_onboarding.is_some());

        // 2. Submitting blank name keeps dialog open with validation error
        assert!(!app.resolve_name_onboarding(
            NameOnboardingChoice::SaveAndContinue("   ".into()),
            Some(&ctx),
        ));
        assert!(
            app.dialogs
                .collab_chart_app
                .name_onboarding
                .as_ref()
                .is_some_and(|d| !d.error.is_empty())
        );

        // 3. Saving a real display name persists prefs, closes modal, and resumes opening note editor
        assert!(app.resolve_name_onboarding(
            NameOnboardingChoice::SaveAndContinue("张会计".into()),
            Some(&ctx),
        ));
        assert!(app.dialogs.collab_chart_app.name_onboarding.is_none());
        assert_eq!(app.app.my_name, "张会计");
        assert_eq!(app.app.prefs.user_name, "张会计");
        assert!(app.app.prefs.name_onboarded);
        assert!(!app.needs_display_name_onboarding());
        assert_eq!(
            app.dialogs.note.note_edit.as_ref().map(|(r, c, _)| (*r, *c)),
            Some((1, 1)),
            "保存显示名后应自动继续打开原目标格的批注编辑器"
        );

        // Persisted ui.ini remembers user_name & name_onboarded across restarts
        let reloaded = crate::ui_prefs::UiPrefs::load();
        assert_eq!(reloaded.user_name, "张会计");
        assert!(reloaded.name_onboarded);
        drop(app);
        drop(_env);

        // 4. Fresh profile choosing "暂用默认名" on request_start_host marks onboarded and starts hosting
        {
            let _env2 = crate::test_env::TestEnv::new("ux-safety-name-onboarding-default");
            let mut app2 = SheetApp::new_with_context(&ctx, None);
            app2.workspace.show_start = false;
            app2.workspace.has_open_workbook = true;
            assert!(app2.needs_display_name_onboarding());

            // Cancel leaves onboarded false and does NOT start host
            app2.request_start_host(false);
            assert!(app2.dialogs.collab_chart_app.name_onboarding.is_some());
            assert!(app2.net.is_none());
            assert!(!app2.resolve_name_onboarding(NameOnboardingChoice::Cancel, Some(&ctx)));
            assert!(!app2.app.prefs.name_onboarded);
            assert!(app2.net.is_none());

            // UseDefault marks onboarded true and continues hosting
            app2.request_start_host(false);
            assert!(app2.resolve_name_onboarding(NameOnboardingChoice::UseDefault, Some(&ctx)));
            assert!(app2.app.prefs.name_onboarded);
            assert!(app2.app.prefs.user_name.is_empty());
            assert!(app2.net.as_ref().is_some_and(|n| n.hosting));
            app2.leave_session();
        }

        // 5. Fresh profile on request_join_shared triggers onboarding
        {
            let _env3 = crate::test_env::TestEnv::new("ux-safety-name-onboarding-join");
            let mut app3 = SheetApp::new_with_context(&ctx, None);
            app3.workspace.show_start = false;
            app3.dialogs.collab_chart_app.join_addr = "127.0.0.1:7878".into();
            app3.request_join_shared();
            assert!(matches!(
                app3.dialogs
                    .collab_chart_app
                    .name_onboarding
                    .as_ref()
                    .map(|d| &d.pending),
                Some(crate::app_state::NameOnboardingAction::JoinShared)
            ));
        }
    }

    #[test]
    fn comment_avatar_and_surface_palettes_distinguish_threads_and_notes_across_all_themes() {
        assert_eq!(author_initial("alice"), "A");
        assert_eq!(author_initial("  张会计 "), "张");
        assert_eq!(author_initial("   "), "?");

        for th in theme::AppTheme::ALL {
            let pal = theme::palette_for(th);
            // Deterministic author colors (case- and whitespace-insensitive)
            assert_eq!(
                author_avatar_colors("Alice", pal),
                author_avatar_colors("  alice ", pal),
                "avatar color must be deterministic for {th:?}"
            );
            let legacy = comment_surface_palette(pal, CommentCardKind::LegacyNote);
            let thread_open = comment_surface_palette(pal, CommentCardKind::ThreadedOpen);
            let thread_done = comment_surface_palette(pal, CommentCardKind::ThreadedResolved);
            assert_ne!(
                (legacy.border, legacy.header_fg),
                (thread_open.border, thread_open.header_fg),
                "threaded comment must visually differ from legacy sticky note in {th:?}"
            );
            if th != theme::AppTheme::HighContrast {
                assert_ne!(
                    legacy.header_bg, thread_open.header_bg,
                    "threaded header tint must differ from warm amber note header in {th:?}"
                );
                assert_ne!(
                    thread_open.header_bg, thread_done.header_bg,
                    "resolved thread tint must differ from open thread in {th:?}"
                );
            }
        }
    }

    #[test]
    fn replace_all_comments_preflights_all_sheets_atomically_with_zero_side_effects() {
        let _env = crate::test_env::TestEnv::new("replace-all-comments-atomic-preflight");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.wb.sheets.push(sheetcore::Sheet::new("Sheet2"));
        let key = CellRef::new(0, 0);
        app.wb.sheet_mut(0).notes.insert(
            key,
            Note { r: 0, c: 0, text: "old-s1".into(), author: "张".into() },
        );
        app.wb.sheet_mut(1).notes.insert(
            key,
            Note { r: 0, c: 0, text: "old-s2".into(), author: "李".into() },
        );
        // Protect Sheet2 so cell A1 is locked while Sheet1 remains writable.
        app.wb.sheet_mut(1).protection = Some(sheetcore::protection::SheetProtection::default());
        app.wb.dirty = false;

        app.find.in_comments = true;
        app.find.scope = 1;
        app.find.find = "old".into();
        app.find.replace = "new".into();
        assert_eq!(app.replace_all_comments_with_opts(), 0);
        assert_eq!(
            app.wb.sheet(0).notes.get(&key).map(|n| n.text.as_str()),
            Some("old-s1"),
            "Sheet1 must not be mutated when Sheet2 fails preflight"
        );
        assert_eq!(
            app.wb.sheet(1).notes.get(&key).map(|n| n.text.as_str()),
            Some("old-s2")
        );
        assert_eq!(app.undo.depth(), (0, 0), "no undo entry on atomic rejection");
        assert!(!app.wb.dirty, "workbook must remain clean on atomic rejection");
    }

    #[test]
    fn replace_all_comments_commits_multi_sheet_as_single_atomic_undo_entry() {
        let _env = crate::test_env::TestEnv::new("replace-all-comments-single-undo");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.wb.sheets.push(sheetcore::Sheet::new("Sheet2"));
        let k0 = CellRef::new(0, 0);
        let k1 = CellRef::new(1, 1);
        app.wb.sheet_mut(0).notes.insert(
            k0,
            Note { r: 0, c: 0, text: "alpha-1".into(), author: "张".into() },
        );
        let tc = ThreadedComment {
            r: 1,
            c: 1,
            resolved: false,
            entries: vec![ThreadEntry {
                id: "e1".into(),
                author: "李".into(),
                timestamp: "2026-08-10T09:00:00Z".into(),
                text: "alpha-thread".into(),
            }],
        };
        app.wb.sheet_mut(1).notes.insert(k1, tc.summary_note());
        app.wb.sheet_mut(1).threads.insert(k1, tc);

        app.find.in_comments = true;
        app.find.scope = 1;
        app.find.find = "alpha".into();
        app.find.replace = "beta".into();
        assert_eq!(app.replace_all_comments_with_opts(), 2);
        assert_eq!(app.undo.depth(), (1, 0), "multi-sheet comment replace must push ONE atomic undo entry");
        assert_eq!(app.wb.sheet(0).notes.get(&k0).unwrap().text, "beta-1");
        assert_eq!(app.wb.sheet(1).threads.get(&k1).unwrap().entries[0].text, "beta-thread");

        // Single Undo restores BOTH sheets
        assert!(app.apply_undo(false));
        assert_eq!(app.undo.depth(), (0, 1));
        assert_eq!(app.wb.sheet(0).notes.get(&k0).unwrap().text, "alpha-1");
        assert_eq!(app.wb.sheet(1).threads.get(&k1).unwrap().entries[0].text, "alpha-thread");

        // Single Redo re-applies BOTH sheets
        assert!(app.apply_undo(true));
        assert_eq!(app.undo.depth(), (1, 0));
        assert_eq!(app.wb.sheet(0).notes.get(&k0).unwrap().text, "beta-1");
        assert_eq!(app.wb.sheet(1).threads.get(&k1).unwrap().entries[0].text, "beta-thread");
    }

    #[test]
    fn panel_reply_stays_with_document_and_survives_rejected_submission() {
        let _env = crate::test_env::TestEnv::new("panel-reply-document");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.app.my_name = "Tester".into();
        app.set_comment_cell(0, 0, 0, "Original", None, false).unwrap();
        let uid = app.doc_uid;
        let sid = app.wb.sheet(0).identity;
        app.begin_panel_reply(0, 0, 0);
        app.doc.comments.reply_draft = "reply".into();
        app.open_in_new_tab(std::path::PathBuf::new());
        app.set_comment_cell(0, 0, 0, "Other", None, false).unwrap();
        assert!(app.doc.comments.reply_target.is_none());
        assert!(app.doc.comments.reply_draft.is_empty());
        let depth = app.undo.depth();
        app.send_panel_reply(uid, sid, 0, 0, "reply");
        assert_eq!(app.undo.depth(), depth);
        app.switch_tab(0);
        assert_eq!(app.doc.comments.reply_draft, "reply");
        let mut prot = sheetcore::protection::SheetProtection::default();
        prot.perms.edit_objects = false;
        app.wb.sheet_mut(0).protection = Some(prot);
        app.send_panel_reply(uid, sid, 0, 0, "reply");
        assert_eq!(app.doc.comments.reply_draft, "reply");
        app.wb.sheet_mut(0).protection = None;
        app.send_panel_reply(uid, sid, 0, 0, "reply");
        assert!(app.doc.comments.reply_draft.is_empty());
        assert!(app.doc.comments.reply_target.is_none());
        let key = CellRef::new(0, 0);
        let thread = &app.wb.sheet(0).threads.get(&key).unwrap().entries;
        assert_eq!(thread.last().unwrap().text, "reply");
        app.begin_panel_reply(0, 0, 0);
        app.doc.comments.reply_draft = "old thread".into();
        let mut replacement = app.wb.sheet(0).threads.get(&key).unwrap().clone();
        replacement.entries[0].id = "replacement".into();
        app.wb.sheet_mut(0).threads.insert(key, replacement);
        assert!(!app.replying_to(0, 0, 0));
        app.send_panel_reply(uid, sid, 0, 0, "old thread");
        assert_eq!(app.doc.comments.reply_draft, "old thread");

        app.set_comment_cell(0, 0, 1, "Second", None, false).unwrap();
        app.begin_panel_reply(0, 0, 1);
        app.doc.comments.reply_draft = "for B1".into();
        app.wb.sheet_mut(0).merges.push((0, 0, 0, 1));
        let before = app.undo.depth();
        let root = app.wb.sheet(0).threads.get(&key).cloned();
        app.send_panel_reply(uid, sid, 0, 1, "for B1");
        assert_eq!(app.doc.comments.reply_draft, "for B1");
        assert_eq!(app.undo.depth(), before);
        assert_eq!(app.wb.sheet(0).threads.get(&key), root.as_ref());
    }

    #[test]
    fn h10_edit_objects_blocks_local_comment_thread_and_paste_comment_ops() {
        #[repr(u8)]
        #[derive(Clone, Copy, Debug)]
        enum PasteSpecial {
            AllExceptBorders = 4,
            Comments = 8,
        }
        impl PasteSpecial {
            fn kind(self) -> u8 {
                let code = self as u8;
                let expected = match self {
                    Self::AllExceptBorders => {
                        sheetcore::transfer::TransferOpKind::PasteAllExceptBorders
                    }
                    Self::Comments => sheetcore::transfer::TransferOpKind::PasteComments,
                };
                assert_eq!(
                    sheetcore::transfer::TransferOpKind::from_paste_special_kind(code),
                    Some(expected),
                    "PasteSpecial::{self:?} must resolve to TransferOpKind::{expected:?}"
                );
                code
            }
        }

        let _env = crate::test_env::TestEnv::new("h10-edit-objects-comments");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.app.my_name = "Tester".into();
        let unlocked_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
            locked: false,
            ..Default::default()
        });
        let mut bordered_unlocked = sheetcore::style::CellStyle {
            locked: false,
            ..Default::default()
        };
        bordered_unlocked.border[sheetcore::style::BorderSide::Bottom.idx()] =
            sheetcore::style::Border {
                style: 1,
                color: [10, 20, 30],
            };
        let bordered_unlocked_sid = app.wb.styles.intern(bordered_unlocked);
        let k0 = CellRef::new(0, 0);
        let k1 = CellRef::new(0, 1);
        let k2 = CellRef::new(0, 2);
        let k3 = CellRef::new(0, 3);
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("src".into()), formula: None });
            sh.set(0, 2, Cell { value: Value::Text("plain".into()), formula: None });
            sh.set(0, 3, Cell { value: Value::Text("keep-val".into()), formula: None });
            sh.set_style(0, 0, unlocked_sid);
            sh.set_style(0, 1, unlocked_sid);
            sh.set_style(0, 2, unlocked_sid);
            sh.set_style(0, 3, bordered_unlocked_sid);
            let tc = ThreadedComment {
                r: 0,
                c: 0,
                resolved: false,
                entries: vec![ThreadEntry {
                    id: "e1".into(),
                    author: "Tester".into(),
                    timestamp: "2026-08-10T09:00:00Z".into(),
                    text: "orig-comment".into(),
                }],
            };
            sh.notes.insert(k0, tc.summary_note());
            sh.threads.insert(k0, tc);
            let mut prot = sheetcore::protection::SheetProtection::default();
            prot.perms.edit_objects = false;
            sh.protection = Some(prot);
        }
        app.wb.dirty = false;

        // 1) All local comment/thread mutations on unlocked A1/B1 blocked when EditObjects == false.
        assert!(app.set_comment_cell(0, 0, 1, "new note", None, false).is_err());
        assert!(!app.wb.sheet(0).notes.contains_key(&k1));
        assert!(app.reply_comment_cell(0, 0, 0, "reply", None).is_err());
        assert_eq!(app.wb.sheet(0).threads.get(&k0).unwrap().entries.len(), 1);
        assert!(app.set_comment_resolved(0, 0, 0, true).is_err());
        assert!(!app.wb.sheet(0).threads.get(&k0).unwrap().resolved);
        assert_eq!(app.batch_set_comments_resolved(&[(0, 0, 0)], true), 0);
        assert_eq!(app.batch_delete_comments(&[(0, 0, 0)], "删除批注"), 0);
        assert!(app.replace_comment_text_at(0, 0, 0, "orig", "hacked", false, false).is_err());
        app.find.in_comments = true;
        app.find.find = "orig".into();
        app.find.replace = "hacked".into();
        assert_eq!(app.replace_all_comments_with_opts(), 0);
        app.sel = (0, 0);
        app.sel_end = (0, 0);
        app.delete_comments_in_selection("删除批注");
        assert!(app.wb.sheet(0).notes.contains_key(&k0));
        app.open_note_editor(None);
        assert!(app.dialogs.note.note_edit.is_none());

        // 2) Direct NoteDialogAction dispatch also enforces EditObjects.
        let target = crate::note_editor_dialog::NoteDialogTarget {
            sheet_idx: 0,
            row: 0,
            col: 0,
        };
        crate::note_editor_dialog::apply_note_dialog_actions(
            &mut *app,
            None,
            target,
            vec![crate::note_editor_dialog::NoteDialogAction::DeleteNote],
        );
        assert!(app.wb.sheet(0).notes.contains_key(&k0));
        crate::note_editor_dialog::apply_note_dialog_actions(
            &mut *app,
            None,
            target,
            vec![crate::note_editor_dialog::NoteDialogAction::SendReply {
                text: "orig-comment".into(),
                reply_text: "blocked-reply".into(),
            }],
        );
        assert_eq!(app.wb.sheet(0).threads.get(&k0).unwrap().entries.len(), 1);

        // 3a) PasteSpecial::Comments (mode 8) onto unlocked B1 & bordered D1 blocked when EditObjects == false.
        app.sel = (0, 0);
        app.sel_end = (0, 0);
        app.clip_copy(false, &ctx);
        app.sel = (0, 1);
        app.sel_end = (0, 1);
        app.dialogs.cell_sheet.ps_kind = PasteSpecial::Comments.kind();
        app.paste_special_apply(&ctx);
        assert!(!app.wb.sheet(0).notes.contains_key(&k1));
        assert!(!app.wb.sheet(0).threads.contains_key(&k1));
        assert!(!app.wb.dirty);

        app.sel = (0, 3);
        app.sel_end = (0, 3);
        app.dialogs.cell_sheet.ps_kind = PasteSpecial::Comments.kind();
        app.paste_special_apply(&ctx);
        assert!(!app.wb.sheet(0).notes.contains_key(&k3));
        assert!(!app.wb.sheet(0).threads.contains_key(&k3));
        assert_eq!(app.wb.sheet(0).value(0, 3), Value::Text("keep-val".into()));
        assert_eq!(app.wb.sheet(0).style_of(0, 3), bordered_unlocked_sid);
        assert!(!app.wb.dirty);

        // 3b) Control: PasteSpecial::AllExceptBorders (mode 4) carrying A1's comment is ALSO blocked when EditObjects == false.
        app.sel = (0, 1);
        app.sel_end = (0, 1);
        app.dialogs.cell_sheet.ps_kind = PasteSpecial::AllExceptBorders.kind();
        app.paste_special_apply(&ctx);
        assert!(!app.wb.sheet(0).notes.contains_key(&k1));
        assert!(!app.wb.sheet(0).threads.contains_key(&k1));
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Empty);
        assert!(!app.wb.dirty);

        // 4) Plain value paste without comments (C1 -> B1) STILL succeeds when EditObjects == false.
        app.sel = (0, 2);
        app.sel_end = (0, 2);
        app.clip_copy(false, &ctx);
        app.sel = (0, 1);
        app.sel_end = (0, 1);
        app.clip_paste(false, None);
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Text("plain".into()));
        assert!(!app.wb.sheet(0).notes.contains_key(&k2));

        // 5) Enabling EditObjects == true allows both direct comment edits AND PasteSpecial::Comments
        //    (notes/threads copied, destination value & borders preserved, undo restores cleanly).
        app.wb.sheet_mut(0).protection.as_mut().unwrap().perms.edit_objects = true;
        assert!(app.set_comment_cell(0, 0, 1, "allowed note", None, false).unwrap());
        assert_eq!(app.wb.sheet(0).notes.get(&k1).unwrap().text, "allowed note");

        app.sel = (0, 0);
        app.sel_end = (0, 0);
        app.clip_copy(false, &ctx);
        app.sel = (0, 3);
        app.sel_end = (0, 3);
        let undo_before_paste = app.undo.depth().0;
        app.dialogs.cell_sheet.ps_kind = PasteSpecial::Comments.kind();
        app.paste_special_apply(&ctx);
        assert!(
            app.wb.sheet(0).notes.contains_key(&k3),
            "EditObjects=true 时 PasteSpecial::Comments 必须贴入批注"
        );
        assert_eq!(
            app.wb
                .sheet(0)
                .threads
                .get(&k3)
                .and_then(|t| t.entries.first())
                .map(|e| e.text.as_str()),
            Some("orig-comment"),
            "PasteSpecial::Comments 必须贴入会话批注内容"
        );
        assert_eq!(
            app.wb.sheet(0).value(0, 3),
            Value::Text("keep-val".into()),
            "PasteSpecial::Comments 不得覆盖目标格的值"
        );
        assert_eq!(
            app.wb.sheet(0).style_of(0, 3),
            bordered_unlocked_sid,
            "PasteSpecial::Comments 不得破坏目标格的边框样式"
        );
        assert_eq!(app.undo.depth().0, undo_before_paste + 1);

        assert!(app.apply_undo(false), "PasteSpecial::Comments 必须支持一步撤销");
        assert!(!app.wb.sheet(0).notes.contains_key(&k3), "撤销必须移除贴入的批注");
        assert!(!app.wb.sheet(0).threads.contains_key(&k3), "撤销必须移除贴入的会话");
        assert_eq!(app.wb.sheet(0).value(0, 3), Value::Text("keep-val".into()));
        assert_eq!(app.wb.sheet(0).style_of(0, 3), bordered_unlocked_sid);
    }

    #[test]
    fn batch_delete_requires_the_same_sheet_filter_and_comment_set() {
        use crate::audit_history_tests::{open, save};
        use egui::{Event, Key, Modifiers};

        let env = crate::test_env::TestEnv::new("comments-panel-confirm");
        env.sc("SC_AUTO_SHARE", "0");
        let path = env.path("comments.xlsx");
        let key = CellRef::new(0, 0);
        let owner = CellRef::new(0, 1);
        let mut book = sheetcore::Workbook::new_blank();
        book.sheets.push(Sheet::new("Second"));
        for (i, text) in ["alpha", "beta"].iter().enumerate() {
            let sh = book.sheet_mut(i);
            sh.notes.insert(key, Note { r: 0, c: 0, author: "A".into(), text: (*text).into() });
            sh.notes_dirty = true;
        }
        // 同一合并范围中，A1 只有传统批注，B1 另有独立会话和对应的旧版摘要。
        let thread = ThreadedComment {
            r: 0, c: 1, resolved: false,
            entries: vec![ThreadEntry {
                id: new_ooxml_guid(), author: "B".into(),
                timestamp: "2026-08-10T09:00:00Z".into(), text: "invoice".into(),
            }],
        };
        let sh = book.sheet_mut(1);
        sh.notes.insert(owner, thread.summary_note());
        sh.threads.insert(owner, thread);
        sh.threads_dirty = true;
        sh.merges.push((0, 0, 0, 1));
        sh.merges_dirty = true;
        sheetcore::xlsx::save_atomic(&path, &book).unwrap();
        let mut app = open(&path, "测试");
        app.app.autosave = false;
        app.app.prefs.autorecover = false;
        app.app.prefs.backup_enabled = false;
        app.app.prefs.name_onboarded = true;
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        crate::install_fonts(&ctx);
        let draw = |a: &mut SheetApp, events: Vec<Event>| {
            let modifiers = events.iter().find_map(|e| match e {
                Event::Key { modifiers, .. } => Some(*modifiers),
                _ => None,
            }).unwrap_or_default();
            let mut frame = eframe::Frame::_new_kittest();
            ctx.run(egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1520., 860.))),
                events, modifiers, ..Default::default()
            }, |ctx| eframe::App::update(a, ctx, &mut frame))
        };
        let click = |a: &mut SheetApp, text: &str| {
            for _ in 0..4 { let _ = draw(a, vec![]); }
            let out = draw(a, vec![]);
            let pos = out.platform_output.accesskit_update.unwrap().nodes.iter()
                .find_map(|(_, n)| (n.label() == Some(text)).then(|| n.bounds()).flatten())
                .map(|b| egui::pos2((b.x0 + b.x1) as f32 / 2., (b.y0 + b.y1) as f32 / 2.))
                .unwrap_or_else(|| panic!("找不到批注按钮 {text}"));
            let _ = draw(a, vec![Event::PointerMoved(pos)]);
            for pressed in [true, false] {
                let _ = draw(a, vec![Event::PointerMoved(pos), Event::PointerButton {
                    pos, pressed, button: egui::PointerButton::Primary, modifiers: Modifiers::NONE,
                }]);
            }
        };
        let confirming = |a: &SheetApp| a.comments_panel.confirm_batch_delete.requested().is_some();
        for _ in 0..4 { let _ = draw(&mut app, vec![]); }
        app.open_non_ai_sidebar(crate::app_state::RightSidebarSlot::Comments);
        for _ in 0..16 { let _ = draw(&mut app, vec![]); }
        click(&mut app, "批量删除");
        assert!(confirming(&app));
        for key in [Key::PageDown, Key::PageUp] {
            for pressed in [true, false] {
                let _ = draw(&mut app, vec![Event::Key {
                    key, physical_key: None, pressed, repeat: false,
                    modifiers: Modifiers { ctrl: true, command: true, ..Default::default() },
                }]);
            }
            assert_eq!(app.sheet_idx, usize::from(key == Key::PageDown));
            assert!(!confirming(&app));
        }
        click(&mut app, "全工作簿");
        app.comments_panel.query = "alpha".into();
        click(&mut app, "批量删除");
        assert!(confirming(&app));
        click(&mut app, "清空");
        assert!(app.comments_panel.query.is_empty() && !confirming(&app));
        app.comments_panel.query = "alpha".into();
        click(&mut app, "批量删除");
        assert!(confirming(&app));
        // 更换为等量记录、改回旧条件、原坐标同样命中新内容均须重新确认。
        for query in ["beta", "alpha"] {
            app.comments_panel.query = query.into();
            let _ = draw(&mut app, vec![]);
            assert!(!confirming(&app));
        }
        click(&mut app, "批量删除");
        assert!(confirming(&app));
        app.wb.sheet_mut(0).notes.get_mut(&key).unwrap().text = "alpha 2".into();
        let _ = draw(&mut app, vec![]);
        assert!(!confirming(&app));
        assert_eq!(app.undo.depth(), (0, 0));
        assert_eq!(app.wb.sheet(1).notes[&key].text, "beta");
        click(&mut app, "批量删除");
        click(&mut app, "取消");
        assert!(!confirming(&app));
        assert_eq!(app.wb.sheet(0).notes[&key].text, "alpha 2");
        click(&mut app, "批量删除");
        click(&mut app, "确认删除 1 条");
        assert!(!confirming(&app));
        assert_eq!(app.undo.depth(), (1, 0));
        assert!(app.wb.sheet(0).notes.is_empty());
        assert!(app.apply_undo(false));
        assert_eq!(app.wb.sheet(0).notes[&key].text, "alpha 2");
        assert!(app.apply_undo(true));
        save(&mut app);
        let reopened = sheetcore::xlsx::load(&path).unwrap();
        assert!(reopened.sheet(0).notes.is_empty());
        assert_eq!(reopened.sheet(1).notes[&key].text, "beta");
        let original = reopened.sheet(1).threads[&owner].clone();
        assert_eq!(original.entries[0].text, "invoice");
        assert!(!original.resolved);
        let check_anchor = |sh: &Sheet| {
            assert_eq!(sh.merge_at(0, 1), Some((0, 0, 0, 1)));
            assert_eq!(sh.notes[&key].text, "beta");
            assert!(!sh.threads.contains_key(&key), "A1 不能被升级成会话");
        };
        let check_thread = |sh: &Sheet, resolved: bool| {
            check_anchor(sh);
            let mut expected = original.clone();
            expected.resolved = resolved;
            assert_eq!(sh.threads[&owner], expected);
            assert_eq!(sh.notes[&owner], expected.summary_note());
        };
        let check_filtered = |a: &SheetApp, resolved: bool| {
            let cache = &a.comments_panel.cache;
            assert_eq!(cache.filtered_indices.len(), 1);
            let card = &cache.all_items[cache.filtered_indices[0]];
            assert_eq!((card.sheet_idx, card.row, card.col), (1, 0, 1));
            assert!(card.is_thread);
            assert_eq!(card.resolved, resolved);
        };
        check_thread(reopened.sheet(1), false);
        app.comments_panel.query = "invoice".into();
        let _ = draw(&mut app, vec![]);
        check_filtered(&app, false);
        click(&mut app, "批量标已解决");
        let _ = draw(&mut app, vec![]);
        check_thread(app.wb.sheet(1), true);
        check_filtered(&app, true);
        assert_eq!(app.undo.depth(), (2, 0));
        click(&mut app, "重开");
        let _ = draw(&mut app, vec![]);
        check_thread(app.wb.sheet(1), false);
        check_filtered(&app, false);
        assert_eq!(app.undo.depth(), (3, 0));
        click(&mut app, "批量删除");
        let target = app.comments_panel.confirm_batch_delete.requested().unwrap();
        assert_eq!(target.coords, [(1, 0, 1)]);
        check_thread(app.wb.sheet(1), false);
        click(&mut app, "确认删除 1 条");
        let _ = draw(&mut app, vec![]);
        assert!(!confirming(&app));
        assert!(app.comments_panel.cache.filtered_indices.is_empty());
        assert_eq!(app.undo.depth(), (4, 0));
        let check_deleted = |sh: &Sheet| {
            check_anchor(sh);
            assert!(!sh.notes.contains_key(&owner));
            assert!(!sh.threads.contains_key(&owner));
        };
        check_deleted(app.wb.sheet(1));
        assert!(app.apply_undo(false));
        check_thread(app.wb.sheet(1), false);
        assert!(app.apply_undo(true));
        check_deleted(app.wb.sheet(1));
        save(&mut app);
        let saved = sheetcore::xlsx::load(&path).unwrap();
        assert!(saved.sheet(0).notes.is_empty());
        check_deleted(saved.sheet(1));
    }

    #[test]
    fn editing_cells_does_not_rebuild_the_comment_list() {
        let _env = crate::test_env::TestEnv::new("comments-list-cell-edits");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        let number = |n: f64| sheetcore::Cell { value: sheetcore::Value::Number(n), formula: None };
        for r in 0..30u32 {
            let note = sheetcore::notes::Note { r, c: 0, text: format!("note {r}"), author: "A".into() };
            app.wb.sheet_mut(0).notes.insert(CellRef::new(r, 0), note);
        }
        app.open_non_ai_sidebar(crate::app_state::RightSidebarSlot::Comments);
        let draw = |app: &mut SheetApp| {
            let _ = ctx.run(egui::RawInput::default(), |ctx| app.draw_comments_panel(ctx));
        };
        draw(&mut app);
        assert_eq!(app.comments_panel.cache.builds, 1);
        let empty_height = app.comments_panel.cache.card_heights[4];
        for i in 0..5 {
            app.wb.sheet_mut(0).set(4, 0, number(f64::from(i)));
            app.wb.sheet_mut(0).set(200, 3, number(f64::from(i)));
            app.doc_gen += 1;
            draw(&mut app);
        }
        let cache = &app.comments_panel.cache;
        assert_eq!(cache.builds, 1, "typing in cells must only refresh the values on the cards");
        assert_eq!(cache.all_items[4].cell_value, "4");
        assert!(cache.card_heights[4] > empty_height, "the card now has a line for the value");
        // A changed comment and a renamed sheet are picked up at once.
        app.wb.sheet_mut(0).notes.get_mut(&CellRef::new(4, 0)).unwrap().text = "changed".into();
        app.wb.sheet_mut(0).name = "Renamed".into();
        draw(&mut app);
        assert_eq!(app.comments_panel.cache.builds, 2);
        assert_eq!(app.comments_panel.cache.all_items[4].text, "changed");
        assert_eq!(app.comments_panel.cache.all_items[4].sheet_name, "Renamed");
    }
}
