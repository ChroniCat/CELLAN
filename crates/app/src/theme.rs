//! 应用主题与品牌强调色运行时调色板（浅色 / 护眼 / 深色 / 高对比 / 跟随系统 × 4 套强调色）。
//!
//! 通过全局原子槽存储当前解析后的具体主题与强调色，使 `ui_kit` / 表格渲染 / 对话框在不改动数百处函数签名的前提下
//! 实时读取当前主题配色。

use crate::win_chrome::SystemThemeState;
use eframe::egui::{self, Color32, Stroke};
#[cfg(not(test))]
use std::sync::atomic::{AtomicU8, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum AppTheme {
    #[default]
    Light = 0,
    EyeCare = 1,
    Dark = 2,
    HighContrast = 3,
    System = 4,
}

/// 将操作系统高对比度 / 深色模式状态解析为具体主题（优先级：高对比度 > 深色 > 浅色）。
pub fn resolve_system_theme(sys: SystemThemeState) -> AppTheme {
    if sys.high_contrast {
        AppTheme::HighContrast
    } else if sys.dark_mode {
        AppTheme::Dark
    } else {
        AppTheme::Light
    }
}

#[cfg(test)]
thread_local! {
    static TEST_SYSTEM_THEME: std::cell::Cell<Option<SystemThemeState>> =
        const { std::cell::Cell::new(None) };
}

/// 测试专用：注入当前线程的模拟操作系统主题状态（传 `None` 恢复默认浅色）。
#[cfg(test)]
pub fn set_test_system_theme(state: Option<SystemThemeState>) {
    TEST_SYSTEM_THEME.with(|c| c.set(state));
}

fn current_system_theme_state() -> SystemThemeState {
    #[cfg(not(test))]
    {
        crate::win_chrome::cached_system_theme()
    }
    #[cfg(test)]
    {
        TEST_SYSTEM_THEME.with(|c| c.get()).unwrap_or_default()
    }
}

impl AppTheme {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::EyeCare,
            2 => Self::Dark,
            3 => Self::HighContrast,
            4 => Self::System,
            _ => Self::Light,
        }
    }

    pub fn from_str(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "eyecare" | "eye_care" | "eye-care" | "护眼" => Self::EyeCare,
            "dark" | "深色" => Self::Dark,
            "high_contrast" | "high-contrast" | "hc" | "高对比" => Self::HighContrast,
            "system" | "auto" | "follow_system" | "follow-system" | "跟随系统" => Self::System,
            _ => Self::Light,
        }
    }

    #[allow(dead_code)]
    pub fn key(self) -> &'static str {
        match self {
            Self::Light => "light",
            Self::EyeCare => "eyecare",
            Self::Dark => "dark",
            Self::HighContrast => "high_contrast",
            Self::System => "system",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Light => crate::i18n::pick("浅色", "Light"),
            Self::EyeCare => crate::i18n::pick("护眼豆沙绿", "EyeCare"),
            Self::Dark => crate::i18n::pick("深色夜间", "Dark"),
            Self::HighContrast => crate::i18n::pick("高对比度", "High Contrast"),
            Self::System => crate::i18n::pick("跟随系统", "Follow System"),
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::Light => crate::i18n::pick("浅色", "Light"),
            Self::EyeCare => crate::i18n::pick("护眼", "EyeCare"),
            Self::Dark => crate::i18n::pick("深色", "Dark"),
            Self::HighContrast => crate::i18n::pick("高对比", "High Contrast"),
            Self::System => crate::i18n::pick("跟随系统", "System"),
        }
    }

    /// 供状态栏快捷按钮循环切换下一主题。
    pub fn next(self) -> Self {
        match self {
            Self::Light => Self::EyeCare,
            Self::EyeCare => Self::Dark,
            Self::Dark => Self::HighContrast,
            Self::HighContrast => Self::System,
            Self::System => Self::Light,
        }
    }

    /// 按显式系统状态将 `System` 解析为具体主题；其它主题原样返回。
    pub fn resolve_with(self, sys: SystemThemeState) -> Self {
        match self {
            Self::System => resolve_system_theme(sys),
            concrete => concrete,
        }
    }

    /// 将 `System` 解析为当前生效的具体主题（`Light` / `Dark` / `HighContrast`）。
    pub fn resolve(self) -> Self {
        match self {
            Self::System => resolve_system_theme(current_system_theme_state()),
            concrete => concrete,
        }
    }

    pub fn is_dark(self) -> bool {
        matches!(self.resolve(), Self::Dark | Self::HighContrast)
    }

    /// 全部具体调色板主题（不含动态代理 `System`）。
    pub const ALL: [Self; 4] = [Self::Light, Self::EyeCare, Self::Dark, Self::HighContrast];

    /// 选项界面可供用户选择的全部主题（含 `跟随系统`）。
    pub const CHOICES: [Self; 5] = [
        Self::System,
        Self::Light,
        Self::EyeCare,
        Self::Dark,
        Self::HighContrast,
    ];
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum AppAccent {
    #[default]
    Cobalt = 0,
    Teal = 1,
    Indigo = 2,
    Jade = 3,
}

impl AppAccent {
    pub const ALL: [Self; 4] = [Self::Cobalt, Self::Teal, Self::Indigo, Self::Jade];

    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Teal,
            2 => Self::Indigo,
            3 => Self::Jade,
            _ => Self::Cobalt,
        }
    }

    pub fn from_str(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "teal" | "aurora_teal" | "aurora-teal" | "极光青碧" | "青碧" => Self::Teal,
            "indigo" | "aurora_indigo" | "aurora-indigo" | "电光靛蓝" | "靛蓝" => {
                Self::Indigo
            }
            "jade" | "crisp_jade" | "crisp-jade" | "冷翠玉绿" | "玉绿" | "emerald" | "green" => {
                Self::Jade
            }
            _ => Self::Cobalt,
        }
    }

    #[allow(dead_code)]
    pub fn key(self) -> &'static str {
        match self {
            Self::Cobalt => "cobalt",
            Self::Teal => "teal",
            Self::Indigo => "indigo",
            Self::Jade => "jade",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Cobalt => crate::i18n::pick("极光钴蓝", "Aurora Cobalt"),
            Self::Teal => crate::i18n::pick("极光青碧", "Aurora Teal"),
            Self::Indigo => crate::i18n::pick("电光靛蓝", "Aurora Indigo"),
            Self::Jade => crate::i18n::pick("冷翠玉绿", "Crisp Jade"),
        }
    }

    /// 供设置面板色板圆形样本展示的代表色（独立于高对比覆写，保证 4 档强调色直观可辨）。
    pub fn swatch_color(self, dark: bool) -> Color32 {
        let theme = if dark { AppTheme::Dark } else { AppTheme::Light };
        accent_spec(theme, self).accent
    }
}

#[derive(Clone, Copy, Debug)]
struct AccentSpec {
    accent: Color32,
    accent_hover: Color32,
    accent_tint: Color32,
    header_sel: Color32,
    on_accent: Color32,
    sel_bg: Color32,
    sel_stroke: Color32,
}

fn accent_spec(theme: AppTheme, accent: AppAccent) -> AccentSpec {
    let theme = theme.resolve();
    if theme == AppTheme::HighContrast {
        return AccentSpec {
            accent: Color32::from_rgb(255, 230, 0),
            accent_hover: Color32::from_rgb(255, 245, 90),
            accent_tint: Color32::from_rgb(48, 42, 0),
            header_sel: Color32::from_rgb(60, 54, 0),
            on_accent: Color32::BLACK,
            sel_bg: Color32::from_rgb(0, 90, 180),
            sel_stroke: Color32::WHITE,
        };
    }
    match (theme, accent) {
        (AppTheme::Light | AppTheme::System, AppAccent::Cobalt) => AccentSpec {
            accent: Color32::from_rgb(37, 99, 235),
            accent_hover: Color32::from_rgb(29, 78, 216),
            accent_tint: Color32::from_rgb(239, 246, 255),
            header_sel: Color32::from_rgb(219, 234, 254),
            on_accent: Color32::WHITE,
            sel_bg: Color32::from_rgb(191, 219, 254),
            sel_stroke: Color32::from_rgb(30, 58, 138),
        },
        (AppTheme::Dark, AppAccent::Cobalt) => AccentSpec {
            accent: Color32::from_rgb(96, 165, 250),
            accent_hover: Color32::from_rgb(147, 197, 253),
            accent_tint: Color32::from_rgb(30, 50, 82),
            header_sel: Color32::from_rgb(29, 53, 87),
            on_accent: Color32::from_rgb(12, 20, 36),
            sel_bg: Color32::from_rgb(38, 78, 134),
            sel_stroke: Color32::WHITE,
        },
        (AppTheme::EyeCare, AppAccent::Cobalt) => AccentSpec {
            accent: Color32::from_rgb(35, 89, 204),
            accent_hover: Color32::from_rgb(27, 71, 168),
            accent_tint: Color32::from_rgb(220, 235, 250),
            header_sel: Color32::from_rgb(207, 227, 247),
            on_accent: Color32::WHITE,
            sel_bg: Color32::from_rgb(184, 213, 246),
            sel_stroke: Color32::from_rgb(24, 52, 124),
        },

        (AppTheme::Light | AppTheme::System, AppAccent::Teal) => AccentSpec {
            accent: Color32::from_rgb(15, 118, 110),
            accent_hover: Color32::from_rgb(13, 95, 89),
            accent_tint: Color32::from_rgb(230, 247, 245),
            header_sel: Color32::from_rgb(204, 240, 236),
            on_accent: Color32::WHITE,
            sel_bg: Color32::from_rgb(178, 234, 227),
            sel_stroke: Color32::from_rgb(17, 74, 70),
        },
        (AppTheme::Dark, AppAccent::Teal) => AccentSpec {
            accent: Color32::from_rgb(45, 212, 191),
            accent_hover: Color32::from_rgb(94, 234, 212),
            accent_tint: Color32::from_rgb(19, 59, 56),
            header_sel: Color32::from_rgb(22, 68, 64),
            on_accent: Color32::from_rgb(10, 24, 22),
            sel_bg: Color32::from_rgb(20, 90, 86),
            sel_stroke: Color32::WHITE,
        },
        (AppTheme::EyeCare, AppAccent::Teal) => AccentSpec {
            accent: Color32::from_rgb(14, 112, 104),
            accent_hover: Color32::from_rgb(10, 89, 83),
            accent_tint: Color32::from_rgb(204, 235, 231),
            header_sel: Color32::from_rgb(191, 228, 223),
            on_accent: Color32::WHITE,
            sel_bg: Color32::from_rgb(170, 224, 216),
            sel_stroke: Color32::from_rgb(14, 68, 63),
        },

        (AppTheme::Light | AppTheme::System, AppAccent::Indigo) => AccentSpec {
            accent: Color32::from_rgb(79, 70, 229),
            accent_hover: Color32::from_rgb(67, 56, 202),
            accent_tint: Color32::from_rgb(238, 242, 255),
            header_sel: Color32::from_rgb(224, 231, 255),
            on_accent: Color32::WHITE,
            sel_bg: Color32::from_rgb(199, 210, 254),
            sel_stroke: Color32::from_rgb(49, 46, 129),
        },
        (AppTheme::Dark, AppAccent::Indigo) => AccentSpec {
            accent: Color32::from_rgb(129, 140, 248),
            accent_hover: Color32::from_rgb(165, 180, 252),
            accent_tint: Color32::from_rgb(35, 38, 82),
            header_sel: Color32::from_rgb(41, 45, 97),
            on_accent: Color32::from_rgb(16, 18, 36),
            sel_bg: Color32::from_rgb(56, 58, 138),
            sel_stroke: Color32::WHITE,
        },
        (AppTheme::EyeCare, AppAccent::Indigo) => AccentSpec {
            accent: Color32::from_rgb(67, 56, 202),
            accent_hover: Color32::from_rgb(55, 48, 163),
            accent_tint: Color32::from_rgb(226, 232, 251),
            header_sel: Color32::from_rgb(213, 221, 248),
            on_accent: Color32::WHITE,
            sel_bg: Color32::from_rgb(192, 204, 248),
            sel_stroke: Color32::from_rgb(43, 39, 118),
        },

        (AppTheme::Light | AppTheme::System, AppAccent::Jade) => AccentSpec {
            accent: Color32::from_rgb(4, 120, 87),
            accent_hover: Color32::from_rgb(6, 95, 70),
            accent_tint: Color32::from_rgb(236, 253, 245),
            header_sel: Color32::from_rgb(209, 250, 229),
            on_accent: Color32::WHITE,
            sel_bg: Color32::from_rgb(186, 230, 208),
            sel_stroke: Color32::from_rgb(6, 78, 59),
        },
        (AppTheme::Dark, AppAccent::Jade) => AccentSpec {
            accent: Color32::from_rgb(52, 211, 153),
            accent_hover: Color32::from_rgb(110, 231, 183),
            accent_tint: Color32::from_rgb(19, 57, 42),
            header_sel: Color32::from_rgb(23, 69, 50),
            on_accent: Color32::from_rgb(10, 24, 18),
            sel_bg: Color32::from_rgb(18, 92, 68),
            sel_stroke: Color32::WHITE,
        },
        (AppTheme::EyeCare, AppAccent::Jade) => AccentSpec {
            accent: Color32::from_rgb(4, 120, 87),
            accent_hover: Color32::from_rgb(6, 95, 70),
            accent_tint: Color32::from_rgb(210, 242, 226),
            header_sel: Color32::from_rgb(194, 235, 215),
            on_accent: Color32::WHITE,
            sel_bg: Color32::from_rgb(176, 220, 198),
            sel_stroke: Color32::from_rgb(6, 72, 54),
        },

        (AppTheme::HighContrast, _) => unreachable!(),
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ThemePalette {
    pub theme: AppTheme,
    pub accent_preset: AppAccent,
    pub ribbon_bg: Color32,
    pub page_bg: Color32,
    pub card_bg: Color32,
    pub card_border: Color32,
    pub title_bg: Color32,
    pub status_bg: Color32,
    pub hover: Color32,
    pub hover_on_page: Color32,
    pub pressed: Color32,
    pub accent: Color32,
    pub accent_hover: Color32,
    pub accent_tint: Color32,
    pub text: Color32,
    pub text_weak: Color32,
    pub text_muted: Color32,
    pub grid_bg: Color32,
    pub grid_line: Color32,
    pub header_bg: Color32,
    pub header_sel: Color32,
    pub header_text: Color32,
    pub default_cell_text: Color32,
    pub dialog_bg: Color32,
    pub dialog_scrim: Color32,
    pub warn_bg: Color32,
    pub warn_fg: Color32,
    pub err_bg: Color32,
    pub err_fg: Color32,
    pub info_bg: Color32,
    pub info_fg: Color32,
}

impl ThemePalette {
    /// Subtle separators for application chrome. High contrast keeps the full theme stroke.
    pub fn chrome_separator(self) -> Color32 {
        if self.theme == AppTheme::HighContrast {
            self.card_border
        } else {
            self.page_bg.lerp_to_gamma(self.card_border, 0.6)
        }
    }

    /// Subtle secondary surface inside floating cards/panels (headers, inset containers, idle inputs).
    pub fn surface_subtle(self) -> Color32 {
        match self.theme.resolve() {
            AppTheme::Light | AppTheme::System => Color32::from_rgb(248, 249, 252),
            AppTheme::EyeCare => Color32::from_rgb(230, 241, 231),
            AppTheme::Dark => Color32::from_rgb(29, 34, 42),
            AppTheme::HighContrast => Color32::from_rgb(18, 18, 18),
        }
    }

    /// Win11 Mica-aware translucent title bar surface.
    /// Returns a subtle gamma-premultiplied translucent tint when `mica_active` is enabled on non-HighContrast themes,
    /// and falls back to exact opaque `self.title_bg` otherwise.
    #[allow(dead_code)]
    pub fn title_bg_mica(self, mica_active: bool) -> Color32 {
        let resolved = self.theme.resolve();
        if !mica_active || resolved == AppTheme::HighContrast {
            return self.title_bg;
        }
        let opacity = match resolved {
            AppTheme::Light | AppTheme::System => 0.82,
            AppTheme::EyeCare => 0.85,
            AppTheme::Dark => 0.80,
            AppTheme::HighContrast => 1.0,
        };
        self.title_bg.gamma_multiply(opacity)
    }

    /// Win11 Mica-aware translucent navigation rail surface (Home left rail).
    /// Slightly denser than `title_bg_mica` for crisp sidebar readability, falling back to exact
    /// opaque `self.title_bg` when Mica is inactive or High Contrast is active.
    pub fn rail_bg_mica(self, mica_active: bool) -> Color32 {
        let resolved = self.theme.resolve();
        if !mica_active || resolved == AppTheme::HighContrast {
            return self.title_bg;
        }
        let opacity = match resolved {
            AppTheme::Light | AppTheme::System => 0.87,
            AppTheme::EyeCare => 0.89,
            AppTheme::Dark => 0.85,
            AppTheme::HighContrast => 1.0,
        };
        self.title_bg.gamma_multiply(opacity)
    }

    /// Theme-aware floating card shadow color.
    pub fn shadow_color(self) -> Color32 {
        match self.theme.resolve() {
            AppTheme::Light | AppTheme::System => Color32::from_black_alpha(14),
            AppTheme::EyeCare => Color32::from_rgba_unmultiplied(15, 32, 20, 16),
            AppTheme::Dark => Color32::from_black_alpha(48),
            AppTheme::HighContrast => Color32::TRANSPARENT,
        }
    }

    /// Soft accent outline for active badges, user bubbles, and callout banners.
    pub fn accent_border(self) -> Color32 {
        if self.theme == AppTheme::HighContrast {
            self.accent
        } else {
            self.card_border.lerp_to_gamma(self.accent, 0.45)
        }
    }

    /// Semantic callout border for warning banners/cards.
    pub fn warn_border(self) -> Color32 {
        if self.theme == AppTheme::HighContrast {
            self.warn_fg
        } else {
            self.warn_bg.lerp_to_gamma(self.warn_fg, 0.45)
        }
    }

    /// Semantic callout border for error banners/cards.
    pub fn err_border(self) -> Color32 {
        if self.theme == AppTheme::HighContrast {
            self.err_fg
        } else {
            self.err_bg.lerp_to_gamma(self.err_fg, 0.42)
        }
    }

    /// Semantic callout border for informational badges/banners.
    #[allow(dead_code)]
    pub fn info_border(self) -> Color32 {
        if self.theme == AppTheme::HighContrast {
            self.info_fg
        } else {
            self.info_bg.lerp_to_gamma(self.info_fg, 0.38)
        }
    }

    /// Accessible brand ink harmonized with the active accent preset across all themes.
    pub fn brand_ink(self) -> Color32 {
        match self.theme.resolve() {
            AppTheme::Light | AppTheme::System | AppTheme::EyeCare => self.accent_hover,
            AppTheme::Dark => self.accent,
            AppTheme::HighContrast => self.accent,
        }
    }

    /// True when the active spreadsheet grid canvas (`grid_bg`) is a dark surface.
    /// Returns `false` for Dark + `paper_canvas_in_dark`, Light, and EyeCare.
    #[inline]
    pub fn is_dark_canvas(self) -> bool {
        relative_luminance(self.grid_bg) < 0.2
    }

    /// Palette tuned for UI controls and overlays painted directly onto the worksheet canvas.
    /// Under Dark + `paper_canvas_in_dark`, returns the matching Light accent palette so
    /// selection rings, filter buttons, slicers, formula refs, and alerts remain crisp on white paper.
    #[inline]
    pub fn canvas_ui_palette(self) -> ThemePalette {
        if self.theme.resolve() == AppTheme::Dark && !self.is_dark_canvas() {
            palette_for_accent(AppTheme::Light, self.accent_preset)
        } else {
            self
        }
    }

    /// High-contrast foreground color for text placed on solid `self.accent` fills.
    pub fn on_accent(self) -> Color32 {
        accent_spec(self.theme, self.accent_preset).on_accent
    }

    /// High-contrast foreground color for text placed on solid `self.warn_fg` fills.
    pub fn on_warn(self) -> Color32 {
        if self.theme.is_dark() {
            Color32::from_rgb(24, 20, 10)
        } else {
            Color32::WHITE
        }
    }

    /// High-contrast foreground color for text placed on solid `self.err_fg` fills.
    pub fn on_err(self) -> Color32 {
        if self.theme.is_dark() {
            Color32::from_rgb(24, 16, 16)
        } else {
            Color32::WHITE
        }
    }
}

/// WCAG 2.1 linearized sRGB relative luminance (`0.0..=1.0`).
#[inline]
pub fn relative_luminance(c: Color32) -> f64 {
    let ch = |v: u8| {
        let s = v as f64 / 255.0;
        if s <= 0.03928 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * ch(c.r()) + 0.7152 * ch(c.g()) + 0.0722 * ch(c.b())
}

/// WCAG 2.1 contrast ratio (`1.0..=21.0`) between two sRGB colors.
#[inline]
pub fn contrast_ratio(a: Color32, b: Color32) -> f64 {
    let (la, lb) = (relative_luminance(a), relative_luminance(b));
    (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
}

/// Choose between `dark_ink` and `light_ink` for whichever achieves higher WCAG 2.1 contrast on `bg`.
#[inline]
pub fn best_contrast_ink(bg: Color32, dark_ink: Color32, light_ink: Color32) -> Color32 {
    if contrast_ratio(dark_ink, bg) >= contrast_ratio(light_ink, bg) {
        dark_ink
    } else {
        light_ink
    }
}

#[cfg(not(test))]
static ACTIVE_THEME: AtomicU8 = AtomicU8::new(0);

#[cfg(not(test))]
static ACTIVE_ACCENT: AtomicU8 = AtomicU8::new(0);

#[cfg(test)]
thread_local! {
    static TEST_ACTIVE_THEME: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
    static TEST_ACTIVE_ACCENT: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
}

pub fn current_theme() -> AppTheme {
    #[cfg(not(test))]
    {
        AppTheme::from_u8(ACTIVE_THEME.load(Ordering::Relaxed))
    }
    #[cfg(test)]
    {
        TEST_ACTIVE_THEME.with(|c| AppTheme::from_u8(c.get()))
    }
}

pub fn set_current_theme(theme: AppTheme) {
    let resolved = theme.resolve();
    #[cfg(not(test))]
    {
        ACTIVE_THEME.store(resolved as u8, Ordering::Relaxed);
    }
    #[cfg(test)]
    {
        TEST_ACTIVE_THEME.with(|c| c.set(resolved as u8));
    }
}

pub fn current_accent() -> AppAccent {
    #[cfg(not(test))]
    {
        AppAccent::from_u8(ACTIVE_ACCENT.load(Ordering::Relaxed))
    }
    #[cfg(test)]
    {
        TEST_ACTIVE_ACCENT.with(|c| AppAccent::from_u8(c.get()))
    }
}

pub fn set_current_accent(accent: AppAccent) {
    #[cfg(not(test))]
    {
        ACTIVE_ACCENT.store(accent as u8, Ordering::Relaxed);
    }
    #[cfg(test)]
    {
        TEST_ACTIVE_ACCENT.with(|c| c.set(accent as u8));
    }
}

pub fn palette_for_accent(theme: AppTheme, accent: AppAccent) -> ThemePalette {
    let theme = theme.resolve();
    let acc = accent_spec(theme, accent);
    match theme {
        AppTheme::Light | AppTheme::System => ThemePalette {
            theme: AppTheme::Light,
            accent_preset: accent,
            ribbon_bg: Color32::WHITE,
            page_bg: Color32::from_rgb(243, 245, 248),
            card_bg: Color32::WHITE,
            card_border: Color32::from_rgb(218, 223, 231),
            title_bg: Color32::from_rgb(223, 229, 238),
            status_bg: Color32::from_rgb(245, 247, 250),
            hover: Color32::from_rgb(238, 242, 247),
            hover_on_page: Color32::from_rgb(231, 236, 243),
            pressed: Color32::from_rgb(222, 228, 237),
            accent: acc.accent,
            accent_hover: acc.accent_hover,
            accent_tint: acc.accent_tint,
            text: Color32::from_rgb(26, 31, 39),
            text_weak: Color32::from_rgb(92, 100, 112),
            text_muted: Color32::from_rgb(138, 146, 158),
            grid_bg: Color32::WHITE,
            grid_line: Color32::from_rgb(226, 230, 236),
            header_bg: Color32::from_rgb(247, 248, 251),
            header_sel: acc.header_sel,
            header_text: Color32::from_rgb(76, 84, 96),
            default_cell_text: Color32::from_rgb(22, 26, 33),
            dialog_bg: Color32::WHITE,
            dialog_scrim: Color32::from_black_alpha(40),
            warn_bg: Color32::from_rgb(255, 249, 240),
            warn_fg: Color32::from_rgb(154, 88, 12),
            err_bg: Color32::from_rgb(254, 242, 242),
            err_fg: Color32::from_rgb(185, 28, 28),
            info_bg: Color32::from_rgb(238, 245, 255),
            info_fg: Color32::from_rgb(29, 78, 216),
        },
        AppTheme::EyeCare => ThemePalette {
            theme,
            accent_preset: accent,
            ribbon_bg: Color32::from_rgb(236, 245, 236),
            page_bg: Color32::from_rgb(224, 237, 225),
            card_bg: Color32::from_rgb(239, 247, 239),
            card_border: Color32::from_rgb(189, 212, 192),
            title_bg: Color32::from_rgb(205, 223, 207),
            status_bg: Color32::from_rgb(226, 238, 227),
            hover: Color32::from_rgb(212, 230, 214),
            hover_on_page: Color32::from_rgb(205, 225, 207),
            pressed: Color32::from_rgb(193, 217, 196),
            accent: acc.accent,
            accent_hover: acc.accent_hover,
            accent_tint: acc.accent_tint,
            text: Color32::from_rgb(26, 40, 30),
            text_weak: Color32::from_rgb(72, 94, 78),
            text_muted: Color32::from_rgb(108, 130, 114),
            grid_bg: Color32::from_rgb(238, 248, 238),
            grid_line: Color32::from_rgb(202, 223, 204),
            header_bg: Color32::from_rgb(227, 240, 228),
            header_sel: acc.header_sel,
            header_text: Color32::from_rgb(56, 76, 61),
            default_cell_text: Color32::from_rgb(24, 38, 28),
            dialog_bg: Color32::from_rgb(239, 247, 239),
            dialog_scrim: Color32::from_rgba_unmultiplied(15, 32, 20, 42),
            warn_bg: Color32::from_rgb(252, 244, 216),
            warn_fg: Color32::from_rgb(142, 88, 12),
            err_bg: Color32::from_rgb(252, 234, 234),
            err_fg: Color32::from_rgb(176, 28, 28),
            info_bg: Color32::from_rgb(224, 240, 248),
            info_fg: Color32::from_rgb(24, 82, 152),
        },
        AppTheme::Dark => ThemePalette {
            theme,
            accent_preset: accent,
            ribbon_bg: Color32::from_rgb(30, 35, 43),
            page_bg: Color32::from_rgb(20, 24, 30),
            card_bg: Color32::from_rgb(35, 41, 50),
            card_border: Color32::from_rgb(60, 69, 82),
            title_bg: Color32::from_rgb(17, 20, 26),
            status_bg: Color32::from_rgb(22, 26, 33),
            hover: Color32::from_rgb(46, 52, 64),
            hover_on_page: Color32::from_rgb(39, 44, 55),
            pressed: Color32::from_rgb(56, 63, 78),
            accent: acc.accent,
            accent_hover: acc.accent_hover,
            accent_tint: acc.accent_tint,
            text: Color32::from_rgb(236, 240, 246),
            text_weak: Color32::from_rgb(164, 174, 190),
            text_muted: Color32::from_rgb(118, 128, 144),
            grid_bg: Color32::from_rgb(24, 28, 35),
            grid_line: Color32::from_rgb(43, 50, 61),
            header_bg: Color32::from_rgb(33, 39, 48),
            header_sel: acc.header_sel,
            header_text: Color32::from_rgb(194, 203, 216),
            default_cell_text: Color32::from_rgb(238, 242, 248),
            dialog_bg: Color32::from_rgb(35, 41, 50),
            dialog_scrim: Color32::from_rgba_unmultiplied(0, 0, 0, 128),
            warn_bg: Color32::from_rgb(62, 46, 18),
            warn_fg: Color32::from_rgb(252, 211, 77),
            err_bg: Color32::from_rgb(68, 26, 29),
            err_fg: Color32::from_rgb(252, 165, 165),
            info_bg: Color32::from_rgb(24, 46, 76),
            info_fg: Color32::from_rgb(147, 197, 253),
        },
        AppTheme::HighContrast => ThemePalette {
            theme,
            accent_preset: accent,
            ribbon_bg: Color32::BLACK,
            page_bg: Color32::BLACK,
            card_bg: Color32::from_rgb(12, 12, 12),
            card_border: Color32::from_rgb(240, 240, 240),
            title_bg: Color32::BLACK,
            status_bg: Color32::BLACK,
            hover: Color32::from_rgb(36, 36, 36),
            hover_on_page: Color32::from_rgb(36, 36, 36),
            pressed: Color32::from_rgb(64, 64, 64),
            accent: acc.accent,
            accent_hover: acc.accent_hover,
            accent_tint: acc.accent_tint,
            text: Color32::WHITE,
            text_weak: Color32::from_rgb(225, 225, 225),
            text_muted: Color32::from_rgb(190, 190, 190),
            grid_bg: Color32::BLACK,
            grid_line: Color32::from_rgb(130, 130, 130),
            header_bg: Color32::from_rgb(18, 18, 18),
            header_sel: acc.header_sel,
            header_text: Color32::WHITE,
            default_cell_text: Color32::WHITE,
            dialog_bg: Color32::BLACK,
            dialog_scrim: Color32::from_rgba_unmultiplied(0, 0, 0, 165),
            warn_bg: Color32::from_rgb(46, 36, 0),
            warn_fg: Color32::from_rgb(255, 230, 0),
            err_bg: Color32::from_rgb(64, 0, 0),
            err_fg: Color32::from_rgb(255, 110, 110),
            info_bg: Color32::from_rgb(0, 32, 68),
            info_fg: Color32::from_rgb(120, 215, 255),
        },
    }
}

pub fn palette_for(theme: AppTheme) -> ThemePalette {
    palette_for_accent(theme, current_accent())
}

#[inline]
pub fn palette() -> ThemePalette {
    palette_for_accent(current_theme(), current_accent())
}

/// 将指定主题（若为 `System` 则先解析为具体主题）与强调色同步到 `egui::Context` 的 `Visuals` 与全局运行时调色板。
pub fn apply_app_theme_and_accent(ctx: &egui::Context, theme: AppTheme, accent: AppAccent) {
    let theme = theme.resolve();
    set_current_theme(theme);
    set_current_accent(accent);
    let p = palette_for_accent(theme, accent);
    let acc = accent_spec(theme, accent);
    let egui_theme = if theme.is_dark() {
        egui::Theme::Dark
    } else {
        egui::Theme::Light
    };
    ctx.style_mut_of(egui_theme, |s| {
        let v = &mut s.visuals;
        crate::ui_kit::apply_widget_visuals(v, p);
        match theme {
            AppTheme::Light | AppTheme::System => {
                v.selection.bg_fill = acc.sel_bg;
                v.selection.stroke = Stroke::new(1.0_f32, acc.sel_stroke);
                v.text_cursor.stroke = Stroke::new(1.25_f32, p.text);
                v.hyperlink_color = Color32::from_rgb(5, 99, 193);
            }
            AppTheme::EyeCare => {
                v.selection.bg_fill = acc.sel_bg;
                v.selection.stroke = Stroke::new(1.0_f32, acc.sel_stroke);
                v.text_cursor.stroke = Stroke::new(1.25_f32, p.text);
                v.hyperlink_color = Color32::from_rgb(14, 92, 168);
            }
            AppTheme::Dark => {
                v.selection.bg_fill = acc.sel_bg;
                v.selection.stroke = Stroke::new(1.0_f32, acc.sel_stroke);
                v.text_cursor.stroke = Stroke::new(1.25_f32, Color32::WHITE);
                v.hyperlink_color = Color32::from_rgb(120, 186, 255);
            }
            AppTheme::HighContrast => {
                v.selection.bg_fill = acc.sel_bg;
                v.selection.stroke = Stroke::new(1.5_f32, acc.sel_stroke);
                v.text_cursor.stroke = Stroke::new(1.5_f32, Color32::from_rgb(255, 230, 0));
                v.hyperlink_color = Color32::from_rgb(120, 225, 255);
            }
        }
    });
    ctx.set_theme(if theme.is_dark() {
        egui::ThemePreference::Dark
    } else {
        egui::ThemePreference::Light
    });
}

/// 将指定主题（若为 `System` 则先解析为具体主题）同步到 `egui::Context` 的 `Visuals` 与全局运行时调色板（沿用当前强调色）。
#[allow(dead_code)]
pub fn apply_app_theme(ctx: &egui::Context, theme: AppTheme) {
    apply_app_theme_and_accent(ctx, theme, current_accent());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contrast(a: Color32, b: Color32) -> f64 {
        contrast_ratio(a, b)
    }

    #[test]
    fn all_themes_and_accents_meet_wcag_contrast_and_surface_separation() {
        let ctx = egui::Context::default();
        for accent in AppAccent::ALL {
            for theme in AppTheme::ALL {
                apply_app_theme_and_accent(&ctx, theme, accent);
                assert_eq!(current_theme(), theme);
                assert_eq!(current_accent(), accent);
                let p = palette_for(theme);
                let p_explicit = palette_for_accent(theme, accent);
                assert_eq!(p.accent, p_explicit.accent);
                assert_eq!(p.accent_hover, p_explicit.accent_hover);
                assert_eq!(p.accent_tint, p_explicit.accent_tint);
                assert_eq!(p.header_sel, p_explicit.header_sel);
                assert_eq!(p.on_accent(), p_explicit.on_accent());
                assert!(
                    contrast(p.text, p.card_bg) >= 7.0,
                    "{theme:?}/{accent:?} text/card_bg contrast too low"
                );
                assert!(
                    contrast(p.text, p.dialog_bg) >= 7.0,
                    "{theme:?}/{accent:?} text/dialog_bg contrast too low"
                );
                assert!(
                    contrast(p.text, p.surface_subtle()) >= 7.0,
                    "{theme:?}/{accent:?} text/surface_subtle contrast too low"
                );
                assert!(
                    contrast(p.text_weak, p.card_bg) >= 4.5,
                    "{theme:?}/{accent:?} text_weak/card_bg contrast too low"
                );
                assert!(
                    contrast(p.text, p.title_bg) >= 7.0,
                    "{theme:?}/{accent:?} text/title_bg contrast too low"
                );
                assert!(
                    contrast(p.text_weak, p.title_bg) >= 4.5,
                    "{theme:?}/{accent:?} text_weak/title_bg contrast too low"
                );
                assert!(
                    contrast(p.on_accent(), p.accent) >= 4.5,
                    "{theme:?}/{accent:?} on_accent/accent contrast too low ({:.2})",
                    contrast(p.on_accent(), p.accent)
                );
                assert!(
                    contrast(p.on_accent(), p.accent_hover) >= 4.5,
                    "{theme:?}/{accent:?} on_accent/accent_hover contrast too low ({:.2})",
                    contrast(p.on_accent(), p.accent_hover)
                );
                assert!(
                    contrast(p.accent, p.card_bg) >= 4.5,
                    "{theme:?}/{accent:?} accent/card_bg contrast too low ({:.2})",
                    contrast(p.accent, p.card_bg)
                );
                assert!(
                    contrast(p.text, p.accent_tint) >= 7.0,
                    "{theme:?}/{accent:?} text/accent_tint contrast too low ({:.2})",
                    contrast(p.text, p.accent_tint)
                );
                assert!(
                    contrast(p.text, p.header_sel) >= 7.0,
                    "{theme:?}/{accent:?} text/header_sel contrast too low ({:.2})",
                    contrast(p.text, p.header_sel)
                );
                assert!(
                    contrast(p.on_err(), p.err_fg) >= 4.5,
                    "{theme:?}/{accent:?} on_err/err_fg contrast too low"
                );
                assert!(
                    contrast(p.on_warn(), p.warn_fg) >= 4.5,
                    "{theme:?}/{accent:?} on_warn/warn_fg contrast too low ({:.2})",
                    contrast(p.on_warn(), p.warn_fg)
                );
                assert!(
                    contrast(p.brand_ink(), p.card_bg) >= 4.5,
                    "{theme:?}/{accent:?} brand_ink/card_bg contrast too low"
                );
                assert!(
                    contrast(p.brand_ink(), p.accent_tint) >= 4.5,
                    "{theme:?}/{accent:?} brand_ink/accent_tint contrast too low ({:.2})",
                    contrast(p.brand_ink(), p.accent_tint)
                );
                if theme == AppTheme::Dark {
                    let light = palette_for_accent(AppTheme::Light, accent);
                    let paper = ThemePalette {
                        grid_bg: light.grid_bg,
                        grid_line: light.grid_line,
                        default_cell_text: light.default_cell_text,
                        ..p
                    };
                    assert!(!paper.is_dark_canvas());
                    let cp = paper.canvas_ui_palette();
                    assert!(
                        contrast(cp.accent, cp.grid_bg) >= 4.5,
                        "Dark+Paper/{accent:?} canvas accent/paper contrast too low ({:.2})",
                        contrast(cp.accent, cp.grid_bg)
                    );
                    assert!(
                        contrast(cp.warn_fg, cp.grid_bg) >= 4.5,
                        "Dark+Paper/{accent:?} canvas warn_fg/paper contrast too low ({:.2})",
                        contrast(cp.warn_fg, cp.grid_bg)
                    );
                    assert!(
                        contrast(cp.info_fg, cp.grid_bg) >= 4.5,
                        "Dark+Paper/{accent:?} canvas info_fg/paper contrast too low ({:.2})",
                        contrast(cp.info_fg, cp.grid_bg)
                    );
                    assert!(
                        contrast(cp.err_fg, cp.grid_bg) >= 4.5,
                        "Dark+Paper/{accent:?} canvas err_fg/paper contrast too low ({:.2})",
                        contrast(cp.err_fg, cp.grid_bg)
                    );
                }
                let st = ctx.style();
                assert!(
                    contrast(st.visuals.selection.bg_fill, st.visuals.selection.stroke.color) >= 4.5,
                    "{theme:?}/{accent:?} selection contrast too low ({:.2})",
                    contrast(st.visuals.selection.bg_fill, st.visuals.selection.stroke.color)
                );
            }
        }
        apply_app_theme_and_accent(&ctx, AppTheme::Light, AppAccent::Cobalt);
    }

    #[test]
    fn high_contrast_preserves_fixed_yellow_blue_across_all_accents_and_accent_api_roundtrips() {
        let ctx = egui::Context::default();
        assert_eq!(AppAccent::default(), AppAccent::Cobalt);
        assert_eq!(AppAccent::from_u8(0), AppAccent::Cobalt);
        assert_eq!(AppAccent::from_u8(1), AppAccent::Teal);
        assert_eq!(AppAccent::from_u8(2), AppAccent::Indigo);
        assert_eq!(AppAccent::from_u8(3), AppAccent::Jade);
        assert_eq!(AppAccent::from_u8(99), AppAccent::Cobalt);
        assert_eq!(AppAccent::from_str("cobalt"), AppAccent::Cobalt);
        assert_eq!(AppAccent::from_str("teal"), AppAccent::Teal);
        assert_eq!(AppAccent::from_str("indigo"), AppAccent::Indigo);
        assert_eq!(AppAccent::from_str("jade"), AppAccent::Jade);
        assert_eq!(AppAccent::from_str("电光靛蓝"), AppAccent::Indigo);

        // Verify exact Cobalt default Light & Dark tokens
        let light_cobalt = palette_for_accent(AppTheme::Light, AppAccent::Cobalt);
        assert_eq!(light_cobalt.accent, Color32::from_rgb(37, 99, 235));
        assert_eq!(light_cobalt.accent_hover, Color32::from_rgb(29, 78, 216));
        assert_eq!(light_cobalt.accent_tint, Color32::from_rgb(239, 246, 255));
        assert_eq!(light_cobalt.header_sel, Color32::from_rgb(219, 234, 254));
        let dark_cobalt = palette_for_accent(AppTheme::Dark, AppAccent::Cobalt);
        assert_eq!(dark_cobalt.accent, Color32::from_rgb(96, 165, 250));
        assert_eq!(dark_cobalt.accent_hover, Color32::from_rgb(147, 197, 253));
        assert_eq!(dark_cobalt.accent_tint, Color32::from_rgb(30, 50, 82));
        assert_eq!(dark_cobalt.header_sel, Color32::from_rgb(29, 53, 87));
        assert_eq!(dark_cobalt.on_accent(), Color32::from_rgb(12, 20, 36));

        // HighContrast must stay invariant (yellow accent + blue selection) regardless of accent preset
        for accent in AppAccent::ALL {
            apply_app_theme_and_accent(&ctx, AppTheme::HighContrast, accent);
            let hc = palette_for(AppTheme::HighContrast);
            assert_eq!(hc.accent, Color32::from_rgb(255, 230, 0));
            assert_eq!(hc.accent_hover, Color32::from_rgb(255, 245, 90));
            assert_eq!(hc.accent_tint, Color32::from_rgb(48, 42, 0));
            assert_eq!(hc.header_sel, Color32::from_rgb(60, 54, 0));
            assert_eq!(hc.on_accent(), Color32::BLACK);
            assert_eq!(ctx.style().visuals.selection.bg_fill, Color32::from_rgb(0, 90, 180));
        }

        // apply_app_theme preserves current_accent seamlessly
        set_current_accent(AppAccent::Indigo);
        apply_app_theme(&ctx, AppTheme::Light);
        assert_eq!(current_accent(), AppAccent::Indigo);
        assert_eq!(palette().accent, Color32::from_rgb(79, 70, 229));

        apply_app_theme_and_accent(&ctx, AppTheme::Light, AppAccent::Cobalt);
    }

    #[test]
    fn system_theme_resolution_priority_high_contrast_over_dark_over_light() {
        assert_eq!(
            resolve_system_theme(SystemThemeState {
                high_contrast: false,
                dark_mode: false,
            }),
            AppTheme::Light
        );
        assert_eq!(
            resolve_system_theme(SystemThemeState {
                high_contrast: false,
                dark_mode: true,
            }),
            AppTheme::Dark
        );
        assert_eq!(
            resolve_system_theme(SystemThemeState {
                high_contrast: true,
                dark_mode: false,
            }),
            AppTheme::HighContrast
        );
        assert_eq!(
            resolve_system_theme(SystemThemeState {
                high_contrast: true,
                dark_mode: true,
            }),
            AppTheme::HighContrast
        );

        let hc_and_dark = SystemThemeState {
            high_contrast: true,
            dark_mode: true,
        };
        assert_eq!(AppTheme::System.resolve_with(hc_and_dark), AppTheme::HighContrast);
        assert_eq!(AppTheme::Light.resolve_with(hc_and_dark), AppTheme::Light);
        assert_eq!(AppTheme::EyeCare.resolve_with(hc_and_dark), AppTheme::EyeCare);
        assert_eq!(AppTheme::Dark.resolve_with(hc_and_dark), AppTheme::Dark);
        assert_eq!(
            AppTheme::HighContrast.resolve_with(hc_and_dark),
            AppTheme::HighContrast
        );

        assert_eq!(AppTheme::from_u8(0), AppTheme::Light);
        assert_eq!(AppTheme::from_u8(1), AppTheme::EyeCare);
        assert_eq!(AppTheme::from_u8(2), AppTheme::Dark);
        assert_eq!(AppTheme::from_u8(3), AppTheme::HighContrast);
        assert_eq!(AppTheme::from_u8(4), AppTheme::System);
        assert_eq!(AppTheme::from_u8(99), AppTheme::Light);
        assert_eq!(AppTheme::from_str("system"), AppTheme::System);
        assert_eq!(AppTheme::from_str("跟随系统"), AppTheme::System);
        assert_eq!(AppTheme::System.key(), "system");
        assert_eq!(AppTheme::System.label(), "跟随系统");

        // next() 完整遍历全部 5 档
        let mut cur = AppTheme::Light;
        let mut seen = Vec::new();
        for _ in 0..5 {
            seen.push(cur);
            cur = cur.next();
        }
        assert_eq!(
            seen,
            vec![
                AppTheme::Light,
                AppTheme::EyeCare,
                AppTheme::Dark,
                AppTheme::HighContrast,
                AppTheme::System,
            ]
        );
        assert_eq!(cur, AppTheme::Light);
    }

    #[test]
    fn apply_app_theme_system_resolves_concrete_palette_and_dark_mode() {
        let ctx = egui::Context::default();
        for (state, expected) in [
            (
                SystemThemeState {
                    high_contrast: false,
                    dark_mode: false,
                },
                AppTheme::Light,
            ),
            (
                SystemThemeState {
                    high_contrast: false,
                    dark_mode: true,
                },
                AppTheme::Dark,
            ),
            (
                SystemThemeState {
                    high_contrast: true,
                    dark_mode: true,
                },
                AppTheme::HighContrast,
            ),
        ] {
            set_test_system_theme(Some(state));
            apply_app_theme(&ctx, AppTheme::System);
            assert_eq!(current_theme(), expected);
            assert_eq!(palette().theme, expected);
            assert_eq!(palette_for(AppTheme::System).theme, expected);
            assert_eq!(AppTheme::System.is_dark(), expected.is_dark());
            assert_eq!(ctx.style().visuals.dark_mode, expected.is_dark());
        }
        set_test_system_theme(None);
        apply_app_theme(&ctx, AppTheme::Light);
    }

    #[test]
    fn mica_title_and_rail_surfaces_fallback_opaquely_and_preserve_contrast() {
        for accent in AppAccent::ALL {
            for theme in AppTheme::ALL {
                let p = palette_for_accent(theme, accent);
                // When Mica is inactive, both helpers must return exact opaque `title_bg`.
                assert_eq!(p.title_bg_mica(false), p.title_bg);
                assert_eq!(p.rail_bg_mica(false), p.title_bg);
                assert_eq!(p.title_bg_mica(false).a(), 255);
                assert_eq!(p.rail_bg_mica(false).a(), 255);

                let t_mica = p.title_bg_mica(true);
                let r_mica = p.rail_bg_mica(true);
                if theme == AppTheme::HighContrast {
                    assert_eq!(t_mica, p.title_bg);
                    assert_eq!(r_mica, p.title_bg);
                    assert_eq!(t_mica.a(), 255);
                    assert_eq!(r_mica.a(), 255);
                } else {
                    assert!(
                        t_mica.a() > 0 && t_mica.a() < 255,
                        "{theme:?} title_bg_mica(true) must be translucent, got {t_mica:?}"
                    );
                    assert!(
                        r_mica.a() > 0 && r_mica.a() < 255,
                        "{theme:?} rail_bg_mica(true) must be translucent, got {r_mica:?}"
                    );
                    // Rail tint should be at least as dense as title bar for comfortable reading.
                    assert!(r_mica.a() >= t_mica.a());
                    // Must be valid premultiplied sRGBA so egui never flashes white/black.
                    for c in [t_mica, r_mica] {
                        assert!(c.r() <= c.a() && c.g() <= c.a() && c.b() <= c.a());
                    }
                    // Composited over representative Win11 Mica backdrop preserves WCAG contrast.
                    let backdrop = if theme.is_dark() {
                        Color32::from_rgb(32, 32, 36)
                    } else {
                        Color32::from_rgb(236, 239, 244)
                    };
                    for surface in [backdrop.blend(t_mica), backdrop.blend(r_mica)] {
                        assert!(
                            contrast(p.text, surface) >= 7.0,
                            "{theme:?}/{accent:?} text over Mica surface contrast too low ({:.2})",
                            contrast(p.text, surface)
                        );
                        assert!(
                            contrast(p.text_weak, surface) >= 4.5,
                            "{theme:?}/{accent:?} text_weak over Mica surface contrast too low ({:.2})",
                            contrast(p.text_weak, surface)
                        );
                    }
                }
            }
        }
    }
}
