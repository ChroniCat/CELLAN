//! Windows 原生桌面集成辅助：
//! 1. 查询系统滚轮滚动行数（`SPI_GETWHEELSCROLLLINES`）；
//! 2. 为无边框窗口提供 Win11 最大化按钮贴靠布局（Snap Layouts：`WM_NCHITTEST -> HTMAXBUTTON`）子类化钩子；
//! 3. 多显示器窗口位置合法性校验（防止外接屏拔出后窗口恢复到屏外）；
//! 4. 无边框窗口最小化 `160×28` 客户区防护与息屏/休眠/解锁后的渲染表面自动恢复；
//! 5. 原生 `winspool.drv` 快速枚举本机打印机（替代阻塞主线程的 PowerShell 子进程）；
//! 6. Windows 系统深色模式（`AppsUseLightTheme`）与高对比度（`SPI_GETHIGHCONTRAST`）检测与事件失效缓存。

use eframe::egui;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::sync::atomic::{AtomicI32, AtomicIsize, AtomicU32};

/// Windows 系统主题探测状态（高对比度优先级高于深色模式）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct SystemThemeState {
    pub high_contrast: bool,
    pub dark_mode: bool,
}

const SYSTEM_THEME_REFRESH_INTERVAL_MS: u64 = 2_000;
const SYSTEM_THEME_BIT_DARK: u8 = 0b001;
const SYSTEM_THEME_BIT_HC: u8 = 0b010;
const SYSTEM_THEME_BIT_VALID: u8 = 0b100;

static SYSTEM_THEME_EPOCH: OnceLock<Instant> = OnceLock::new();
static SYSTEM_THEME_LAST_MS: AtomicU64 = AtomicU64::new(0);
static SYSTEM_THEME_BITS: AtomicU8 = AtomicU8::new(0);
static SYSTEM_THEME_DIRTY: AtomicBool = AtomicBool::new(true);

#[inline]
fn decode_system_theme_bits(bits: u8) -> SystemThemeState {
    SystemThemeState {
        dark_mode: (bits & SYSTEM_THEME_BIT_DARK) != 0,
        high_contrast: (bits & SYSTEM_THEME_BIT_HC) != 0,
    }
}

#[inline]
fn encode_system_theme_bits(state: SystemThemeState) -> u8 {
    SYSTEM_THEME_BIT_VALID
        | if state.dark_mode { SYSTEM_THEME_BIT_DARK } else { 0 }
        | if state.high_contrast { SYSTEM_THEME_BIT_HC } else { 0 }
}

/// 标记系统主题缓存失效（例如收到 `WM_SETTINGCHANGE`/`WM_THEMECHANGED` 或窗口重新获得焦点时）。
pub fn invalidate_system_theme_cache() {
    SYSTEM_THEME_DIRTY.store(true, Ordering::Release);
}

#[cfg(windows)]
fn query_windows_high_contrast() -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SystemParametersInfoW, SPI_GETHIGHCONTRAST,
    };
    const HCF_HIGHCONTRASTON: u32 = 0x0000_0001;
    #[repr(C)]
    struct HighContrastW {
        cb_size: u32,
        dw_flags: u32,
        lpsz_default_scheme: *mut u16,
    }
    let mut hc = HighContrastW {
        cb_size: std::mem::size_of::<HighContrastW>() as u32,
        dw_flags: 0,
        lpsz_default_scheme: std::ptr::null_mut(),
    };
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            hc.cb_size,
            (&mut hc as *mut HighContrastW).cast(),
            0,
        )
    };
    ok != 0 && (hc.dw_flags & HCF_HIGHCONTRASTON) != 0
}

#[cfg(windows)]
fn query_windows_dark_mode() -> bool {
    const HKEY_CURRENT_USER: *mut core::ffi::c_void =
        (-2147483647i32 as isize) as *mut core::ffi::c_void;
    const RRF_RT_REG_DWORD: u32 = 0x0000_0010;
    const ERROR_SUCCESS: i32 = 0;

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegGetValueW(
            hkey: *mut core::ffi::c_void,
            lp_sub_key: *const u16,
            lp_value: *const u16,
            dw_flags: u32,
            pdw_type: *mut u32,
            pv_data: *mut core::ffi::c_void,
            pcb_data: *mut u32,
        ) -> i32;
    }

    static SUBKEY: OnceLock<Vec<u16>> = OnceLock::new();
    static VALUE: OnceLock<Vec<u16>> = OnceLock::new();
    let subkey = SUBKEY.get_or_init(|| {
        "Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize\0"
            .encode_utf16()
            .collect()
    });
    let value = VALUE.get_or_init(|| "AppsUseLightTheme\0".encode_utf16().collect());

    let mut apps_use_light: u32 = 1;
    let mut cb_data: u32 = std::mem::size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            (&mut apps_use_light as *mut u32).cast(),
            &mut cb_data,
        )
    };
    status == ERROR_SUCCESS && apps_use_light == 0
}

/// 直接向操作系统查询当前高对比度与深色模式状态（不做节流缓存）。
pub fn query_system_theme_raw() -> SystemThemeState {
    #[cfg(windows)]
    {
        SystemThemeState {
            high_contrast: query_windows_high_contrast(),
            dark_mode: query_windows_dark_mode(),
        }
    }
    #[cfg(not(windows))]
    {
        SystemThemeState::default()
    }
}

#[inline]
pub(crate) fn should_refresh_system_theme(
    initialized: bool,
    dirty: bool,
    now_ms: u64,
    last_ms: u64,
    interval_ms: u64,
) -> bool {
    !initialized || dirty || now_ms.saturating_sub(last_ms) >= interval_ms
}

/// 带 2 秒无锁缓存与事件失效的系统主题查询，避免 60fps 每帧访问注册表或 Win32 API。
pub fn cached_system_theme() -> SystemThemeState {
    let epoch = *SYSTEM_THEME_EPOCH.get_or_init(Instant::now);
    let now_ms = Instant::now().saturating_duration_since(epoch).as_millis() as u64;
    let bits = SYSTEM_THEME_BITS.load(Ordering::Acquire);
    let initialized = (bits & SYSTEM_THEME_BIT_VALID) != 0;
    let dirty = SYSTEM_THEME_DIRTY.load(Ordering::Acquire);
    let last_ms = SYSTEM_THEME_LAST_MS.load(Ordering::Acquire);
    if !should_refresh_system_theme(
        initialized,
        dirty,
        now_ms,
        last_ms,
        SYSTEM_THEME_REFRESH_INTERVAL_MS,
    ) {
        return decode_system_theme_bits(bits);
    }
    SYSTEM_THEME_DIRTY.store(false, Ordering::Release);
    let state = query_system_theme_raw();
    SYSTEM_THEME_BITS.store(encode_system_theme_bits(state), Ordering::Release);
    SYSTEM_THEME_LAST_MS.store(now_ms, Ordering::Release);
    state
}

/// Windows 滚轮系统设置：`u32::MAX`（`WHEEL_PAGESCROLL`）表示一次滚一屏；否则表示滚动行数（默认 3）。
pub fn system_wheel_scroll_lines() -> u32 {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            SystemParametersInfoW, SPI_GETWHEELSCROLLLINES,
        };
        let mut lines: u32 = 3;
        let ok = unsafe {
            SystemParametersInfoW(
                SPI_GETWHEELSCROLLLINES,
                0,
                (&mut lines as *mut u32).cast(),
                0,
            )
        };
        if ok != 0 {
            return lines;
        }
    }
    3
}

/// 返回当前主显示器的 DPI 缩放倍数（1.0 = 96 DPI，1.5 = 144 DPI，2.0 = 192 DPI）。
#[cfg(windows)]
pub fn primary_dpi_scale() -> f32 {
    #[link(name = "gdi32")]
    unsafe extern "system" {
        fn GetDeviceCaps(hdc: *mut core::ffi::c_void, index: i32) -> i32;
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetDC(hwnd: *mut core::ffi::c_void) -> *mut core::ffi::c_void;
        fn ReleaseDC(hwnd: *mut core::ffi::c_void, hdc: *mut core::ffi::c_void) -> i32;
    }
    const LOGPIXELSX: i32 = 88;
    unsafe {
        let hdc = GetDC(std::ptr::null_mut());
        if hdc.is_null() {
            return 1.0;
        }
        let dpi = GetDeviceCaps(hdc, LOGPIXELSX);
        ReleaseDC(std::ptr::null_mut(), hdc);
        if dpi >= 48 && dpi <= 960 {
            dpi as f32 / 96.0
        } else {
            1.0
        }
    }
}

/// 校验恢复的窗口外框逻辑坐标是否落在当前可用显示器工作区内（与物理像素做 DPI 换算，
/// 避免高 DPI 笔记本拔掉外接屏后按物理边界误放行导致窗口开到屏幕外）。
pub fn validate_window_position(x: f32, y: f32, w: f32, h: f32) -> Option<(f32, f32)> {
    if !x.is_finite() || !y.is_finite() || !w.is_finite() || !h.is_finite() || w < 200.0 || h < 200.0 {
        return None;
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::RECT;
        use windows_sys::Win32::Graphics::Gdi::{
            GetMonitorInfoW, MonitorFromRect, MONITORINFO, MONITOR_DEFAULTTONEAREST,
        };
        let scale = primary_dpi_scale().max(0.5);
        let px = (x * scale).round() as i32;
        let py = (y * scale).round() as i32;
        let pw = (w * scale).round() as i32;
        let ph = (h * scale).round() as i32;
        let rect = RECT {
            left: px,
            top: py,
            right: px.saturating_add(pw),
            bottom: py.saturating_add(ph),
        };
        let mon = unsafe { MonitorFromRect(&rect, MONITOR_DEFAULTTONEAREST) };
        if !mon.is_null() {
            let mut info: MONITORINFO = unsafe { std::mem::zeroed() };
            info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
            if unsafe { GetMonitorInfoW(mon, &mut info) } != 0 {
                let wa = info.rcWork;
                let margin_x = (120.0 * scale).round() as i32;
                let margin_y = (80.0 * scale).round() as i32;
                let min_x = wa.left.saturating_sub(pw / 2);
                let max_x = wa.right.saturating_sub(margin_x).max(wa.left);
                let max_y = wa.bottom.saturating_sub(margin_y).max(wa.top);
                // 若原窗口与最近显示器工作区完全不相交（例如外接副屏已拔出），则整窗拉回工作区内。
                let intersects = rect.right > wa.left + margin_x
                    && rect.left < wa.right - margin_x
                    && rect.bottom > wa.top + margin_y
                    && rect.top < wa.bottom - margin_y;
                let (cx, cy) = if intersects {
                    (px.clamp(min_x, max_x), py.clamp(wa.top, max_y))
                } else {
                    let fit_x = wa.right.saturating_sub(pw).max(wa.left);
                    let fit_y = wa.bottom.saturating_sub(ph).max(wa.top);
                    (px.clamp(wa.left, fit_x), py.clamp(wa.top, fit_y))
                };
                return Some((cx as f32 / scale, cy as f32 / scale));
            }
        }
    }
    Some((x.max(0.0), y.max(0.0)))
}

// -----------------------------------------------------------------------------
// Win11 Snap Layouts (`WM_NCHITTEST` -> `HTMAXBUTTON`)
// -----------------------------------------------------------------------------

#[cfg(windows)]
static ORIG_WNDPROC: AtomicIsize = AtomicIsize::new(0);
#[cfg(windows)]
static SUBCLASSED_HWND: AtomicIsize = AtomicIsize::new(0);
#[cfg(windows)]
static MAX_BTN_L: AtomicI32 = AtomicI32::new(-1);
#[cfg(windows)]
static MAX_BTN_T: AtomicI32 = AtomicI32::new(-1);
#[cfg(windows)]
static MAX_BTN_R: AtomicI32 = AtomicI32::new(-1);
#[cfg(windows)]
static MAX_BTN_B: AtomicI32 = AtomicI32::new(-1);
#[cfg(windows)]
static MAX_BTN_PRESSED: AtomicBool = AtomicBool::new(false);
#[cfg(windows)]
static MAX_BTN_CLICK_PENDING: AtomicBool = AtomicBool::new(false);
#[cfg(windows)]
static MAX_BTN_HOVERED: AtomicBool = AtomicBool::new(false);
#[cfg(windows)]
static RESIZE_EDGE_PX: AtomicI32 = AtomicI32::new(5);
#[cfg(windows)]
static WINDOW_FOCUSED: AtomicBool = AtomicBool::new(true);
#[cfg(windows)]
static FRAME_THEME_CONFIGURED: AtomicBool = AtomicBool::new(false);
#[cfg(windows)]
static FRAME_ACTIVE_BORDER_COLORREF: AtomicU32 = AtomicU32::new(0);
#[cfg(windows)]
static FRAME_INACTIVE_BORDER_COLORREF: AtomicU32 = AtomicU32::new(0);
#[cfg(windows)]
static MICA_ACTIVE: AtomicBool = AtomicBool::new(false);
#[cfg(windows)]
static DWM_FRAME_EXTENDED: AtomicBool = AtomicBool::new(false);
static VIEWPORT_TRANSPARENT: AtomicBool = AtomicBool::new(false);

#[cfg(test)]
thread_local! {
    static TEST_MICA_ACTIVE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    static TEST_VIEWPORT_TRANSPARENT: std::cell::Cell<Option<bool>> =
        const { std::cell::Cell::new(None) };
    static TEST_MICA_SUPPORTED: std::cell::Cell<Option<bool>> =
        const { std::cell::Cell::new(None) };
    static TEST_WINDOW_FOCUSED: std::cell::Cell<Option<bool>> =
        const { std::cell::Cell::new(None) };
}

/// 测试专用：在当前线程覆盖 `is_window_focused()` 返回值（传 `None` 恢复真实运行时状态）。
#[cfg(test)]
pub(crate) fn set_test_window_focused(focused: Option<bool>) {
    TEST_WINDOW_FOCUSED.with(|c| c.set(focused));
}

/// 测试专用：在当前线程覆盖 `is_mica_active()` 返回值（传 `None` 恢复真实运行时状态）。
#[cfg(test)]
pub(crate) fn set_test_mica_active(active: Option<bool>) {
    TEST_MICA_ACTIVE.with(|c| c.set(active));
}

/// 测试专用：在当前线程覆盖 `is_viewport_transparent()` 返回值（传 `None` 恢复真实运行时状态）。
#[cfg(test)]
pub(crate) fn set_test_viewport_transparent(transparent: Option<bool>) {
    TEST_VIEWPORT_TRANSPARENT.with(|c| c.set(transparent));
}

/// 测试专用：在当前线程覆盖 `supports_win11_mica()` 返回值（传 `None` 恢复真实运行时探测）。
#[cfg(test)]
pub(crate) fn set_test_mica_supported(supported: Option<bool>) {
    TEST_MICA_SUPPORTED.with(|c| c.set(supported));
}

/// 记录当前进程主窗口视口是否实际以透明交换链创建（Mica 半透明合成必需前提）。
pub fn set_viewport_transparent(transparent: bool) {
    VIEWPORT_TRANSPARENT.store(transparent, Ordering::Release);
}

/// 返回主窗口视口是否以透明交换链创建。
pub fn is_viewport_transparent() -> bool {
    #[cfg(test)]
    if let Some(overridden) = TEST_VIEWPORT_TRANSPARENT.with(|c| c.get()) {
        return overridden;
    }
    VIEWPORT_TRANSPARENT.load(Ordering::Acquire)
}

/// 纯函数判定：启动创建主窗口时是否应启用透明视口（供 Win11 Mica 材质合成使用）。
#[inline]
pub fn should_enable_transparent_viewport(
    mica_pref: bool,
    high_contrast: bool,
    mica_supported: bool,
) -> bool {
    mica_pref && !high_contrast && mica_supported
}

// -----------------------------------------------------------------------------
// Native Windows Excel-style white thick cross cell selection cursor (HCURSOR)
// -----------------------------------------------------------------------------

#[cfg(windows)]
static CELL_CURSOR_ACTIVE: AtomicBool = AtomicBool::new(false);
#[cfg(windows)]
static CELL_CURSOR_SCALE_PCT: AtomicU32 = AtomicU32::new(100);
#[cfg(windows)]
const WM_APP_SYNC_CELL_CURSOR: u32 = windows_sys::Win32::UI::WindowsAndMessaging::WM_APP + 0x41;

// -----------------------------------------------------------------------------
// Borderless minimize guard & sleep/display-wake surface recovery
// -----------------------------------------------------------------------------

#[cfg(windows)]
const WM_APP_SYNC_SURFACE: u32 = windows_sys::Win32::UI::WindowsAndMessaging::WM_APP + 0x42;
#[cfg(windows)]
static LAST_DELIVERED_CLIENT_SIZE: AtomicU64 = AtomicU64::new(0);
#[cfg(windows)]
static WM_SIZE_DELIVERED_GEN: AtomicU64 = AtomicU64::new(0);
#[cfg(windows)]
static WINDOW_WAS_MINIMIZED: AtomicBool = AtomicBool::new(false);
#[cfg(windows)]
static SURFACE_SYNC_POSTED: AtomicBool = AtomicBool::new(false);
#[cfg(windows)]
static SURFACE_SYNC_REFRESH_FRAME: AtomicBool = AtomicBool::new(false);
#[cfg(windows)]
static SURFACE_RESYNC_ON_WAKE: AtomicBool = AtomicBool::new(false);
#[cfg(windows)]
static DISPLAY_WAS_OFF: AtomicBool = AtomicBool::new(false);
#[cfg(windows)]
static POWER_NOTIFY_HANDLES: [AtomicIsize; 3] = [
    AtomicIsize::new(0),
    AtomicIsize::new(0),
    AtomicIsize::new(0),
];
#[cfg(windows)]
const TIMER_ID_POST_WAKE_RESYNC: usize = 0x434C_4E01;
#[cfg(windows)]
const POST_WAKE_RESYNC_DELAY_MS: u32 = 600;
#[cfg(windows)]
static WTS_SESSION_REGISTERED: AtomicBool = AtomicBool::new(false);
static WAKE_EGUI_CTX: OnceLock<Mutex<Option<egui::Context>>> = OnceLock::new();

#[cfg(any(feature = "wgpu", test))]
static SURFACE_BACKOFF: OnceLock<Mutex<SurfaceRecoveryBackoff>> = OnceLock::new();
#[cfg(any(feature = "wgpu", test))]
static SURFACE_DIAG_LOGGER: OnceLock<fn(&str)> = OnceLock::new();
#[cfg(feature = "wgpu")]
static LAST_SURFACE_DIAG_LOG: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
#[cfg(any(feature = "wgpu", test))]
const SURFACE_DIAG_LOG_INTERVAL: Duration = Duration::from_secs(30);

#[cfg(any(windows, test))]
#[inline]
pub(crate) fn pack_client_size(width: u32, height: u32) -> u64 {
    ((width as u64) << 32) | (height as u64)
}

/// Detects Windows's off-screen iconic window placement (`(-32000, -32000)`, `SM_CXMINIMIZED × SM_CYMINIMIZED`,
/// typically `160 × 28`) so borderless `WM_NCCALCSIZE` collapses it to `0 × 0` instead of leaking a tiny client area.
#[cfg(any(windows, test))]
#[inline]
pub(crate) fn is_minimized_nccalcsize_rect(left: i32, top: i32, right: i32, bottom: i32) -> bool {
    let w = right.saturating_sub(left);
    let h = bottom.saturating_sub(top);
    left <= -30_000 && top <= -30_000 && w <= 320 && h <= 120
}

#[cfg(any(windows, test))]
#[inline]
pub(crate) fn is_suspicious_maximized_client(width: u32, height: u32) -> bool {
    width < 320 || height < 120
}

#[cfg(any(feature = "wgpu", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SurfaceWindowState {
    MinimizedOrHidden,
    PresentableSizeMismatch,
    PresentableSizeMatched,
    Unknown,
}

#[cfg(any(feature = "wgpu", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SurfaceErrorKind {
    Outdated,
    Lost,
    Timeout,
    Other,
    OutOfMemory,
}

#[cfg(any(feature = "wgpu", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BackoffDecision {
    /// Execute a recovery action now; `attempt` is the 0-based consecutive attempt index.
    Attempt { attempt: u32, cooldown: Duration },
    /// Inside cooldown window: skip heavy recreation right now, but schedule a repaint
    /// after `wait` so recovery automatically resumes once the display settles.
    Cooldown { wait: Duration, streak: u32 },
}

#[cfg(any(feature = "wgpu", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SurfaceRecoveryPlan {
    pub(crate) recreate_immediately: bool,
    pub(crate) post_size_resync: bool,
    pub(crate) mark_resync_on_wake: bool,
    pub(crate) request_repaint_delay: Option<Duration>,
}

#[cfg(any(feature = "wgpu", test))]
impl SurfaceRecoveryPlan {
    const NONE: Self = Self {
        recreate_immediately: false,
        post_size_resync: false,
        mark_resync_on_wake: false,
        request_repaint_delay: None,
    };
}

#[cfg(any(feature = "wgpu", test))]
#[derive(Debug, Default)]
pub(crate) struct SurfaceRecoveryBackoff {
    streak: u32,
    healthy_presents: u8,
    last_attempt: Option<Instant>,
}

#[cfg(any(feature = "wgpu", test))]
impl SurfaceRecoveryBackoff {
    const QUIET_RESET: Duration = Duration::from_secs(3);

    pub(crate) fn poll(&mut self, now: Instant) -> BackoffDecision {
        self.healthy_presents = 0;
        if let Some(last) = self.last_attempt {
            if now.saturating_duration_since(last) >= Self::QUIET_RESET {
                self.streak = 0;
            }
        }
        let cooldown = match self.streak {
            0 | 1 => Duration::ZERO,
            2 => Duration::from_millis(150),
            3 => Duration::from_millis(500),
            4 => Duration::from_millis(1500),
            _ => Duration::from_secs(3),
        };
        if self.streak >= 2 {
            if let Some(last) = self.last_attempt {
                let elapsed = now.saturating_duration_since(last);
                if elapsed < cooldown {
                    return BackoffDecision::Cooldown {
                        wait: cooldown.saturating_sub(elapsed),
                        streak: self.streak,
                    };
                }
            }
        }
        let attempt = self.streak;
        self.streak = self.streak.saturating_add(1);
        self.last_attempt = Some(now);
        BackoffDecision::Attempt { attempt, cooldown }
    }

    /// Requires two consecutive error-free presents before clearing the backoff streak,
    /// so an alternating `acquire Ok -> present Outdated -> acquire Outdated` loop cannot
    /// continuously reset backoff and spin.
    pub(crate) fn note_present_ok(&mut self) {
        if self.streak == 0 {
            return;
        }
        self.healthy_presents = self.healthy_presents.saturating_add(1);
        if self.healthy_presents >= 2 {
            self.reset();
        }
    }

    pub(crate) fn reset(&mut self) {
        self.streak = 0;
        self.healthy_presents = 0;
        self.last_attempt = None;
    }
}

#[cfg(any(feature = "wgpu", test))]
pub(crate) fn should_emit_surface_diag_log(last: &mut Option<Instant>, now: Instant) -> bool {
    if let Some(prev) = *last {
        if now.saturating_duration_since(prev) < SURFACE_DIAG_LOG_INTERVAL {
            return false;
        }
    }
    *last = Some(now);
    true
}

#[cfg(any(feature = "wgpu", test))]
pub fn install_surface_diag_logger(logger: fn(&str)) {
    let _ = SURFACE_DIAG_LOGGER.set(logger);
}

#[cfg(any(feature = "wgpu", test))]
pub fn note_wgpu_surface_present_ok() {
    if let Some(lock) = SURFACE_BACKOFF.get() {
        lock.lock().unwrap_or_else(|e| e.into_inner()).note_present_ok();
    }
}

#[cfg(any(feature = "wgpu", test))]
pub(crate) fn decide_surface_error_recovery(
    kind: SurfaceErrorKind,
    state: SurfaceWindowState,
    decision: BackoffDecision,
) -> SurfaceRecoveryPlan {
    if kind == SurfaceErrorKind::OutOfMemory {
        return SurfaceRecoveryPlan::NONE;
    }
    if state == SurfaceWindowState::MinimizedOrHidden {
        return SurfaceRecoveryPlan {
            mark_resync_on_wake: true,
            ..SurfaceRecoveryPlan::NONE
        };
    }
    let attempt = match decision {
        BackoffDecision::Cooldown { wait, streak } => {
            if kind == SurfaceErrorKind::Other && streak >= 4 {
                return SurfaceRecoveryPlan::NONE;
            }
            return SurfaceRecoveryPlan {
                request_repaint_delay: Some(wait.max(Duration::from_millis(16))),
                ..SurfaceRecoveryPlan::NONE
            };
        }
        BackoffDecision::Attempt { attempt, .. } => attempt,
    };
    match kind {
        SurfaceErrorKind::Outdated | SurfaceErrorKind::Lost => match state {
            SurfaceWindowState::PresentableSizeMismatch => SurfaceRecoveryPlan {
                recreate_immediately: attempt >= 1,
                post_size_resync: true,
                mark_resync_on_wake: false,
                request_repaint_delay: Some(Duration::ZERO),
            },
            SurfaceWindowState::PresentableSizeMatched | SurfaceWindowState::Unknown => {
                SurfaceRecoveryPlan {
                    recreate_immediately: true,
                    post_size_resync: attempt >= 1,
                    mark_resync_on_wake: false,
                    request_repaint_delay: Some(Duration::ZERO),
                }
            }
            SurfaceWindowState::MinimizedOrHidden => unreachable!(),
        },
        SurfaceErrorKind::Timeout => match state {
            SurfaceWindowState::PresentableSizeMismatch => SurfaceRecoveryPlan {
                recreate_immediately: attempt >= 1,
                post_size_resync: true,
                mark_resync_on_wake: false,
                request_repaint_delay: Some(Duration::ZERO),
            },
            SurfaceWindowState::PresentableSizeMatched | SurfaceWindowState::Unknown => {
                if attempt == 0 {
                    SurfaceRecoveryPlan {
                        request_repaint_delay: Some(Duration::from_millis(100)),
                        ..SurfaceRecoveryPlan::NONE
                    }
                } else {
                    // Persistent `Timeout` means `vkAcquireNextImageKHR` / DXGI waited the full
                    // 1s timeout repeatedly on a visible window (typical after display wake).
                    // Escalate to swapchain/surface recreation instead of looping `SkipFrame`.
                    SurfaceRecoveryPlan {
                        recreate_immediately: true,
                        post_size_resync: attempt >= 2,
                        mark_resync_on_wake: false,
                        request_repaint_delay: Some(Duration::ZERO),
                    }
                }
            }
            SurfaceWindowState::MinimizedOrHidden => unreachable!(),
        },
        SurfaceErrorKind::Other => {
            // `SurfaceError::Other` covers `NotConfigured`/`Unknown` after a transient mid-wake
            // `Surface::configure` failure; bound retries so permanently broken devices do not spin.
            if attempt < 4 {
                SurfaceRecoveryPlan {
                    recreate_immediately: true,
                    post_size_resync: attempt >= 1,
                    mark_resync_on_wake: false,
                    request_repaint_delay: Some(if attempt == 0 {
                        Duration::ZERO
                    } else {
                        Duration::from_millis(150)
                    }),
                }
            } else {
                SurfaceRecoveryPlan::NONE
            }
        }
        SurfaceErrorKind::OutOfMemory => unreachable!(),
    }
}

fn request_egui_repaint(delay: Duration) {
    let Some(lock) = WAKE_EGUI_CTX.get() else {
        return;
    };
    let ctx = lock.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(ctx) = ctx {
        if delay.is_zero() {
            ctx.request_repaint();
        } else {
            ctx.request_repaint_after(delay);
        }
    }
}

#[cfg(any(feature = "wgpu", test))]
fn reset_surface_backoff() {
    if let Some(lock) = SURFACE_BACKOFF.get() {
        lock.lock().unwrap_or_else(|e| e.into_inner()).reset();
    }
}

#[cfg(all(windows, feature = "wgpu"))]
fn current_surface_window_state() -> SurfaceWindowState {
    use windows_sys::Win32::Foundation::{HWND, RECT};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetClientRect, IsIconic, IsWindow, IsWindowVisible,
    };

    let hwnd = SUBCLASSED_HWND.load(Ordering::Acquire) as HWND;
    if hwnd.is_null() {
        return SurfaceWindowState::Unknown;
    }
    unsafe {
        if IsWindow(hwnd) == 0 || IsWindowVisible(hwnd) == 0 || IsIconic(hwnd) != 0 {
            return SurfaceWindowState::MinimizedOrHidden;
        }
        let mut client = RECT::default();
        if GetClientRect(hwnd, &mut client) == 0 {
            return SurfaceWindowState::Unknown;
        }
        let w = (client.right - client.left).max(0) as u32;
        let h = (client.bottom - client.top).max(0) as u32;
        if w == 0 || h == 0 {
            return SurfaceWindowState::MinimizedOrHidden;
        }
        let last = LAST_DELIVERED_CLIENT_SIZE.load(Ordering::Acquire);
        if last != 0 && last != pack_client_size(w, h) {
            SurfaceWindowState::PresentableSizeMismatch
        } else {
            SurfaceWindowState::PresentableSizeMatched
        }
    }
}

#[cfg(all(not(windows), feature = "wgpu"))]
fn current_surface_window_state() -> SurfaceWindowState {
    SurfaceWindowState::Unknown
}

/// Custom `egui-wgpu` surface error handler replacing 0.31's default `SkipFrame` sink,
/// which leaves the swapchain permanently stuck on `Outdated`/`Lost`/`Timeout` after display sleep or unlock.
#[cfg(feature = "wgpu")]
pub fn handle_wgpu_surface_error(
    err: eframe::wgpu::SurfaceError,
) -> eframe::egui_wgpu::SurfaceErrorAction {
    let kind = match err {
        eframe::wgpu::SurfaceError::Outdated => SurfaceErrorKind::Outdated,
        eframe::wgpu::SurfaceError::Lost => SurfaceErrorKind::Lost,
        eframe::wgpu::SurfaceError::Timeout => SurfaceErrorKind::Timeout,
        eframe::wgpu::SurfaceError::Other => SurfaceErrorKind::Other,
        eframe::wgpu::SurfaceError::OutOfMemory => SurfaceErrorKind::OutOfMemory,
    };
    let state = current_surface_window_state();
    let now = Instant::now();
    let decision = match (kind, state) {
        (SurfaceErrorKind::OutOfMemory, _) | (_, SurfaceWindowState::MinimizedOrHidden) => {
            BackoffDecision::Attempt {
                attempt: 0,
                cooldown: Duration::ZERO,
            }
        }
        _ => {
            let lock = SURFACE_BACKOFF.get_or_init(|| Mutex::new(SurfaceRecoveryBackoff::default()));
            lock.lock().unwrap_or_else(|e| e.into_inner()).poll(now)
        }
    };
    let plan = decide_surface_error_recovery(kind, state, decision);
    #[cfg(windows)]
    {
        if plan.mark_resync_on_wake {
            SURFACE_RESYNC_ON_WAKE.store(true, Ordering::Release);
        }
        if plan.post_size_resync {
            let hwnd = SUBCLASSED_HWND.load(Ordering::Acquire) as windows_sys::Win32::Foundation::HWND;
            if !hwnd.is_null() {
                schedule_surface_resync_internal(hwnd, false);
            }
        }
    }
    if let Some(delay) = plan.request_repaint_delay {
        request_egui_repaint(delay);
    }
    if !matches!(
        (kind, state),
        (SurfaceErrorKind::Outdated, SurfaceWindowState::MinimizedOrHidden)
    ) {
        let detail = format!(
            "surface error {err:?} (state={state:?}, decision={decision:?}, plan={plan:?})"
        );
        eprintln!("[wgpu] {detail}");
        if let Some(logger) = SURFACE_DIAG_LOGGER.get().copied() {
            let lock = LAST_SURFACE_DIAG_LOG.get_or_init(|| Mutex::new(None));
            let should_log = {
                let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                should_emit_surface_diag_log(&mut guard, now)
            };
            if should_log {
                logger(&detail);
            }
        }
    }
    if plan.recreate_immediately {
        eframe::egui_wgpu::SurfaceErrorAction::RecreateSurface
    } else {
        eframe::egui_wgpu::SurfaceErrorAction::SkipFrame
    }
}

/// Per-frame cheap desync detector: catches silent DXGI `DXGI_SCALING_STRETCH` size drift
/// (where DX12 presents without raising `Outdated`) and missed display-wake notifications,
/// resyncing `winit`/`eframe` to the live client rect.
pub fn sync_window_surface_if_desynced(ctx: &egui::Context) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{HWND, RECT};
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetClientRect, IsIconic, IsWindow, IsWindowVisible, IsZoomed,
        };
        let hwnd = SUBCLASSED_HWND.load(Ordering::Acquire) as HWND;
        if hwnd.is_null() {
            return;
        }
        unsafe {
            if IsWindow(hwnd) == 0 || IsWindowVisible(hwnd) == 0 || IsIconic(hwnd) != 0 {
                return;
            }
            let mut client = RECT::default();
            if GetClientRect(hwnd, &mut client) == 0 {
                return;
            }
            let w = (client.right - client.left).max(0) as u32;
            let h = (client.bottom - client.top).max(0) as u32;
            if w == 0 || h == 0 {
                return;
            }
            let zoomed = IsZoomed(hwnd) != 0;
            let has_user_input = ctx.input(|i| {
                i.events.iter().any(|ev| {
                    matches!(
                        ev,
                        egui::Event::PointerMoved(_)
                            | egui::Event::PointerButton { .. }
                            | egui::Event::MouseWheel { .. }
                            | egui::Event::Key { .. }
                            | egui::Event::Text(_)
                            | egui::Event::Touch { .. }
                    )
                })
            });
            // Preserve `DISPLAY_WAS_OFF` while the monitor is still asleep so background timers
            // do not consume it prematurely; only treat it as a missed display-ON if real user
            // input has already arrived on this visible window.
            let missed_display_on = has_user_input && DISPLAY_WAS_OFF.swap(false, Ordering::AcqRel);
            let need_wake = SURFACE_RESYNC_ON_WAKE.swap(false, Ordering::AcqRel) | missed_display_on;
            let last = LAST_DELIVERED_CLIENT_SIZE.load(Ordering::Acquire);
            let size_drift = last != 0 && last != pack_client_size(w, h);
            let bad_max_client = zoomed && is_suspicious_maximized_client(w, h);
            if need_wake {
                #[cfg(any(feature = "wgpu", test))]
                reset_surface_backoff();
                schedule_wake_resync_with_followup(hwnd);
            } else if size_drift || bad_max_client {
                schedule_surface_resync_internal(hwnd, bad_max_client);
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = ctx;
    }
}

#[cfg(windows)]
fn schedule_wake_resync_with_followup(hwnd: windows_sys::Win32::Foundation::HWND) {
    use windows_sys::Win32::UI::WindowsAndMessaging::SetTimer;
    schedule_surface_resync_internal(hwnd, true);
    if !hwnd.is_null() {
        // Monitor link training / DWM wake often settles 200-500 ms after the initial
        // power/session broadcast; arm a single one-shot timer (killed on WM_TIMER) so
        // the swapchain is resynced once more after the display settles without hurting 0Hz idle.
        unsafe {
            let _ = SetTimer(
                hwnd,
                TIMER_ID_POST_WAKE_RESYNC,
                POST_WAKE_RESYNC_DELAY_MS,
                None,
            );
        }
    }
}

#[cfg(windows)]
fn schedule_surface_resync_internal(hwnd: windows_sys::Win32::Foundation::HWND, refresh_frame: bool) {
    use windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW;
    if hwnd.is_null() {
        return;
    }
    if refresh_frame {
        SURFACE_SYNC_REFRESH_FRAME.store(true, Ordering::Release);
    }
    if !SURFACE_SYNC_POSTED.swap(true, Ordering::AcqRel) {
        let ok = unsafe { PostMessageW(hwnd, WM_APP_SYNC_SURFACE, 0, 0) };
        if ok == 0 {
            SURFACE_SYNC_POSTED.store(false, Ordering::Release);
        }
    }
}

#[cfg(windows)]
unsafe fn apply_minimized_nccalcsize_guard(
    hwnd: windows_sys::Win32::Foundation::HWND,
    wparam: windows_sys::Win32::Foundation::WPARAM,
    lparam: windows_sys::Win32::Foundation::LPARAM,
) -> Option<windows_sys::Win32::Foundation::LRESULT> {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DefWindowProcW, IsIconic, NCCALCSIZE_PARAMS, WM_NCCALCSIZE,
    };

    let iconic = unsafe { IsIconic(hwnd) } != 0;
    let min_rect = if lparam != 0 {
        let rect = if wparam != 0 {
            unsafe { &(*(lparam as *const NCCALCSIZE_PARAMS)).rgrc[0] }
        } else {
            unsafe { &*(lparam as *const RECT) }
        };
        is_minimized_nccalcsize_rect(rect.left, rect.top, rect.right, rect.bottom)
    } else {
        false
    };
    if !iconic && !min_rect {
        return None;
    }
    let res = unsafe { DefWindowProcW(hwnd, WM_NCCALCSIZE, wparam, lparam) };
    if lparam != 0 {
        let rect = if wparam != 0 {
            unsafe { &mut (*(lparam as *mut NCCALCSIZE_PARAMS)).rgrc[0] }
        } else {
            unsafe { &mut *(lparam as *mut RECT) }
        };
        rect.right = rect.left;
        rect.bottom = rect.top;
    }
    Some(res)
}

#[cfg(windows)]
#[inline]
fn guid_eq(a: &windows_sys::core::GUID, b: &windows_sys::core::GUID) -> bool {
    a.data1 == b.data1 && a.data2 == b.data2 && a.data3 == b.data3 && a.data4 == b.data4
}

#[cfg(windows)]
unsafe fn call_orig_wndproc(
    hwnd: windows_sys::Win32::Foundation::HWND,
    msg: u32,
    wparam: windows_sys::Win32::Foundation::WPARAM,
    lparam: windows_sys::Win32::Foundation::LPARAM,
) -> windows_sys::Win32::Foundation::LRESULT {
    let orig = ORIG_WNDPROC.load(Ordering::Acquire);
    if orig != 0 {
        let proc_fn: windows_sys::Win32::UI::WindowsAndMessaging::WNDPROC =
            unsafe { std::mem::transmute(orig) };
        unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::CallWindowProcW(
                proc_fn, hwnd, msg, wparam, lparam,
            )
        }
    } else {
        0
    }
}

/// Quantizes a DPI scale factor into crisp 25% integer buckets (100%..=400%).
pub(crate) fn quantize_cursor_scale_pct(native_ppp: f32) -> u32 {
    let pct = (native_ppp.clamp(1.0, 4.0) * 100.0).round() as u32;
    ((pct + 12) / 25 * 25).clamp(100, 400)
}

#[derive(Debug, Clone)]
pub(crate) struct ExcelCellCursorBitmap {
    pub(crate) size: u32,
    pub(crate) hotspot_x: u32,
    pub(crate) hotspot_y: u32,
    pub(crate) bgra: Vec<u8>,
    pub(crate) and_mask: Vec<u8>,
    #[cfg(test)]
    pub(crate) cross_half: i32,
    #[cfg(test)]
    pub(crate) arm_half: i32,
    #[cfg(test)]
    pub(crate) border: i32,
}

/// Builds a crisp, DPI-aware Excel-style white thick cross cursor bitmap (32bpp BGRA + 1bpp AND mask)
/// with pure white interior, opaque dark outline, subtle Win11 drop shadow, and exact center hotspot.
pub(crate) fn build_excel_cell_cursor_bitmap(scale_pct: u32) -> ExcelCellCursorBitmap {
    let bucket = quantize_cursor_scale_pct(scale_pct as f32 / 100.0);
    let scale = bucket as f32 / 100.0;
    let border = (1.0 * scale).round().max(1.0) as i32;
    let core_half = (1.5 * scale - 0.25).round().max(1.0) as i32;
    let arm_half = core_half + border;
    let cross_half = (7.0 * scale).round().max((arm_half + border + 2) as f32) as i32;
    let shadow_off = border;
    let needed = (cross_half * 2 + 1 + shadow_off * 2 + 4) as u32;
    let size = if needed <= 32 {
        32
    } else if needed <= 48 {
        48
    } else if needed <= 64 {
        64
    } else if needed <= 96 {
        96
    } else {
        128
    };
    let cx = (size / 2) as i32;
    let cy = (size / 2) as i32;
    let in_outer = |x: i32, y: i32| -> bool {
        let dx = (x - cx).abs();
        let dy = (y - cy).abs();
        (dx <= arm_half && dy <= cross_half) || (dy <= arm_half && dx <= cross_half)
    };
    let in_inner = |x: i32, y: i32| -> bool {
        let dx = (x - cx).abs();
        let dy = (y - cy).abs();
        let inner_tip = cross_half - border;
        (dx <= core_half && dy <= inner_tip) || (dy <= core_half && dx <= inner_tip)
    };

    let mut bgra = vec![0u8; (size * size * 4) as usize];
    let mask_stride = (((size as usize + 15) >> 4) << 1) as usize;
    let mut and_mask = vec![0xFFu8; mask_stride * size as usize];

    for y in 0..size as i32 {
        for x in 0..size as i32 {
            let idx = ((y as u32 * size + x as u32) * 4) as usize;
            if in_inner(x, y) {
                // Pure white opaque interior
                bgra[idx..idx + 4].copy_from_slice(&[255, 255, 255, 255]);
                and_mask[y as usize * mask_stride + (x as usize / 8)] &= !(0x80u8 >> (x as usize % 8));
            } else if in_outer(x, y) {
                // Crisp black outline (high contrast on both light and dark themes)
                bgra[idx..idx + 4].copy_from_slice(&[0, 0, 0, 255]);
                and_mask[y as usize * mask_stride + (x as usize / 8)] &= !(0x80u8 >> (x as usize % 8));
            } else if in_outer(x - shadow_off, y - shadow_off) {
                // Subtle soft drop shadow (alpha-only; pure black so straight == premultiplied BGRA)
                bgra[idx..idx + 4].copy_from_slice(&[0, 0, 0, 56]);
            }
        }
    }

    ExcelCellCursorBitmap {
        size,
        hotspot_x: cx as u32,
        hotspot_y: cy as u32,
        bgra,
        and_mask,
        #[cfg(test)]
        cross_half,
        #[cfg(test)]
        arm_half,
        #[cfg(test)]
        border,
    }
}

#[cfg(windows)]
fn create_excel_cell_hcursor(scale_pct: u32) -> Option<windows_sys::Win32::UI::WindowsAndMessaging::HCURSOR> {
    use windows_sys::Win32::Graphics::Gdi::{
        CreateBitmap, CreateDIBSection, DeleteObject, GetDC, ReleaseDC, BITMAPINFO, BITMAPINFOHEADER,
        BI_RGB, DIB_RGB_COLORS,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{CreateIconIndirect, ICONINFO};

    let bmp = build_excel_cell_cursor_bitmap(scale_pct);
    let dim = bmp.size as i32;
    let mut bmi: BITMAPINFO = unsafe { std::mem::zeroed() };
    bmi.bmiHeader = BITMAPINFOHEADER {
        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: dim,
        biHeight: -dim, // Top-down DIB
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB,
        biSizeImage: 0,
        biXPelsPerMeter: 0,
        biYPelsPerMeter: 0,
        biClrUsed: 0,
        biClrImportant: 0,
    };

    unsafe {
        let hdc = GetDC(std::ptr::null_mut());
        if hdc.is_null() {
            return None;
        }
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let hbm_color = CreateDIBSection(
            hdc,
            &bmi,
            DIB_RGB_COLORS,
            &mut bits,
            std::ptr::null_mut(),
            0,
        );
        ReleaseDC(std::ptr::null_mut(), hdc);
        if hbm_color.is_null() || bits.is_null() {
            if !hbm_color.is_null() {
                DeleteObject(hbm_color);
            }
            return None;
        }
        std::ptr::copy_nonoverlapping(bmp.bgra.as_ptr(), bits.cast::<u8>(), bmp.bgra.len());

        let hbm_mask = CreateBitmap(dim, dim, 1, 1, bmp.and_mask.as_ptr().cast());
        if hbm_mask.is_null() {
            DeleteObject(hbm_color);
            return None;
        }

        let info = ICONINFO {
            fIcon: 0,
            xHotspot: bmp.hotspot_x,
            yHotspot: bmp.hotspot_y,
            hbmMask: hbm_mask,
            hbmColor: hbm_color,
        };
        let handle = CreateIconIndirect(&info);
        DeleteObject(hbm_color);
        DeleteObject(hbm_mask);
        if handle.is_null() {
            None
        } else {
            Some(handle)
        }
    }
}

#[cfg(windows)]
fn cached_excel_cell_hcursor() -> Option<windows_sys::Win32::UI::WindowsAndMessaging::HCURSOR> {
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<Vec<(u32, isize)>>> = OnceLock::new();
    let bucket = CELL_CURSOR_SCALE_PCT.load(Ordering::Relaxed);
    let cache = CACHE.get_or_init(|| Mutex::new(Vec::new()));
    let mut entries = cache.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(&(_, raw)) = entries.iter().find(|&&(pct, _)| pct == bucket) {
        return Some(raw as windows_sys::Win32::UI::WindowsAndMessaging::HCURSOR);
    }
    let handle = create_excel_cell_hcursor(bucket)?;
    entries.push((bucket, handle as isize));
    Some(handle)
}

#[cfg(windows)]
fn cursor_eligible_for_cell_sync(hwnd: windows_sys::Win32::Foundation::HWND) -> bool {
    use windows_sys::Win32::Foundation::{POINT, RECT};
    use windows_sys::Win32::Graphics::Gdi::ScreenToClient;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetCapture;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetClientRect, GetCursorPos, IsZoomed, WindowFromPoint,
    };

    unsafe {
        if GetCapture() == hwnd {
            return true;
        }
        let mut screen_pt = POINT::default();
        if GetCursorPos(&mut screen_pt) == 0 {
            return false;
        }
        if WindowFromPoint(screen_pt) != hwnd {
            return false;
        }
        let mut pt = screen_pt;
        if ScreenToClient(hwnd, &mut pt) == 0 {
            return false;
        }
        let mut client = RECT::default();
        if GetClientRect(hwnd, &mut client) == 0 {
            return false;
        }
        if pt.x < 0 || pt.y < 0 || pt.x >= client.right || pt.y >= client.bottom {
            return false;
        }
        if IsZoomed(hwnd) == 0
            && resize_hit(
                pt.x,
                pt.y,
                client.right,
                client.bottom,
                RESIZE_EDGE_PX.load(Ordering::Relaxed),
            )
            .is_some()
        {
            return false;
        }
        let l = MAX_BTN_L.load(Ordering::Relaxed);
        let r = MAX_BTN_R.load(Ordering::Relaxed);
        let t = MAX_BTN_T.load(Ordering::Relaxed);
        let b = MAX_BTN_B.load(Ordering::Relaxed);
        !(l >= 0 && (l..r).contains(&pt.x) && (t..b).contains(&pt.y))
    }
}

/// 帧末同步原生 Excel 单元格白色粗十字硬件光标（winit 在 Windows 上会将 `CursorIcon::Cell` 回退为普通箭头）。
pub fn sync_cell_cursor(active: bool, native_ppp: f32) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::HWND;
        use windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW;

        let scale_pct = quantize_cursor_scale_pct(native_ppp);
        let prev_active = CELL_CURSOR_ACTIVE.swap(active, Ordering::AcqRel);
        let prev_scale = CELL_CURSOR_SCALE_PCT.swap(scale_pct, Ordering::AcqRel);
        if active && (!prev_active || prev_scale != scale_pct) {
            let hwnd = SUBCLASSED_HWND.load(Ordering::Acquire) as HWND;
            if !hwnd.is_null() {
                // 延迟到本帧 `handle_platform_output` 调用 `winit::Window::set_cursor` 之后再应用，
                // 确保鼠标静止切换状态（如键盘移动选区或移出边框）也能零延迟切到白色粗十字。
                unsafe {
                    let _ = PostMessageW(hwnd, WM_APP_SYNC_CELL_CURSOR, 0, 0);
                }
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (active, native_ppp);
    }
}

/// 在 Windows 原生 OLE 文件拖放（`IDropTarget::DragEnter/DragOver/Drop`）期间，
/// `winit` 不会派发 `CursorMoved`，导致 `egui` 的 `pointer.hover_pos()` 停留在拖放前的旧位置。
/// 这里直接读取实时屏幕指针并转换为主窗口客户区逻辑坐标，供拖放悬停高亮与精确落点命中单元格使用。
pub fn live_cursor_client_pos(ppp: f32) -> Option<egui::Pos2> {
    #[cfg(all(windows, not(test)))]
    {
        use windows_sys::Win32::Foundation::{HWND, POINT, RECT};
        use windows_sys::Win32::Graphics::Gdi::ScreenToClient;
        use windows_sys::Win32::UI::WindowsAndMessaging::{GetClientRect, GetCursorPos};

        if !ppp.is_finite() || ppp <= 0.0 {
            return None;
        }
        let hwnd = SUBCLASSED_HWND.load(Ordering::Acquire) as HWND;
        if hwnd.is_null() {
            return None;
        }
        unsafe {
            let mut pt = POINT::default();
            if GetCursorPos(&mut pt) == 0 || ScreenToClient(hwnd, &mut pt) == 0 {
                return None;
            }
            let mut client = RECT::default();
            if GetClientRect(hwnd, &mut client) == 0 {
                return None;
            }
            if pt.x < 0 || pt.y < 0 || pt.x > client.right || pt.y > client.bottom {
                return None;
            }
            Some(egui::pos2(pt.x as f32 / ppp, pt.y as f32 / ppp))
        }
    }
    #[cfg(not(all(windows, not(test))))]
    {
        let _ = ppp;
        None
    }
}

/// 在 Windows 原生 OLE 文件拖放期间读取实时 Shift 键状态（拖放时系统不会向未聚焦窗口派发 `WM_KEYDOWN`）。
pub fn shift_key_down() -> bool {
    #[cfg(all(windows, not(test)))]
    {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_SHIFT};
        unsafe { GetAsyncKeyState(i32::from(VK_SHIFT)) < 0 }
    }
    #[cfg(not(all(windows, not(test))))]
    {
        false
    }
}

/// Windows 11 22H2+ DWM 系统背景材质（`DWMWA_SYSTEMBACKDROP_TYPE`），在旧版 Windows 或非 Windows 平台安全降级。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[repr(i32)]
#[allow(dead_code)]
pub enum SystemBackdrop {
    #[default]
    Auto = 0,
    None = 1,
    Mica = 2,
    Acrylic = 3,
    MicaAlt = 4,
}

impl SystemBackdrop {
    pub fn as_dwm_value(self) -> i32 {
        self as i32
    }

    #[allow(dead_code)]
    pub fn from_dwm_value(v: i32) -> Option<Self> {
        match v {
            0 => Some(Self::Auto),
            1 => Some(Self::None),
            2 => Some(Self::Mica),
            3 => Some(Self::Acrylic),
            4 => Some(Self::MicaAlt),
            _ => None,
        }
    }

    #[inline]
    pub fn is_mica_family(self) -> bool {
        matches!(self, Self::Mica | Self::MicaAlt)
    }
}

/// Windows 11 22H2 (Build 22621) 是支持 `DWMWA_SYSTEMBACKDROP_TYPE`（Mica / Mica Alt）的最低构建号。
pub const WIN11_MICA_MIN_BUILD: u32 = 22_621;

#[cfg(windows)]
fn windows_os_version() -> (u32, u32, u32) {
    static VER: OnceLock<(u32, u32, u32)> = OnceLock::new();
    *VER.get_or_init(|| {
        #[repr(C)]
        struct RtlOsVersionInfoW {
            dw_os_version_info_size: u32,
            dw_major_version: u32,
            dw_minor_version: u32,
            dw_build_number: u32,
            dw_platform_id: u32,
            sz_csd_version: [u16; 128],
        }
        #[link(name = "ntdll")]
        unsafe extern "system" {
            fn RtlGetVersion(lp_version_information: *mut RtlOsVersionInfoW) -> i32;
        }
        let mut info = RtlOsVersionInfoW {
            dw_os_version_info_size: std::mem::size_of::<RtlOsVersionInfoW>() as u32,
            dw_major_version: 0,
            dw_minor_version: 0,
            dw_build_number: 0,
            dw_platform_id: 0,
            sz_csd_version: [0; 128],
        };
        let status = unsafe { RtlGetVersion(&mut info) };
        if status == 0 {
            (info.dw_major_version, info.dw_minor_version, info.dw_build_number)
        } else {
            (0, 0, 0)
        }
    })
}

/// 纯函数判定：给定 OS 主版本/构建号、是否 RDP 会话、是否高对比度，是否允许启用 Win11 Mica 材质。
#[inline]
pub(crate) fn win11_mica_supported_for(
    major: u32,
    build: u32,
    is_rdp: bool,
    high_contrast: bool,
) -> bool {
    major >= 10 && build >= WIN11_MICA_MIN_BUILD && !is_rdp && !high_contrast
}

/// 运行时检测当前环境是否支持 Win11 22H2+ 原生云母（Mica）背景材质：
/// 要求 Windows 11 Build >= 22621、非远程桌面（RDP）会话且未启用系统高对比度。
pub fn supports_win11_mica() -> bool {
    #[cfg(test)]
    if let Some(overridden) = TEST_MICA_SUPPORTED.with(|c| c.get()) {
        return overridden;
    }
    #[cfg(windows)]
    {
        let (major, _minor, build) = windows_os_version();
        let is_rdp = crate::ui_prefs::is_remote_desktop_session();
        let high_contrast = cached_system_theme().high_contrast;
        win11_mica_supported_for(major, build, is_rdp, high_contrast)
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// 返回主窗口当前是否已实际激活 Win11 云母（Mica / Mica Alt）材质（供标题栏与主页左侧栏切换半透明底色）。
pub fn is_mica_active() -> bool {
    #[cfg(test)]
    if let Some(overridden) = TEST_MICA_ACTIVE.with(|c| c.get()) {
        return overridden;
    }
    #[cfg(windows)]
    {
        MICA_ACTIVE.load(Ordering::Acquire)
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// 根据用户偏好与当前主题解析期望的 Win11 DWM 背景材质（标签页式窗口优先 `MicaAlt`/`DWMSBT_TABBEDWINDOW`）。
pub fn preferred_backdrop(mica_enabled: bool, high_contrast: bool) -> SystemBackdrop {
    if mica_enabled && !high_contrast && supports_win11_mica() {
        SystemBackdrop::MicaAlt
    } else {
        SystemBackdrop::None
    }
}

/// 计算指定材质对应的 `DwmExtendFrameIntoClientArea` 边距（启用 Mica/Acrylic 时全玻璃 `{-1,-1,-1,-1}`，否则 `{0,0,0,0}`）。
#[inline]
pub(crate) fn dwm_margins_for_backdrop(backdrop: SystemBackdrop, mica_supported: bool) -> [i32; 4] {
    if mica_supported
        && matches!(
            backdrop,
            SystemBackdrop::Mica | SystemBackdrop::MicaAlt | SystemBackdrop::Acrylic
        )
    {
        [-1, -1, -1, -1]
    } else {
        [0, 0, 0, 0]
    }
}

#[cfg(windows)]
pub(crate) fn extend_hwnd_frame_into_client_area(
    hwnd: windows_sys::Win32::Foundation::HWND,
    margins: [i32; 4],
) -> bool {
    use windows_sys::Win32::Graphics::Dwm::DwmExtendFrameIntoClientArea;
    use windows_sys::Win32::UI::Controls::MARGINS;
    if hwnd.is_null() {
        return false;
    }
    let mar = MARGINS {
        cxLeftWidth: margins[0],
        cxRightWidth: margins[1],
        cyTopHeight: margins[2],
        cyBottomHeight: margins[3],
    };
    let hr = unsafe { DwmExtendFrameIntoClientArea(hwnd, &mar) };
    hr >= 0
}

/// 返回主窗口当前是否处于前台激活焦点状态（供标题栏与非活动窗口边框降噪使用）。
pub fn is_window_focused() -> bool {
    #[cfg(test)]
    if let Some(overridden) = TEST_WINDOW_FOCUSED.with(|c| c.get()) {
        return overridden;
    }
    #[cfg(windows)]
    {
        WINDOW_FOCUSED.load(Ordering::Acquire)
    }
    #[cfg(not(windows))]
    {
        true
    }
}

/// 计算非活动窗口的柔和 1px 外框色（浅色略微减淡、深色略微收敛，避免后台窗口边框喧宾夺主）。
pub fn inactive_frame_border_color(dark: bool, active_border: egui::Color32) -> egui::Color32 {
    let target = if dark {
        egui::Color32::from_rgb(38, 42, 52)
    } else {
        egui::Color32::from_rgb(232, 236, 242)
    };
    active_border.lerp_to_gamma(target, 0.45)
}

/// Convert an `egui::Color32` into a Win32 `COLORREF` (`0x00BBGGRR`) for DWM attributes.
#[cfg(windows)]
fn to_colorref(c: egui::Color32) -> u32 {
    u32::from(c.r()) | (u32::from(c.g()) << 8) | (u32::from(c.b()) << 16)
}

#[cfg(windows)]
pub(crate) fn set_hwnd_system_backdrop(
    hwnd: windows_sys::Win32::Foundation::HWND,
    backdrop: SystemBackdrop,
) -> bool {
    use windows_sys::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_SYSTEMBACKDROP_TYPE};
    if hwnd.is_null() {
        return false;
    }
    let val = backdrop.as_dwm_value();
    let hr = unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE as u32,
            (&val as *const i32).cast(),
            std::mem::size_of_val(&val) as u32,
        )
    };
    hr >= 0
}

#[cfg(windows)]
#[allow(dead_code)]
pub(crate) fn query_hwnd_system_backdrop(
    hwnd: windows_sys::Win32::Foundation::HWND,
) -> Option<SystemBackdrop> {
    use windows_sys::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_SYSTEMBACKDROP_TYPE};
    if hwnd.is_null() {
        return None;
    }
    let mut raw: i32 = 0;
    let hr = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE as u32,
            (&mut raw as *mut i32).cast(),
            std::mem::size_of_val(&raw) as u32,
        )
    };
    if hr >= 0 {
        SystemBackdrop::from_dwm_value(raw)
    } else {
        None
    }
}

/// 设置主窗口的 Win11 DWM 系统背景材质（不支持的旧版 Windows 上安全忽略并返回 `false`）。
#[allow(dead_code)]
pub fn set_system_backdrop(backdrop: SystemBackdrop) -> bool {
    #[cfg(windows)]
    {
        let hwnd = SUBCLASSED_HWND.load(Ordering::Acquire) as windows_sys::Win32::Foundation::HWND;
        set_hwnd_system_backdrop(hwnd, backdrop)
    }
    #[cfg(not(windows))]
    {
        let _ = backdrop;
        false
    }
}

/// 查询主窗口当前的 Win11 DWM 系统背景材质（不支持的旧版 Windows 或未初始化窗口返回 `None`）。
#[allow(dead_code)]
pub fn query_system_backdrop() -> Option<SystemBackdrop> {
    #[cfg(windows)]
    {
        let hwnd = SUBCLASSED_HWND.load(Ordering::Acquire) as windows_sys::Win32::Foundation::HWND;
        query_hwnd_system_backdrop(hwnd)
    }
    #[cfg(not(windows))]
    {
        None
    }
}

#[cfg(windows)]
fn apply_dwm_border_for_focus(hwnd: windows_sys::Win32::Foundation::HWND, focused: bool) {
    use windows_sys::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_BORDER_COLOR};
    if hwnd.is_null() || !FRAME_THEME_CONFIGURED.load(Ordering::Acquire) {
        return;
    }
    let border_ref = if focused {
        FRAME_ACTIVE_BORDER_COLORREF.load(Ordering::Acquire)
    } else {
        FRAME_INACTIVE_BORDER_COLORREF.load(Ordering::Acquire)
    };
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR as u32,
            (&border_ref as *const u32).cast(),
            std::mem::size_of_val(&border_ref) as u32,
        );
    }
}

/// 完整应用 Win11 窗口外框深浅色、圆角、活动/非活动 1px 外框色与系统背景材质（旧版 Windows / RDP / 高对比自动安全降级）。
pub fn apply_frame_theme_with_backdrop(
    dark: bool,
    active_border: egui::Color32,
    inactive_border: egui::Color32,
    backdrop: SystemBackdrop,
) -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::HWND;
        use windows_sys::Win32::Graphics::Dwm::{
            DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE,
            DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
        };
        FRAME_ACTIVE_BORDER_COLORREF.store(to_colorref(active_border), Ordering::Release);
        FRAME_INACTIVE_BORDER_COLORREF.store(to_colorref(inactive_border), Ordering::Release);
        FRAME_THEME_CONFIGURED.store(true, Ordering::Release);
        let hwnd = SUBCLASSED_HWND.load(Ordering::Acquire) as HWND;
        if hwnd.is_null() {
            MICA_ACTIVE.store(false, Ordering::Release);
            return false;
        }
        for (attribute, value) in [
            (DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND),
            (DWMWA_USE_IMMERSIVE_DARK_MODE, i32::from(dark)),
        ] {
            unsafe {
                let _ = DwmSetWindowAttribute(
                    hwnd,
                    attribute as u32,
                    (&value as *const i32).cast(),
                    std::mem::size_of_val(&value) as u32,
                );
            }
        }
        apply_dwm_border_for_focus(hwnd, WINDOW_FOCUSED.load(Ordering::Acquire));

        let wants_glass = matches!(
            backdrop,
            SystemBackdrop::Mica | SystemBackdrop::MicaAlt | SystemBackdrop::Acrylic
        );
        if wants_glass {
            let mica_ok = supports_win11_mica();
            if !mica_ok {
                MICA_ACTIVE.store(false, Ordering::Release);
                if DWM_FRAME_EXTENDED.swap(false, Ordering::AcqRel) {
                    let _ = extend_hwnd_frame_into_client_area(hwnd, [0, 0, 0, 0]);
                    let _ = set_hwnd_system_backdrop(hwnd, SystemBackdrop::None);
                }
                return false;
            }
            let margins = dwm_margins_for_backdrop(backdrop, true);
            let extended = extend_hwnd_frame_into_client_area(hwnd, margins);
            if !extended {
                MICA_ACTIVE.store(false, Ordering::Release);
                return false;
            }
            let applied = set_hwnd_system_backdrop(hwnd, backdrop)
                || (backdrop == SystemBackdrop::MicaAlt
                    && set_hwnd_system_backdrop(hwnd, SystemBackdrop::Mica));
            if applied {
                DWM_FRAME_EXTENDED.store(true, Ordering::Release);
                MICA_ACTIVE.store(backdrop.is_mica_family(), Ordering::Release);
                true
            } else {
                let _ = extend_hwnd_frame_into_client_area(hwnd, [0, 0, 0, 0]);
                DWM_FRAME_EXTENDED.store(false, Ordering::Release);
                MICA_ACTIVE.store(false, Ordering::Release);
                false
            }
        } else {
            MICA_ACTIVE.store(false, Ordering::Release);
            if DWM_FRAME_EXTENDED.swap(false, Ordering::AcqRel) {
                let _ = extend_hwnd_frame_into_client_area(hwnd, [0, 0, 0, 0]);
            }
            set_hwnd_system_backdrop(hwnd, backdrop)
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (dark, active_border, inactive_border, backdrop);
        false
    }
}

/// Let the desktop compositor draw the frame, choose the corner shape, and tint
/// the Win11 1px outer frame border subtly to match the active theme. Older Windows
/// versions ignore unsupported attributes cleanly.
#[cfg(windows)]
#[allow(dead_code)]
pub fn apply_frame_theme(dark: bool, border: egui::Color32) {
    let inactive = inactive_frame_border_color(dark, border);
    let _ = apply_frame_theme_with_backdrop(dark, border, inactive, SystemBackdrop::Mica);
}

/// 每帧由标题栏最大化按钮上报当前逻辑矩形（转为客户区物理像素），供 `WM_NCHITTEST` 识别。
pub fn update_caption_metrics(rect: egui::Rect, ppp: f32, native_ppp: f32) {
    #[cfg(windows)]
    {
        MAX_BTN_L.store((rect.min.x * ppp).round() as i32, Ordering::Relaxed);
        MAX_BTN_T.store((rect.min.y * ppp).round() as i32, Ordering::Relaxed);
        MAX_BTN_R.store((rect.max.x * ppp).round() as i32, Ordering::Relaxed);
        MAX_BTN_B.store((rect.max.y * ppp).round() as i32, Ordering::Relaxed);
        RESIZE_EDGE_PX.store((5.0 * native_ppp).round().max(1.0) as i32, Ordering::Relaxed);
    }
    #[cfg(not(windows))]
    {
        let _ = (rect, ppp, native_ppp);
    }
}

#[cfg(windows)]
pub fn handles_native_resize() -> bool {
    ORIG_WNDPROC.load(Ordering::Acquire) != 0
}

#[cfg(windows)]
fn resize_hit(x: i32, y: i32, width: i32, height: i32, edge: i32) -> Option<u32> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT, HTLEFT, HTRIGHT, HTTOP, HTTOPLEFT, HTTOPRIGHT,
    };
    if !(0..width).contains(&x) || !(0..height).contains(&y) {
        return None;
    }
    let left = x < edge;
    let top = y < edge;
    let right = x >= width - edge;
    let bottom = y >= height - edge;
    match (left, right, top, bottom) {
        (true, _, true, _) => Some(HTTOPLEFT),
        (_, true, true, _) => Some(HTTOPRIGHT),
        (true, _, _, true) => Some(HTBOTTOMLEFT),
        (_, true, _, true) => Some(HTBOTTOMRIGHT),
        (true, _, _, _) => Some(HTLEFT),
        (_, true, _, _) => Some(HTRIGHT),
        (_, _, true, _) => Some(HTTOP),
        (_, _, _, true) => Some(HTBOTTOM),
        _ => None,
    }
}

#[cfg(all(windows, test))]
#[test]
fn dwm_border_colorref_uses_bgr_byte_order() {
    assert_eq!(to_colorref(egui::Color32::from_rgb(0xE0, 0xE3, 0xE8)), 0x00E8_E3E0);
    assert_eq!(to_colorref(egui::Color32::from_rgb(0x38, 0x3E, 0x4A)), 0x004A_3E38);
}

#[cfg(all(windows, test))]
#[test]
fn window_resize_hit_reserves_only_the_edges_and_corners() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT, HTLEFT, HTRIGHT, HTTOP, HTTOPLEFT, HTTOPRIGHT,
    };
    for edge in [5, 8, 10] {
        for (x, y, expected) in [
            (0, 0, HTTOPLEFT), (759, 0, HTTOPRIGHT), (0, 419, HTBOTTOMLEFT), (759, 419, HTBOTTOMRIGHT),
            (400, edge - 1, HTTOP), (400, 420 - edge, HTBOTTOM), (edge - 1, 200, HTLEFT), (760 - edge, 200, HTRIGHT),
        ] {
            assert_eq!(resize_hit(x, y, 760, 420, edge), Some(expected));
        }
        for (x, y) in [(edge, edge), (759 - edge, 419 - edge), (-1, 100), (760, 0)] {
            assert_eq!(resize_hit(x, y, 760, 420, edge), None);
        }
    }
}

#[cfg(test)]
#[test]
fn excel_cell_cursor_bitmap_is_centered_symmetric_and_high_contrast_across_dpi() {
    for scale_pct in [100u32, 125, 150, 175, 200, 300] {
        let bmp = build_excel_cell_cursor_bitmap(scale_pct);
        assert!(matches!(bmp.size, 32 | 48 | 64 | 96 | 128));
        assert_eq!(bmp.hotspot_x, bmp.size / 2);
        assert_eq!(bmp.hotspot_y, bmp.size / 2);
        let px = |x: i32, y: i32| -> [u8; 4] {
            let idx = ((y as u32 * bmp.size + x as u32) * 4) as usize;
            [bmp.bgra[idx], bmp.bgra[idx + 1], bmp.bgra[idx + 2], bmp.bgra[idx + 3]]
        };
        let cx = bmp.hotspot_x as i32;
        let cy = bmp.hotspot_y as i32;
        // Center hotspot is pure opaque white
        assert_eq!(px(cx, cy), [255, 255, 255, 255]);
        // All four outer arm tips are opaque black border
        assert_eq!(px(cx, cy - bmp.cross_half), [0, 0, 0, 255]);
        assert_eq!(px(cx, cy + bmp.cross_half), [0, 0, 0, 255]);
        assert_eq!(px(cx - bmp.cross_half, cy), [0, 0, 0, 255]);
        assert_eq!(px(cx + bmp.cross_half, cy), [0, 0, 0, 255]);
        // Inner arm pixel just inside each tip is opaque white
        let inner = bmp.cross_half - bmp.border;
        assert_eq!(px(cx, cy - inner), [255, 255, 255, 255]);
        assert_eq!(px(cx, cy + inner), [255, 255, 255, 255]);
        assert_eq!(px(cx - inner, cy), [255, 255, 255, 255]);
        assert_eq!(px(cx + inner, cy), [255, 255, 255, 255]);
        // Top-left corner outside the cross is completely transparent
        assert_eq!(px(0, 0), [0, 0, 0, 0]);
        // Inner 90-degree elbow has black border
        assert_eq!(px(cx - bmp.arm_half, cy - bmp.arm_half), [0, 0, 0, 255]);
        assert_eq!(px(cx + bmp.arm_half, cy + bmp.arm_half), [0, 0, 0, 255]);
    }
}

#[cfg(all(windows, test))]
#[test]
fn excel_cell_hcursor_creates_and_destroys_cleanly() {
    use windows_sys::Win32::UI::WindowsAndMessaging::DestroyCursor;
    for scale_pct in [100u32, 150, 200] {
        let handle = create_excel_cell_hcursor(scale_pct).expect("native HCURSOR should build");
        assert!(!handle.is_null());
        unsafe {
            assert_ne!(DestroyCursor(handle), 0);
        }
    }
}

/// 当 Win11 Snap Layout 钩子截获 `HTMAXBUTTON` 上的单击时返回 `true`，交由应用切换最大化状态。
pub fn take_maximize_button_click() -> bool {
    #[cfg(windows)]
    {
        MAX_BTN_CLICK_PENDING.swap(false, Ordering::AcqRel)
    }
    #[cfg(not(windows))]
    {
        false
    }
}

pub fn maximize_button_nc_pressed() -> bool {
    #[cfg(windows)]
    { MAX_BTN_PRESSED.load(Ordering::Relaxed) }
    #[cfg(not(windows))]
    { false }
}

pub fn maximize_button_nc_hovered() -> bool {
    #[cfg(windows)]
    {
        MAX_BTN_HOVERED.load(Ordering::Relaxed)
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// 安装 Win32 窗口过程子类化，启用无边框窗口的 Win11 贴靠布局浮层、最小化 `160×28` 客户区防护，
/// 以及息屏/休眠/锁屏唤醒后的渲染表面自动同步。
pub fn install_snap_layouts(cc: &eframe::CreationContext<'_>) {
    {
        let lock = WAKE_EGUI_CTX.get_or_init(|| Mutex::new(None));
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = Some(cc.egui_ctx.clone());
    }
    #[cfg(any(feature = "wgpu", test))]
    reset_surface_backoff();

    #[cfg(windows)]
    {
        use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
        let Ok(handle) = cc.window_handle() else {
            return;
        };
        let RawWindowHandle::Win32(win32) = handle.as_raw() else {
            return;
        };
        let hwnd = win32.hwnd.get() as windows_sys::Win32::Foundation::HWND;
        if hwnd.is_null() {
            return;
        }
        if SUBCLASSED_HWND.swap(hwnd as isize, Ordering::AcqRel) == hwnd as isize {
            return;
        }
        WINDOW_WAS_MINIMIZED.store(false, Ordering::Release);
        SURFACE_SYNC_POSTED.store(false, Ordering::Release);
        SURFACE_SYNC_REFRESH_FRAME.store(false, Ordering::Release);
        SURFACE_RESYNC_ON_WAKE.store(false, Ordering::Release);
        DISPLAY_WAS_OFF.store(false, Ordering::Release);
        unsafe {
            use windows_sys::Win32::Foundation::RECT;
            use windows_sys::Win32::System::Power::{
                RegisterPowerSettingNotification, UnregisterPowerSettingNotification,
            };
            use windows_sys::Win32::System::RemoteDesktop::{
                WTSRegisterSessionNotification, NOTIFY_FOR_THIS_SESSION,
            };
            use windows_sys::Win32::System::SystemServices::{
                GUID_CONSOLE_DISPLAY_STATE, GUID_MONITOR_POWER_ON, GUID_SESSION_DISPLAY_STATUS,
            };
            use windows_sys::Win32::UI::WindowsAndMessaging::{
                GetClientRect, GetForegroundWindow, GetWindowLongPtrW, IsIconic, SetWindowLongPtrW,
                SetWindowPos, DEVICE_NOTIFY_WINDOW_HANDLE, GWL_STYLE, GWLP_WNDPROC,
                SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
                WS_MAXIMIZEBOX, WS_MINIMIZEBOX,
            };
            let fg = GetForegroundWindow();
            WINDOW_FOCUSED.store(fg.is_null() || fg == hwnd, Ordering::Release);
            // Ensure WS_MAXIMIZEBOX is present so Windows 11 enables Snap Layouts on HTMAXBUTTON
            let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
            let want = style | (WS_MAXIMIZEBOX as isize) | (WS_MINIMIZEBOX as isize);
            if want != style {
                SetWindowLongPtrW(hwnd, GWL_STYLE, want);
                SetWindowPos(
                    hwnd,
                    std::ptr::null_mut(),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                );
            }
            let prev = SetWindowLongPtrW(hwnd, GWLP_WNDPROC, snap_wndproc as *const () as isize);
            ORIG_WNDPROC.store(prev, Ordering::Release);

            if IsIconic(hwnd) == 0 {
                let mut client = RECT::default();
                if GetClientRect(hwnd, &mut client) != 0 {
                    let w = (client.right - client.left).max(0) as u32;
                    let h = (client.bottom - client.top).max(0) as u32;
                    if w > 0 && h > 0 {
                        LAST_DELIVERED_CLIENT_SIZE
                            .store(pack_client_size(w, h), Ordering::Release);
                    }
                }
            }

            // Register all display power-state notifications (Modern Standby, S3, and monitor auto-off -> wake)
            for slot in &POWER_NOTIFY_HANDLES {
                let prev = slot.swap(0, Ordering::AcqRel);
                if prev != 0 {
                    let _ = UnregisterPowerSettingNotification(prev);
                }
            }
            for (slot, guid) in POWER_NOTIFY_HANDLES.iter().zip([
                &GUID_SESSION_DISPLAY_STATUS,
                &GUID_CONSOLE_DISPLAY_STATE,
                &GUID_MONITOR_POWER_ON,
            ]) {
                let h = RegisterPowerSettingNotification(
                    hwnd.cast(),
                    guid,
                    DEVICE_NOTIFY_WINDOW_HANDLE,
                );
                slot.store(h, Ordering::Release);
            }

            // Register lock/unlock & console/RDP reconnect notifications
            let wts_ok = WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION) != 0;
            WTS_SESSION_REGISTERED.store(wts_ok, Ordering::Release);
        }
    }
}

#[cfg(windows)]
unsafe extern "system" fn snap_wndproc(
    hwnd: windows_sys::Win32::Foundation::HWND,
    msg: u32,
    wparam: windows_sys::Win32::Foundation::WPARAM,
    lparam: windows_sys::Win32::Foundation::LPARAM,
) -> windows_sys::Win32::Foundation::LRESULT {
    use windows_sys::Win32::Foundation::{POINT, RECT};
    use windows_sys::Win32::Graphics::Gdi::{InvalidateRect, ScreenToClient};
    use windows_sys::Win32::System::Power::{
        UnregisterPowerSettingNotification, POWERBROADCAST_SETTING,
    };
    use windows_sys::Win32::System::RemoteDesktop::WTSUnRegisterSessionNotification;
    use windows_sys::Win32::System::SystemServices::{
        GUID_CONSOLE_DISPLAY_STATE, GUID_MONITOR_POWER_ON, GUID_SESSION_DISPLAY_STATUS,
    };
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetCapture;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetClientRect, IsIconic, IsWindow, IsWindowVisible, IsZoomed, KillTimer, SetCursor,
        SetWindowPos, HTCLIENT, HTMAXBUTTON, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMECRITICAL,
        PBT_APMRESUMESTANDBY, PBT_APMRESUMESUSPEND, PBT_POWERSETTINGCHANGE, SIZE_MAXIMIZED,
        SIZE_MINIMIZED, SIZE_RESTORED, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
        SWP_NOZORDER, WA_INACTIVE, WM_ACTIVATE, WM_DESTROY, WM_DISPLAYCHANGE, WM_DPICHANGED,
        WM_NCCALCSIZE, WM_NCHITTEST, WM_NCLBUTTONDOWN, WM_NCLBUTTONUP, WM_NCMOUSELEAVE,
        WM_NCMOUSEMOVE, WM_POWERBROADCAST, WM_SETCURSOR, WM_SETTINGCHANGE, WM_SIZE,
        WM_THEMECHANGED, WM_TIMER, WM_WINDOWPOSCHANGED, WM_WTSSESSION_CHANGE, WTS_CONSOLE_CONNECT,
        WTS_REMOTE_CONNECT, WTS_SESSION_UNLOCK,
    };
    const WM_MOUSELEAVE_MSG: u32 = 0x02A3;

    if msg == WM_NCCALCSIZE {
        if let Some(res) = unsafe { apply_minimized_nccalcsize_guard(hwnd, wparam, lparam) } {
            return res;
        }
    } else if msg == WM_SIZE {
        let is_min = wparam == SIZE_MINIMIZED as usize || unsafe { IsIconic(hwnd) } != 0;
        if is_min {
            WINDOW_WAS_MINIMIZED.store(true, Ordering::Release);
            // Force (0, 0) client size into winit on minimize so eframe/wgpu never reconfigures
            // the swapchain to Windows's 160x28 minimized dimensions.
            return unsafe { call_orig_wndproc(hwnd, msg, wparam, 0) };
        }
        let w = (lparam as u32) & 0xFFFF;
        let h = ((lparam as u32) >> 16) & 0xFFFF;
        if w > 0 && h > 0 {
            LAST_DELIVERED_CLIENT_SIZE.store(pack_client_size(w, h), Ordering::Release);
            WM_SIZE_DELIVERED_GEN.fetch_add(1, Ordering::AcqRel);
            WINDOW_WAS_MINIMIZED.store(false, Ordering::Release);
            SURFACE_RESYNC_ON_WAKE.store(false, Ordering::Release);
            #[cfg(any(feature = "wgpu", test))]
            reset_surface_backoff();
        }
    } else if msg == WM_WINDOWPOSCHANGED {
        let res = unsafe { call_orig_wndproc(hwnd, msg, wparam, lparam) };
        if unsafe { IsIconic(hwnd) == 0 && IsWindowVisible(hwnd) != 0 } {
            let mut client = RECT::default();
            if unsafe { GetClientRect(hwnd, &mut client) } != 0 {
                let w = (client.right - client.left).max(0) as u32;
                let h = (client.bottom - client.top).max(0) as u32;
                let last = LAST_DELIVERED_CLIENT_SIZE.load(Ordering::Acquire);
                if w > 0 && h > 0 && last != 0 && last != pack_client_size(w, h) {
                    schedule_surface_resync_internal(hwnd, false);
                }
            }
        }
        return res;
    } else if msg == WM_DISPLAYCHANGE || msg == WM_DPICHANGED {
        #[cfg(any(feature = "wgpu", test))]
        reset_surface_backoff();
        if unsafe { IsIconic(hwnd) == 0 && IsWindowVisible(hwnd) != 0 } {
            schedule_wake_resync_with_followup(hwnd);
        } else {
            SURFACE_RESYNC_ON_WAKE.store(true, Ordering::Release);
        }
    } else if msg == WM_POWERBROADCAST {
        let event = wparam as u32;
        if matches!(
            event,
            PBT_APMRESUMEAUTOMATIC
                | PBT_APMRESUMESUSPEND
                | PBT_APMRESUMESTANDBY
                | PBT_APMRESUMECRITICAL
        ) {
            DISPLAY_WAS_OFF.store(false, Ordering::Release);
            #[cfg(any(feature = "wgpu", test))]
            reset_surface_backoff();
            if unsafe { IsIconic(hwnd) == 0 && IsWindowVisible(hwnd) != 0 } {
                schedule_wake_resync_with_followup(hwnd);
            } else {
                SURFACE_RESYNC_ON_WAKE.store(true, Ordering::Release);
            }
        } else if event == PBT_POWERSETTINGCHANGE && lparam != 0 {
            let pbs = unsafe { &*(lparam as *const POWERBROADCAST_SETTING) };
            let is_display_guid = guid_eq(&pbs.PowerSetting, &GUID_SESSION_DISPLAY_STATUS)
                || guid_eq(&pbs.PowerSetting, &GUID_CONSOLE_DISPLAY_STATE)
                || guid_eq(&pbs.PowerSetting, &GUID_MONITOR_POWER_ON);
            if is_display_guid && pbs.DataLength >= 1 {
                let state = pbs.Data[0];
                if state == 0 {
                    DISPLAY_WAS_OFF.store(true, Ordering::Release);
                } else if state == 1
                    && (DISPLAY_WAS_OFF.swap(false, Ordering::AcqRel)
                        || SURFACE_RESYNC_ON_WAKE.swap(false, Ordering::AcqRel))
                {
                    #[cfg(any(feature = "wgpu", test))]
                    reset_surface_backoff();
                    if unsafe { IsIconic(hwnd) == 0 && IsWindowVisible(hwnd) != 0 } {
                        schedule_wake_resync_with_followup(hwnd);
                    } else {
                        SURFACE_RESYNC_ON_WAKE.store(true, Ordering::Release);
                    }
                }
            }
        }
    } else if msg == WM_WTSSESSION_CHANGE {
        let event = wparam as u32;
        if matches!(
            event,
            WTS_SESSION_UNLOCK | WTS_CONSOLE_CONNECT | WTS_REMOTE_CONNECT
        ) {
            DISPLAY_WAS_OFF.store(false, Ordering::Release);
            #[cfg(any(feature = "wgpu", test))]
            reset_surface_backoff();
            if unsafe { IsIconic(hwnd) == 0 && IsWindowVisible(hwnd) != 0 } {
                schedule_wake_resync_with_followup(hwnd);
            } else {
                SURFACE_RESYNC_ON_WAKE.store(true, Ordering::Release);
            }
        }
    } else if msg == WM_SETTINGCHANGE || msg == WM_THEMECHANGED {
        invalidate_system_theme_cache();
        request_egui_repaint(Duration::ZERO);
    } else if msg == WM_ACTIVATE {
        let active_kind = (wparam & 0xFFFF) as u32;
        let minimized = ((wparam >> 16) & 0xFFFF) != 0;
        let is_active = active_kind != WA_INACTIVE && !minimized && unsafe { IsIconic(hwnd) == 0 };
        let prev_focused = WINDOW_FOCUSED.swap(is_active, Ordering::AcqRel);
        apply_dwm_border_for_focus(hwnd, is_active);
        if prev_focused != is_active {
            request_egui_repaint(Duration::ZERO);
        }
        if is_active {
            invalidate_system_theme_cache();
            let need_wake = SURFACE_RESYNC_ON_WAKE.swap(false, Ordering::AcqRel)
                | DISPLAY_WAS_OFF.swap(false, Ordering::AcqRel);
            let mut client = RECT::default();
            let size_drift = if unsafe { GetClientRect(hwnd, &mut client) } != 0 {
                let w = (client.right - client.left).max(0) as u32;
                let h = (client.bottom - client.top).max(0) as u32;
                let last = LAST_DELIVERED_CLIENT_SIZE.load(Ordering::Acquire);
                w > 0 && h > 0 && last != 0 && last != pack_client_size(w, h)
            } else {
                false
            };
            if need_wake {
                #[cfg(any(feature = "wgpu", test))]
                reset_surface_backoff();
                schedule_wake_resync_with_followup(hwnd);
            } else if size_drift {
                schedule_surface_resync_internal(hwnd, false);
            }
        }
    } else if msg == WM_TIMER && wparam == TIMER_ID_POST_WAKE_RESYNC {
        unsafe {
            let _ = KillTimer(hwnd, TIMER_ID_POST_WAKE_RESYNC);
        }
        if unsafe { IsWindow(hwnd) != 0 && IsWindowVisible(hwnd) != 0 && IsIconic(hwnd) == 0 } {
            schedule_surface_resync_internal(hwnd, true);
        } else {
            SURFACE_RESYNC_ON_WAKE.store(true, Ordering::Release);
        }
        return 0;
    } else if msg == WM_APP_SYNC_SURFACE {
        SURFACE_SYNC_POSTED.store(false, Ordering::Release);
        let refresh_frame = SURFACE_SYNC_REFRESH_FRAME.swap(false, Ordering::AcqRel);
        if unsafe { IsWindow(hwnd) == 0 || IsWindowVisible(hwnd) == 0 || IsIconic(hwnd) != 0 } {
            SURFACE_RESYNC_ON_WAKE.store(true, Ordering::Release);
            return 0;
        }
        let gen_before = WM_SIZE_DELIVERED_GEN.load(Ordering::Acquire);
        if refresh_frame && unsafe { IsZoomed(hwnd) != 0 } {
            unsafe {
                SetWindowPos(
                    hwnd,
                    std::ptr::null_mut(),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                );
            }
        }
        let mut client = RECT::default();
        if unsafe { GetClientRect(hwnd, &mut client) } != 0 {
            let w = (client.right - client.left).max(0) as u32;
            let h = (client.bottom - client.top).max(0) as u32;
            if w > 0 && h > 0 {
                let packed = pack_client_size(w, h);
                let gen_after = WM_SIZE_DELIVERED_GEN.load(Ordering::Acquire);
                let size_changed = packed != LAST_DELIVERED_CLIENT_SIZE.load(Ordering::Acquire);
                if gen_after == gen_before || size_changed {
                    LAST_DELIVERED_CLIENT_SIZE.store(packed, Ordering::Release);
                    WM_SIZE_DELIVERED_GEN.fetch_add(1, Ordering::AcqRel);
                    let size_type = if unsafe { IsZoomed(hwnd) != 0 } {
                        SIZE_MAXIMIZED
                    } else {
                        SIZE_RESTORED
                    };
                    let lp = (((h.min(0xFFFF)) << 16) | (w.min(0xFFFF))) as isize;
                    let _ = unsafe { call_orig_wndproc(hwnd, WM_SIZE, size_type as usize, lp) };
                }
                unsafe {
                    let _ = InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                request_egui_repaint(Duration::ZERO);
            }
        }
        return 0;
    } else if msg == WM_DESTROY {
        unsafe {
            let _ = KillTimer(hwnd, TIMER_ID_POST_WAKE_RESYNC);
        }
        for slot in &POWER_NOTIFY_HANDLES {
            let power = slot.swap(0, Ordering::AcqRel);
            if power != 0 {
                unsafe {
                    let _ = UnregisterPowerSettingNotification(power);
                }
            }
        }
        if WTS_SESSION_REGISTERED.swap(false, Ordering::AcqRel) {
            unsafe {
                let _ = WTSUnRegisterSessionNotification(hwnd);
            }
        }
        let _ = SUBCLASSED_HWND.compare_exchange(
            hwnd as isize,
            0,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        LAST_DELIVERED_CLIENT_SIZE.store(0, Ordering::Release);
        SURFACE_SYNC_POSTED.store(false, Ordering::Release);
        SURFACE_SYNC_REFRESH_FRAME.store(false, Ordering::Release);
        SURFACE_RESYNC_ON_WAKE.store(false, Ordering::Release);
        DISPLAY_WAS_OFF.store(false, Ordering::Release);
        CELL_CURSOR_ACTIVE.store(false, Ordering::Release);
        WINDOW_FOCUSED.store(true, Ordering::Release);
        FRAME_THEME_CONFIGURED.store(false, Ordering::Release);
        MICA_ACTIVE.store(false, Ordering::Release);
        DWM_FRAME_EXTENDED.store(false, Ordering::Release);
        if let Some(lock) = WAKE_EGUI_CTX.get() {
            *lock.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
    } else if msg == WM_NCHITTEST {
        let mut pt = POINT {
            x: (lparam & 0xFFFF) as i16 as i32,
            y: ((lparam >> 16) & 0xFFFF) as i16 as i32,
        };
        if unsafe { ScreenToClient(hwnd, &mut pt) } != 0 {
            let mut client = RECT::default();
            if unsafe { IsZoomed(hwnd) } == 0 && unsafe { GetClientRect(hwnd, &mut client) } != 0 {
                if let Some(hit) = resize_hit(pt.x, pt.y, client.right, client.bottom, RESIZE_EDGE_PX.load(Ordering::Relaxed)) {
                    MAX_BTN_HOVERED.store(false, Ordering::Relaxed);
                    return hit as isize;
                }
            }
            let l = MAX_BTN_L.load(Ordering::Relaxed);
            let r = MAX_BTN_R.load(Ordering::Relaxed);
            let t = MAX_BTN_T.load(Ordering::Relaxed);
            let b = MAX_BTN_B.load(Ordering::Relaxed);
            if l >= 0 && (l..r).contains(&pt.x) && (t..b).contains(&pt.y) {
                MAX_BTN_HOVERED.store(true, Ordering::Relaxed);
                return HTMAXBUTTON as isize;
            }
        }
        MAX_BTN_HOVERED.store(false, Ordering::Relaxed);
    } else if msg == WM_SETCURSOR {
        let hit_code = (lparam & 0xFFFF) as u16 as u32;
        if hit_code == HTCLIENT && CELL_CURSOR_ACTIVE.load(Ordering::Acquire) {
            if let Some(hcursor) = cached_excel_cell_hcursor() {
                unsafe { SetCursor(hcursor) };
                return 1;
            }
        }
    } else if msg == WM_APP_SYNC_CELL_CURSOR {
        if CELL_CURSOR_ACTIVE.load(Ordering::Acquire) && cursor_eligible_for_cell_sync(hwnd) {
            if let Some(hcursor) = cached_excel_cell_hcursor() {
                unsafe { SetCursor(hcursor) };
            }
        }
        return 0;
    } else if msg == WM_MOUSELEAVE_MSG {
        if unsafe { GetCapture() } != hwnd {
            CELL_CURSOR_ACTIVE.store(false, Ordering::Release);
        }
    } else if msg == WM_NCMOUSEMOVE && wparam == HTMAXBUTTON as usize {
        MAX_BTN_HOVERED.store(true, Ordering::Relaxed);
        return 0;
    } else if msg == WM_NCMOUSELEAVE {
        MAX_BTN_HOVERED.store(false, Ordering::Relaxed);
        MAX_BTN_PRESSED.store(false, Ordering::Relaxed);
    } else if msg == WM_NCLBUTTONDOWN && wparam == HTMAXBUTTON as usize {
        MAX_BTN_PRESSED.store(true, Ordering::Relaxed);
        return 0;
    } else if msg == WM_NCLBUTTONUP && wparam == HTMAXBUTTON as usize {
        if MAX_BTN_PRESSED.swap(false, Ordering::AcqRel) {
            MAX_BTN_CLICK_PENDING.store(true, Ordering::Release);
        }
        return 0;
    }

    unsafe { call_orig_wndproc(hwnd, msg, wparam, lparam) }
}

/// 快速枚举本机可用打印机（Windows 下直接调用 `winspool.drv` 的 `EnumPrintersW` + `GetDefaultPrinterW`，
/// 避免阻塞界面线程启动 PowerShell）。返回 `(所有打印机名称, 默认打印机名称)`。
pub fn enumerate_printers_fast() -> (Vec<String>, String) {
    #[cfg(windows)]
    {
        #[repr(C)]
        struct PrinterInfo4W {
            p_printer_name: *const u16,
            p_server_name: *const u16,
            attributes: u32,
        }
        #[link(name = "winspool")]
        unsafe extern "system" {
            fn EnumPrintersW(
                flags: u32,
                name: *const u16,
                level: u32,
                p_printer_enum: *mut u8,
                cb_buf: u32,
                pcb_needed: *mut u32,
                pc_returned: *mut u32,
            ) -> i32;
            fn GetDefaultPrinterW(psz_buffer: *mut u16, pcch_buffer: *mut u32) -> i32;
        }
        const PRINTER_ENUM_LOCAL: u32 = 0x0000_0002;
        const PRINTER_ENUM_CONNECTIONS: u32 = 0x0000_0004;

        let mut default_name = String::new();
        let mut def_len: u32 = 0;
        unsafe {
            let _ = GetDefaultPrinterW(std::ptr::null_mut(), &mut def_len);
            if def_len > 1 && def_len < 4096 {
                let mut buf = vec![0u16; def_len as usize];
                if GetDefaultPrinterW(buf.as_mut_ptr(), &mut def_len) != 0 {
                    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
                    default_name = String::from_utf16_lossy(&buf[..end]);
                }
            }
        }

        let mut needed: u32 = 0;
        let mut returned: u32 = 0;
        let flags = PRINTER_ENUM_LOCAL | PRINTER_ENUM_CONNECTIONS;
        unsafe {
            let _ = EnumPrintersW(
                flags,
                std::ptr::null(),
                4,
                std::ptr::null_mut(),
                0,
                &mut needed,
                &mut returned,
            );
        }
        let mut list = Vec::new();
        if needed > 0 && needed < 16 * 1024 * 1024 {
            let mut raw = vec![0u8; needed as usize];
            let ok = unsafe {
                EnumPrintersW(
                    flags,
                    std::ptr::null(),
                    4,
                    raw.as_mut_ptr(),
                    needed,
                    &mut needed,
                    &mut returned,
                )
            };
            if ok != 0 && returned > 0 {
                let infos = raw.as_ptr() as *const PrinterInfo4W;
                for i in 0..returned as usize {
                    let ptr = unsafe { (*infos.add(i)).p_printer_name };
                    if !ptr.is_null() {
                        let mut len = 0usize;
                        while unsafe { *ptr.add(len) } != 0 && len < 1024 {
                            len += 1;
                        }
                        let s = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(ptr, len) });
                        if !s.is_empty() && !list.contains(&s) {
                            list.push(s);
                        }
                    }
                }
            }
        }
        if !default_name.is_empty() && !list.contains(&default_name) {
            list.insert(0, default_name.clone());
        } else if default_name.is_empty()
            && let Some(first) = list.first()
        {
            default_name = first.clone();
        }
        return (list, default_name);
    }
    #[cfg(not(windows))]
    {
        (Vec::new(), String::new())
    }
}

#[cfg(test)]
mod surface_recovery_tests {
    use super::*;

    #[test]
    fn minimized_nccalcsize_rect_detection_matches_only_windows_iconic_sentinel() {
        assert!(is_minimized_nccalcsize_rect(-32_000, -32_000, -31_840, -31_972));
        assert!(is_minimized_nccalcsize_rect(-32_000, -32_000, -31_840, -31_969));
        assert!(!is_minimized_nccalcsize_rect(0, 0, 1920, 1080));
        assert!(!is_minimized_nccalcsize_rect(-2560, 0, 0, 1440));
        assert!(!is_minimized_nccalcsize_rect(-3840, -2160, 0, 0));
        assert!(!is_minimized_nccalcsize_rect(100, 100, 260, 128));
        assert!(is_suspicious_maximized_client(160, 28));
        assert!(!is_suspicious_maximized_client(1860, 1080));
        assert!(!is_suspicious_maximized_client(760, 420));
    }

    #[test]
    fn surface_error_recovery_handles_minimized_mismatch_and_backoff() {
        let attempt0 = BackoffDecision::Attempt {
            attempt: 0,
            cooldown: Duration::ZERO,
        };
        let attempt1 = BackoffDecision::Attempt {
            attempt: 1,
            cooldown: Duration::ZERO,
        };
        let attempt2 = BackoffDecision::Attempt {
            attempt: 2,
            cooldown: Duration::from_millis(150),
        };
        let attempt4 = BackoffDecision::Attempt {
            attempt: 4,
            cooldown: Duration::from_millis(1500),
        };

        // Minimized window must never recreate swapchain (prevents Vulkan 0x0 configure crash)
        // and instead defers resync until wake/restore.
        for kind in [
            SurfaceErrorKind::Outdated,
            SurfaceErrorKind::Lost,
            SurfaceErrorKind::Timeout,
            SurfaceErrorKind::Other,
        ] {
            let min_plan = decide_surface_error_recovery(
                kind,
                SurfaceWindowState::MinimizedOrHidden,
                attempt0,
            );
            assert!(!min_plan.recreate_immediately);
            assert!(!min_plan.post_size_resync);
            assert!(min_plan.mark_resync_on_wake);
            assert_eq!(min_plan.request_repaint_delay, None);
        }

        // Presentable window with drifted client rect resyncs size via WM_APP_SYNC_SURFACE
        // first, and escalates to immediate recreation too if drift persists on attempt >= 1.
        let drift_outdated = decide_surface_error_recovery(
            SurfaceErrorKind::Outdated,
            SurfaceWindowState::PresentableSizeMismatch,
            attempt0,
        );
        assert!(!drift_outdated.recreate_immediately);
        assert!(drift_outdated.post_size_resync);
        assert!(!drift_outdated.mark_resync_on_wake);
        assert_eq!(drift_outdated.request_repaint_delay, Some(Duration::ZERO));

        let drift_escalated = decide_surface_error_recovery(
            SurfaceErrorKind::Outdated,
            SurfaceWindowState::PresentableSizeMismatch,
            attempt1,
        );
        assert!(drift_escalated.recreate_immediately);
        assert!(drift_escalated.post_size_resync);

        // Presentable window with matched dimensions recovers immediately via RecreateSurface,
        // escalates to also post WM_SIZE on attempt >= 1, and NEVER drops retries during cooldown.
        for kind in [SurfaceErrorKind::Outdated, SurfaceErrorKind::Lost] {
            let matched0 = decide_surface_error_recovery(
                kind,
                SurfaceWindowState::PresentableSizeMatched,
                attempt0,
            );
            assert!(matched0.recreate_immediately);
            assert!(!matched0.post_size_resync);
            assert_eq!(matched0.request_repaint_delay, Some(Duration::ZERO));

            let matched1 = decide_surface_error_recovery(
                kind,
                SurfaceWindowState::PresentableSizeMatched,
                attempt1,
            );
            assert!(matched1.recreate_immediately);
            assert!(matched1.post_size_resync);
            assert_eq!(matched1.request_repaint_delay, Some(Duration::ZERO));

            let cooldown = decide_surface_error_recovery(
                kind,
                SurfaceWindowState::PresentableSizeMatched,
                BackoffDecision::Cooldown {
                    wait: Duration::from_millis(120),
                    streak: 2,
                },
            );
            assert!(!cooldown.recreate_immediately);
            assert!(!cooldown.post_size_resync);
            assert_eq!(
                cooldown.request_repaint_delay,
                Some(Duration::from_millis(120))
            );
        }

        // Timeout: attempt 0 skips gently (100ms); persistent Timeout (attempt >= 1, e.g. after
        // display wake when vkAcquireNextImageKHR stalls for 1s repeatedly) escalates to
        // RecreateSurface and then WM_SIZE resync; cooldown still schedules the next retry.
        let timeout0 = decide_surface_error_recovery(
            SurfaceErrorKind::Timeout,
            SurfaceWindowState::PresentableSizeMatched,
            attempt0,
        );
        assert!(!timeout0.recreate_immediately);
        assert!(!timeout0.post_size_resync);
        assert_eq!(timeout0.request_repaint_delay, Some(Duration::from_millis(100)));

        let timeout1 = decide_surface_error_recovery(
            SurfaceErrorKind::Timeout,
            SurfaceWindowState::PresentableSizeMatched,
            attempt1,
        );
        assert!(timeout1.recreate_immediately);
        assert!(!timeout1.post_size_resync);
        assert_eq!(timeout1.request_repaint_delay, Some(Duration::ZERO));

        let timeout2 = decide_surface_error_recovery(
            SurfaceErrorKind::Timeout,
            SurfaceWindowState::PresentableSizeMatched,
            attempt2,
        );
        assert!(timeout2.recreate_immediately);
        assert!(timeout2.post_size_resync);
        assert_eq!(timeout2.request_repaint_delay, Some(Duration::ZERO));

        let timeout_drift = decide_surface_error_recovery(
            SurfaceErrorKind::Timeout,
            SurfaceWindowState::PresentableSizeMismatch,
            attempt0,
        );
        assert!(timeout_drift.post_size_resync);
        assert_eq!(timeout_drift.request_repaint_delay, Some(Duration::ZERO));

        let timeout_cooldown = decide_surface_error_recovery(
            SurfaceErrorKind::Timeout,
            SurfaceWindowState::PresentableSizeMatched,
            BackoffDecision::Cooldown {
                wait: Duration::from_millis(5),
                streak: 2,
            },
        );
        assert!(!timeout_cooldown.recreate_immediately);
        assert_eq!(
            timeout_cooldown.request_repaint_delay,
            Some(Duration::from_millis(16))
        );

        // Unknown window state (e.g. non-Windows or pre-subclass) still recovers via RecreateSurface.
        let unknown = decide_surface_error_recovery(
            SurfaceErrorKind::Outdated,
            SurfaceWindowState::Unknown,
            attempt0,
        );
        assert!(unknown.recreate_immediately);
        assert_eq!(unknown.request_repaint_delay, Some(Duration::ZERO));

        // SurfaceError::Other (e.g. NotConfigured/Unknown after transient mid-wake configure failure)
        // performs bounded recovery attempts and stops after 4 consecutive failures.
        let other0 = decide_surface_error_recovery(
            SurfaceErrorKind::Other,
            SurfaceWindowState::PresentableSizeMatched,
            attempt0,
        );
        assert!(other0.recreate_immediately);
        assert!(!other0.post_size_resync);
        assert_eq!(other0.request_repaint_delay, Some(Duration::ZERO));

        let other1 = decide_surface_error_recovery(
            SurfaceErrorKind::Other,
            SurfaceWindowState::PresentableSizeMatched,
            attempt1,
        );
        assert!(other1.recreate_immediately);
        assert!(other1.post_size_resync);
        assert_eq!(other1.request_repaint_delay, Some(Duration::from_millis(150)));

        assert_eq!(
            decide_surface_error_recovery(
                SurfaceErrorKind::Other,
                SurfaceWindowState::PresentableSizeMatched,
                attempt4,
            ),
            SurfaceRecoveryPlan::NONE
        );
        assert_eq!(
            decide_surface_error_recovery(
                SurfaceErrorKind::Other,
                SurfaceWindowState::PresentableSizeMatched,
                BackoffDecision::Cooldown {
                    wait: Duration::from_millis(500),
                    streak: 4,
                },
            ),
            SurfaceRecoveryPlan::NONE
        );

        // OutOfMemory never spins.
        assert_eq!(
            decide_surface_error_recovery(
                SurfaceErrorKind::OutOfMemory,
                SurfaceWindowState::PresentableSizeMatched,
                attempt0,
            ),
            SurfaceRecoveryPlan::NONE
        );

        // Backoff: 2 immediate attempts, then exponential cooldowns returning remaining wait,
        // quiet-window reset, and two-healthy-presents reset (single present does not reset).
        let mut backoff = SurfaceRecoveryBackoff::default();
        let t0 = Instant::now();
        assert_eq!(
            backoff.poll(t0),
            BackoffDecision::Attempt {
                attempt: 0,
                cooldown: Duration::ZERO,
            }
        );
        assert_eq!(
            backoff.poll(t0),
            BackoffDecision::Attempt {
                attempt: 1,
                cooldown: Duration::ZERO,
            }
        );
        assert_eq!(
            backoff.poll(t0 + Duration::from_millis(50)),
            BackoffDecision::Cooldown {
                wait: Duration::from_millis(100),
                streak: 2,
            }
        );
        assert_eq!(
            backoff.poll(t0 + Duration::from_millis(150)),
            BackoffDecision::Attempt {
                attempt: 2,
                cooldown: Duration::from_millis(150),
            }
        );
        assert_eq!(
            backoff.poll(t0 + Duration::from_millis(400)),
            BackoffDecision::Cooldown {
                wait: Duration::from_millis(250),
                streak: 3,
            }
        );
        assert_eq!(
            backoff.poll(t0 + Duration::from_millis(650)),
            BackoffDecision::Attempt {
                attempt: 3,
                cooldown: Duration::from_millis(500),
            }
        );
        // Single healthy present followed by another error must not reset streak.
        backoff.note_present_ok();
        assert_eq!(
            backoff.poll(t0 + Duration::from_millis(700)),
            BackoffDecision::Cooldown {
                wait: Duration::from_millis(1450),
                streak: 4,
            }
        );
        // Two consecutive healthy presents clear the backoff streak cleanly.
        backoff.note_present_ok();
        backoff.note_present_ok();
        assert_eq!(
            backoff.poll(t0 + Duration::from_millis(710)),
            BackoffDecision::Attempt {
                attempt: 0,
                cooldown: Duration::ZERO,
            }
        );
        // After quiet window, streak resets to immediate recovery.
        assert_eq!(
            backoff.poll(t0 + Duration::from_secs(4)),
            BackoffDecision::Attempt {
                attempt: 0,
                cooldown: Duration::ZERO,
            }
        );
        backoff.reset();
        assert_eq!(
            backoff.poll(t0),
            BackoffDecision::Attempt {
                attempt: 0,
                cooldown: Duration::ZERO,
            }
        );

        // Diagnostic logging is rate-limited to at most once per 30 seconds.
        let mut last_log = None;
        assert!(should_emit_surface_diag_log(&mut last_log, t0));
        assert!(!should_emit_surface_diag_log(
            &mut last_log,
            t0 + Duration::from_secs(10)
        ));
        assert!(!should_emit_surface_diag_log(
            &mut last_log,
            t0 + Duration::from_secs(29)
        ));
        assert!(should_emit_surface_diag_log(
            &mut last_log,
            t0 + Duration::from_secs(30)
        ));

        // Exercise public hooks cleanly in both glow and wgpu builds.
        fn noop_diag(_detail: &str) {}
        install_surface_diag_logger(noop_diag);
        note_wgpu_surface_present_ok();
    }

    #[cfg(windows)]
    #[test]
    fn borderless_minimize_guard_collapses_minimized_client_rect_and_restores_cleanly() {
        use std::sync::atomic::AtomicBool;
        use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
        use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, IsIconic,
            RegisterClassW, SetWindowLongPtrW, ShowWindow, UnregisterClassW, GWLP_USERDATA,
            NCCALCSIZE_PARAMS, SIZE_MINIMIZED, SW_SHOWMINNOACTIVE, SW_SHOWNOACTIVATE,
            WM_NCCALCSIZE, WM_SIZE, WNDCLASSW, WS_EX_NOACTIVATE, WS_OVERLAPPEDWINDOW,
        };

        struct ProbeState {
            guard_enabled: AtomicBool,
            min_wm_sizes: Mutex<Vec<(u32, u32)>>,
        }

        unsafe extern "system" fn probe_wndproc(
            hwnd: HWND,
            msg: u32,
            wparam: WPARAM,
            lparam: LPARAM,
        ) -> LRESULT {
            let ptr = unsafe {
                windows_sys::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(hwnd, GWLP_USERDATA)
            } as *const ProbeState;
            let guarded = !ptr.is_null() && unsafe { (*ptr).guard_enabled.load(Ordering::Acquire) };

            if msg == WM_NCCALCSIZE {
                if guarded {
                    if let Some(res) = unsafe { apply_minimized_nccalcsize_guard(hwnd, wparam, lparam) } {
                        return res;
                    }
                }
                // Mimic winit 0.30 borderless WM_NCCALCSIZE behavior when !MARKER_DECORATIONS:
                if wparam != 0 && lparam != 0 {
                    let params = unsafe { &mut *(lparam as *mut NCCALCSIZE_PARAMS) };
                    params.rgrc[0].top += 1;
                    params.rgrc[0].bottom += 1;
                    return 0;
                }
            } else if msg == WM_SIZE {
                let effective_lp = if guarded && (wparam == SIZE_MINIMIZED as usize || unsafe { IsIconic(hwnd) } != 0) {
                    0
                } else {
                    lparam
                };
                if !ptr.is_null() && wparam == SIZE_MINIMIZED as usize {
                    let w = (effective_lp as u32) & 0xFFFF;
                    let h = ((effective_lp as u32) >> 16) & 0xFFFF;
                    unsafe { (*ptr).min_wm_sizes.lock().unwrap().push((w, h)) };
                }
                return 0;
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }

        let class_name: Vec<u16> = format!(
            "CellanMinGuardTest_{}\0",
            std::process::id()
        )
        .encode_utf16()
        .collect();
        let hinstance = unsafe { GetModuleHandleW(std::ptr::null()) };
        let wc = WNDCLASSW {
            lpfnWndProc: Some(probe_wndproc),
            hInstance: hinstance,
            lpszClassName: class_name.as_ptr(),
            ..unsafe { std::mem::zeroed() }
        };
        let atom = unsafe { RegisterClassW(&wc) };
        assert_ne!(atom, 0, "RegisterClassW failed");

        let state = Box::new(ProbeState {
            guard_enabled: AtomicBool::new(false),
            min_wm_sizes: Mutex::new(Vec::new()),
        });
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE,
                class_name.as_ptr(),
                class_name.as_ptr(),
                WS_OVERLAPPEDWINDOW,
                100,
                100,
                800,
                500,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                hinstance,
                std::ptr::null(),
            )
        };
        assert!(!hwnd.is_null(), "CreateWindowExW failed");
        unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, &*state as *const ProbeState as isize) };

        let client_size = |hwnd: HWND| -> (i32, i32) {
            let mut r = RECT::default();
            assert_ne!(unsafe { GetClientRect(hwnd, &mut r) }, 0);
            (r.right - r.left, r.bottom - r.top)
        };

        // Phase 1: Confirm that without the guard, minimizing a borderless window reproduces
        // Windows's non-zero minimized client rect (typically 160x28).
        unsafe {
            ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            ShowWindow(hwnd, SW_SHOWMINNOACTIVE);
        }
        assert_ne!(unsafe { IsIconic(hwnd) }, 0);
        let unguarded_client = client_size(hwnd);
        assert!(
            unguarded_client.0 > 0 && unguarded_client.1 > 0,
            "expected unguarded borderless minimize to leak non-zero client rect (e.g. 160x28), got {unguarded_client:?}"
        );

        // Phase 2: Restore, enable our production guard, minimize again -> client rect & WM_SIZE must be (0, 0).
        unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
        assert_eq!(unsafe { IsIconic(hwnd) }, 0);
        state.min_wm_sizes.lock().unwrap().clear();
        state.guard_enabled.store(true, Ordering::Release);

        unsafe { ShowWindow(hwnd, SW_SHOWMINNOACTIVE) };
        assert_ne!(unsafe { IsIconic(hwnd) }, 0);
        assert_eq!(
            client_size(hwnd),
            (0, 0),
            "guarded borderless minimize must collapse client rect to (0, 0)"
        );
        let min_sizes = state.min_wm_sizes.lock().unwrap().clone();
        assert!(
            !min_sizes.is_empty() && min_sizes.iter().all(|&(w, h)| w == 0 && h == 0),
            "guarded WM_SIZE(SIZE_MINIMIZED) must only deliver (0, 0), got {min_sizes:?}"
        );

        // Phase 3: Restore again -> client rect returns to normal 800x500 cleanly.
        unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
        assert_eq!(unsafe { IsIconic(hwnd) }, 0);
        assert_eq!(client_size(hwnd), (800, 500));

        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            DestroyWindow(hwnd);
            UnregisterClassW(class_name.as_ptr(), hinstance);
        }
    }

    #[cfg(windows)]
    static SNAP_WNDPROC_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[cfg(windows)]
    #[test]
    fn snap_wndproc_resyncs_surface_on_display_wake_unlock_and_silent_drift() {
        let _guard = SNAP_WNDPROC_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        use std::sync::atomic::AtomicUsize;
        use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
        use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows_sys::Win32::System::Power::POWERBROADCAST_SETTING;
        use windows_sys::Win32::System::SystemServices::GUID_SESSION_DISPLAY_STATUS;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, PeekMessageW,
            RegisterClassW, SendMessageW, SetWindowLongPtrW, ShowWindow, UnregisterClassW,
            GWLP_USERDATA, GWLP_WNDPROC, MSG, NCCALCSIZE_PARAMS, PBT_POWERSETTINGCHANGE,
            PM_REMOVE, SIZE_MINIMIZED, SW_SHOWMINNOACTIVE, SW_SHOWNOACTIVATE, WA_ACTIVE,
            WM_ACTIVATE, WM_DISPLAYCHANGE, WM_NCCALCSIZE, WM_POWERBROADCAST, WM_SIZE, WM_TIMER,
            WM_WTSSESSION_CHANGE, WNDCLASSW, WS_EX_NOACTIVATE, WS_OVERLAPPEDWINDOW,
            WTS_SESSION_UNLOCK,
        };

        struct BaseLog {
            sizes: Mutex<Vec<(usize, u32, u32)>>,
        }

        unsafe extern "system" fn base_wndproc(
            hwnd: HWND,
            msg: u32,
            wparam: WPARAM,
            lparam: LPARAM,
        ) -> LRESULT {
            if msg == WM_NCCALCSIZE && wparam != 0 && lparam != 0 {
                let params = unsafe { &mut *(lparam as *mut NCCALCSIZE_PARAMS) };
                params.rgrc[0].top += 1;
                params.rgrc[0].bottom += 1;
                return 0;
            }
            if msg == WM_SIZE {
                let ptr = unsafe {
                    windows_sys::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(
                        hwnd,
                        GWLP_USERDATA,
                    )
                } as *const BaseLog;
                if !ptr.is_null() {
                    let w = (lparam as u32) & 0xFFFF;
                    let h = ((lparam as u32) >> 16) & 0xFFFF;
                    unsafe { (*ptr).sizes.lock().unwrap().push((wparam, w, h)) };
                }
                return 0;
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }

        static NEXT_ID: AtomicUsize = AtomicUsize::new(1);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let class_name: Vec<u16> = format!("CellanSnapWakeTest_{}_{}\0", std::process::id(), id)
            .encode_utf16()
            .collect();
        let hinstance = unsafe { GetModuleHandleW(std::ptr::null()) };
        let wc = WNDCLASSW {
            lpfnWndProc: Some(base_wndproc),
            hInstance: hinstance,
            lpszClassName: class_name.as_ptr(),
            ..unsafe { std::mem::zeroed() }
        };
        assert_ne!(unsafe { RegisterClassW(&wc) }, 0);

        let log = Box::new(BaseLog {
            sizes: Mutex::new(Vec::new()),
        });
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE,
                class_name.as_ptr(),
                class_name.as_ptr(),
                WS_OVERLAPPEDWINDOW,
                120,
                120,
                800,
                500,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                hinstance,
                std::ptr::null(),
            )
        };
        assert!(!hwnd.is_null());

        struct Cleanup {
            hwnd: HWND,
            class_name: Vec<u16>,
            hinstance: windows_sys::Win32::Foundation::HMODULE,
        }
        impl Drop for Cleanup {
            fn drop(&mut self) {
                unsafe {
                    SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
                    DestroyWindow(self.hwnd);
                    UnregisterClassW(self.class_name.as_ptr(), self.hinstance);
                }
                ORIG_WNDPROC.store(0, Ordering::Release);
                SUBCLASSED_HWND.store(0, Ordering::Release);
                LAST_DELIVERED_CLIENT_SIZE.store(0, Ordering::Release);
                WINDOW_WAS_MINIMIZED.store(false, Ordering::Release);
                SURFACE_SYNC_POSTED.store(false, Ordering::Release);
                SURFACE_SYNC_REFRESH_FRAME.store(false, Ordering::Release);
                SURFACE_RESYNC_ON_WAKE.store(false, Ordering::Release);
                DISPLAY_WAS_OFF.store(false, Ordering::Release);
                #[cfg(any(feature = "wgpu", test))]
                reset_surface_backoff();
            }
        }
        let _cleanup = Cleanup {
            hwnd,
            class_name,
            hinstance,
        };

        unsafe {
            use windows_sys::Win32::UI::WindowsAndMessaging::{
                SetWindowPos, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
                SWP_NOZORDER,
            };
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, &*log as *const BaseLog as isize);
            ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            SetWindowPos(
                hwnd,
                std::ptr::null_mut(),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
            let prev = SetWindowLongPtrW(hwnd, GWLP_WNDPROC, snap_wndproc as *const () as isize);
            ORIG_WNDPROC.store(prev, Ordering::Release);
            SUBCLASSED_HWND.store(hwnd as isize, Ordering::Release);
            LAST_DELIVERED_CLIENT_SIZE.store(pack_client_size(800, 500), Ordering::Release);
            WINDOW_WAS_MINIMIZED.store(false, Ordering::Release);
            SURFACE_SYNC_POSTED.store(false, Ordering::Release);
            SURFACE_SYNC_REFRESH_FRAME.store(false, Ordering::Release);
            SURFACE_RESYNC_ON_WAKE.store(false, Ordering::Release);
            DISPLAY_WAS_OFF.store(false, Ordering::Release);
            #[cfg(any(feature = "wgpu", test))]
            reset_surface_backoff();
        }

        let pump = |hwnd: HWND| {
            let mut msg: MSG = unsafe { std::mem::zeroed() };
            while unsafe { PeekMessageW(&mut msg, hwnd, 0, 0, PM_REMOVE) } != 0 {
                unsafe { DispatchMessageW(&msg) };
            }
        };

        // 1. Initial display-ON notification at startup must be ignored (no spurious WM_SIZE).
        log.sizes.lock().unwrap().clear();
        let mut pbs = POWERBROADCAST_SETTING {
            PowerSetting: GUID_SESSION_DISPLAY_STATUS,
            DataLength: 1,
            Data: [1],
        };
        unsafe {
            SendMessageW(
                hwnd,
                WM_POWERBROADCAST,
                PBT_POWERSETTINGCHANGE as usize,
                &pbs as *const POWERBROADCAST_SETTING as isize,
            );
        }
        pump(hwnd);
        assert!(log.sizes.lock().unwrap().is_empty());

        // 2. Display OFF (0) followed by Display ON (1) triggers WM_APP_SYNC_SURFACE -> WM_SIZE(800, 500).
        pbs.Data[0] = 0;
        unsafe {
            SendMessageW(
                hwnd,
                WM_POWERBROADCAST,
                PBT_POWERSETTINGCHANGE as usize,
                &pbs as *const POWERBROADCAST_SETTING as isize,
            );
        }
        pump(hwnd);
        assert!(log.sizes.lock().unwrap().is_empty());

        // Background repaint with no user input while display is still OFF must NOT consume DISPLAY_WAS_OFF.
        let idle_ctx = egui::Context::default();
        sync_window_surface_if_desynced(&idle_ctx);
        pump(hwnd);
        assert!(log.sizes.lock().unwrap().is_empty());
        assert!(DISPLAY_WAS_OFF.load(Ordering::Acquire));

        pbs.Data[0] = 1;
        unsafe {
            SendMessageW(
                hwnd,
                WM_POWERBROADCAST,
                PBT_POWERSETTINGCHANGE as usize,
                &pbs as *const POWERBROADCAST_SETTING as isize,
            );
        }
        pump(hwnd);
        assert_eq!(log.sizes.lock().unwrap().last().copied(), Some((0, 800, 500)));

        // 2b. Post-wake follow-up timer (600ms after wake) fires a second resync WM_SIZE(800, 500).
        log.sizes.lock().unwrap().clear();
        unsafe { SendMessageW(hwnd, WM_TIMER, TIMER_ID_POST_WAKE_RESYNC, 0) };
        pump(hwnd);
        assert_eq!(log.sizes.lock().unwrap().last().copied(), Some((0, 800, 500)));

        // 2c. Missed display-ON notification is healed by WM_ACTIVATE or by first user input frame.
        log.sizes.lock().unwrap().clear();
        DISPLAY_WAS_OFF.store(true, Ordering::Release);
        unsafe { SendMessageW(hwnd, WM_ACTIVATE, WA_ACTIVE as usize, 0) };
        pump(hwnd);
        assert_eq!(log.sizes.lock().unwrap().last().copied(), Some((0, 800, 500)));
        assert!(!DISPLAY_WAS_OFF.load(Ordering::Acquire));

        log.sizes.lock().unwrap().clear();
        DISPLAY_WAS_OFF.store(true, Ordering::Release);
        let input_ctx = egui::Context::default();
        let mut raw = egui::RawInput::default();
        raw.events.push(egui::Event::PointerMoved(egui::pos2(10.0, 10.0)));
        let _ = input_ctx.run(raw, |ctx| {
            sync_window_surface_if_desynced(ctx);
        });
        pump(hwnd);
        assert_eq!(log.sizes.lock().unwrap().last().copied(), Some((0, 800, 500)));
        assert!(!DISPLAY_WAS_OFF.load(Ordering::Acquire));

        // 3. WM_DISPLAYCHANGE and WTS_SESSION_UNLOCK both trigger fresh WM_SIZE(800, 500).
        log.sizes.lock().unwrap().clear();
        unsafe { SendMessageW(hwnd, WM_DISPLAYCHANGE, 32, (1080 << 16) | 1920) };
        pump(hwnd);
        assert_eq!(log.sizes.lock().unwrap().last().copied(), Some((0, 800, 500)));

        log.sizes.lock().unwrap().clear();
        unsafe { SendMessageW(hwnd, WM_WTSSESSION_CHANGE, WTS_SESSION_UNLOCK as usize, 0) };
        pump(hwnd);
        assert_eq!(log.sizes.lock().unwrap().last().copied(), Some((0, 800, 500)));

        // 4. Silent DXGI size drift (e.g. stale 160x28 vs live 800x500) is healed by per-frame check.
        log.sizes.lock().unwrap().clear();
        LAST_DELIVERED_CLIENT_SIZE.store(pack_client_size(160, 28), Ordering::Release);
        let ctx = egui::Context::default();
        sync_window_surface_if_desynced(&ctx);
        pump(hwnd);
        assert_eq!(log.sizes.lock().unwrap().last().copied(), Some((0, 800, 500)));
        assert_eq!(
            LAST_DELIVERED_CLIENT_SIZE.load(Ordering::Acquire),
            pack_client_size(800, 500)
        );

        // 5. wgpu surface error handling: matched -> RecreateSurface; persistent Timeout -> escalates
        //    from SkipFrame to RecreateSurface; Other -> RecreateSurface; OutOfMemory -> SkipFrame;
        //    drifted -> SkipFrame + resync; minimized -> SkipFrame + deferred wake resync.
        #[cfg(feature = "wgpu")]
        {
            reset_surface_backoff();
            assert!(matches!(
                handle_wgpu_surface_error(eframe::wgpu::SurfaceError::Outdated),
                eframe::egui_wgpu::SurfaceErrorAction::RecreateSurface
            ));

            reset_surface_backoff();
            assert!(matches!(
                handle_wgpu_surface_error(eframe::wgpu::SurfaceError::Timeout),
                eframe::egui_wgpu::SurfaceErrorAction::SkipFrame
            ));
            assert!(matches!(
                handle_wgpu_surface_error(eframe::wgpu::SurfaceError::Timeout),
                eframe::egui_wgpu::SurfaceErrorAction::RecreateSurface
            ));

            reset_surface_backoff();
            assert!(matches!(
                handle_wgpu_surface_error(eframe::wgpu::SurfaceError::Other),
                eframe::egui_wgpu::SurfaceErrorAction::RecreateSurface
            ));
            assert!(matches!(
                handle_wgpu_surface_error(eframe::wgpu::SurfaceError::OutOfMemory),
                eframe::egui_wgpu::SurfaceErrorAction::SkipFrame
            ));

            log.sizes.lock().unwrap().clear();
            reset_surface_backoff();
            LAST_DELIVERED_CLIENT_SIZE.store(pack_client_size(160, 28), Ordering::Release);
            assert!(matches!(
                handle_wgpu_surface_error(eframe::wgpu::SurfaceError::Outdated),
                eframe::egui_wgpu::SurfaceErrorAction::SkipFrame
            ));
            pump(hwnd);
            assert_eq!(log.sizes.lock().unwrap().last().copied(), Some((0, 800, 500)));
        }

        log.sizes.lock().unwrap().clear();
        unsafe { ShowWindow(hwnd, SW_SHOWMINNOACTIVE) };
        assert!(log
            .sizes
            .lock()
            .unwrap()
            .iter()
            .any(|&(wp, w, h)| wp == SIZE_MINIMIZED as usize && w == 0 && h == 0));

        #[cfg(feature = "wgpu")]
        {
            reset_surface_backoff();
            assert!(matches!(
                handle_wgpu_surface_error(eframe::wgpu::SurfaceError::Outdated),
                eframe::egui_wgpu::SurfaceErrorAction::SkipFrame
            ));
            assert!(SURFACE_RESYNC_ON_WAKE.load(Ordering::Acquire));
        }

        unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
        pump(hwnd);
        assert_eq!(
            LAST_DELIVERED_CLIENT_SIZE.load(Ordering::Acquire),
            pack_client_size(800, 500)
        );
    }

    #[test]
    fn system_theme_cache_throttle_and_live_probe() {
        assert!(should_refresh_system_theme(false, false, 0, 0, 2_000));
        assert!(!should_refresh_system_theme(true, false, 500, 0, 2_000));
        assert!(!should_refresh_system_theme(true, false, 1_999, 0, 2_000));
        assert!(should_refresh_system_theme(true, false, 2_000, 0, 2_000));
        assert!(should_refresh_system_theme(true, true, 10, 0, 2_000));

        // 确认实时探测与缓存失效在当前平台安全执行且无副作用。
        invalidate_system_theme_cache();
        let raw = query_system_theme_raw();
        let cached = cached_system_theme();
        assert_eq!(cached, raw);
    }

    #[test]
    fn system_backdrop_enum_and_inactive_border_helpers_are_consistent() {
        for (raw, expected) in [
            (0, Some(SystemBackdrop::Auto)),
            (1, Some(SystemBackdrop::None)),
            (2, Some(SystemBackdrop::Mica)),
            (3, Some(SystemBackdrop::Acrylic)),
            (4, Some(SystemBackdrop::MicaAlt)),
            (-1, None),
            (99, None),
        ] {
            assert_eq!(SystemBackdrop::from_dwm_value(raw), expected);
            if let Some(b) = expected {
                assert_eq!(b.as_dwm_value(), raw);
            }
        }
        let light_active = egui::Color32::from_rgb(218, 223, 231);
        let light_inactive = inactive_frame_border_color(false, light_active);
        assert!(light_inactive.r() >= light_active.r());
        let dark_active = egui::Color32::from_rgb(55, 62, 76);
        let dark_inactive = inactive_frame_border_color(true, dark_active);
        assert!(dark_inactive.r() <= dark_active.r());
    }

    #[test]
    fn win11_mica_detection_gates_on_build_rdp_and_high_contrast() {
        // Requires Win11 22H2+ (build >= 22621), non-RDP, and High Contrast disabled.
        assert!(!win11_mica_supported_for(6, 22_621, false, false));
        assert!(!win11_mica_supported_for(10, 19_045, false, false));
        assert!(!win11_mica_supported_for(10, 22_000, false, false));
        assert!(win11_mica_supported_for(10, 22_621, false, false));
        assert!(win11_mica_supported_for(10, 26_100, false, false));
        assert!(!win11_mica_supported_for(10, 22_621, true, false));
        assert!(!win11_mica_supported_for(10, 22_621, false, true));
        assert!(!win11_mica_supported_for(10, 26_100, true, true));

        assert!(SystemBackdrop::Mica.is_mica_family());
        assert!(SystemBackdrop::MicaAlt.is_mica_family());
        assert!(!SystemBackdrop::None.is_mica_family());
        assert!(!SystemBackdrop::Auto.is_mica_family());
        assert!(!SystemBackdrop::Acrylic.is_mica_family());

        assert_eq!(dwm_margins_for_backdrop(SystemBackdrop::Mica, true), [-1, -1, -1, -1]);
        assert_eq!(dwm_margins_for_backdrop(SystemBackdrop::MicaAlt, true), [-1, -1, -1, -1]);
        assert_eq!(dwm_margins_for_backdrop(SystemBackdrop::MicaAlt, false), [0, 0, 0, 0]);
        assert_eq!(dwm_margins_for_backdrop(SystemBackdrop::None, true), [0, 0, 0, 0]);
        assert_eq!(dwm_margins_for_backdrop(SystemBackdrop::Auto, true), [0, 0, 0, 0]);

        // High Contrast or user opt-out always resolves to SystemBackdrop::None.
        assert_eq!(preferred_backdrop(false, false), SystemBackdrop::None);
        assert_eq!(preferred_backdrop(true, true), SystemBackdrop::None);
        if supports_win11_mica() {
            assert_eq!(preferred_backdrop(true, false), SystemBackdrop::MicaAlt);
        } else {
            assert_eq!(preferred_backdrop(true, false), SystemBackdrop::None);
        }

        // Thread-local test override works without racing across parallel tests.
        set_test_mica_active(Some(true));
        assert!(is_mica_active());
        set_test_mica_active(Some(false));
        assert!(!is_mica_active());
        set_test_mica_active(None);
    }

    #[cfg(windows)]
    #[test]
    fn dwm_system_backdrop_query_set_and_focus_tracking_fallback_safely() {
        let _guard = SNAP_WNDPROC_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        use std::sync::atomic::AtomicUsize;
        use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassW, SendMessageW,
            SetWindowLongPtrW, UnregisterClassW, GWLP_WNDPROC, WA_ACTIVE, WA_INACTIVE,
            WM_ACTIVATE, WNDCLASSW, WS_EX_NOACTIVATE, WS_OVERLAPPEDWINDOW,
        };

        // Null handle must gracefully return false / None
        assert!(!set_hwnd_system_backdrop(std::ptr::null_mut(), SystemBackdrop::Mica));
        assert!(!extend_hwnd_frame_into_client_area(std::ptr::null_mut(), [-1, -1, -1, -1]));
        assert_eq!(query_hwnd_system_backdrop(std::ptr::null_mut()), None);

        static NEXT_ID: AtomicUsize = AtomicUsize::new(1);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let class_name: Vec<u16> = format!("CellanBackdropTest_{}_{}\0", std::process::id(), id)
            .encode_utf16()
            .collect();
        let hinstance = unsafe { GetModuleHandleW(std::ptr::null()) };
        let wc = WNDCLASSW {
            lpfnWndProc: Some(DefWindowProcW),
            hInstance: hinstance,
            lpszClassName: class_name.as_ptr(),
            ..unsafe { std::mem::zeroed() }
        };
        assert_ne!(unsafe { RegisterClassW(&wc) }, 0);
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE,
                class_name.as_ptr(),
                class_name.as_ptr(),
                WS_OVERLAPPEDWINDOW,
                100,
                100,
                400,
                300,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                hinstance,
                std::ptr::null(),
            )
        };
        assert!(!hwnd.is_null());

        // Safe on both Win11 22H2+ (returns true and reads back) and older Windows (returns false / None)
        let _ = extend_hwnd_frame_into_client_area(hwnd, [-1, -1, -1, -1]);
        if set_hwnd_system_backdrop(hwnd, SystemBackdrop::MicaAlt) {
            assert_eq!(query_hwnd_system_backdrop(hwnd), Some(SystemBackdrop::MicaAlt));
        }
        if set_hwnd_system_backdrop(hwnd, SystemBackdrop::Mica) {
            assert_eq!(query_hwnd_system_backdrop(hwnd), Some(SystemBackdrop::Mica));
            assert!(set_hwnd_system_backdrop(hwnd, SystemBackdrop::None));
            assert_eq!(query_hwnd_system_backdrop(hwnd), Some(SystemBackdrop::None));
        }
        let _ = extend_hwnd_frame_into_client_area(hwnd, [0, 0, 0, 0]);

        // Verify WM_ACTIVATE updates WINDOW_FOCUSED cleanly via snap_wndproc
        let prev = unsafe {
            SetWindowLongPtrW(hwnd, GWLP_WNDPROC, snap_wndproc as *const () as isize)
        };
        let prev_orig = ORIG_WNDPROC.swap(prev, Ordering::AcqRel);
        let prev_hwnd = SUBCLASSED_HWND.swap(hwnd as isize, Ordering::AcqRel);
        FRAME_ACTIVE_BORDER_COLORREF.store(to_colorref(egui::Color32::from_rgb(200, 200, 200)), Ordering::Release);
        FRAME_INACTIVE_BORDER_COLORREF.store(to_colorref(egui::Color32::from_rgb(230, 230, 230)), Ordering::Release);
        FRAME_THEME_CONFIGURED.store(true, Ordering::Release);

        unsafe { SendMessageW(hwnd, WM_ACTIVATE, WA_INACTIVE as usize, 0) };
        assert!(!is_window_focused());
        unsafe { SendMessageW(hwnd, WM_ACTIVATE, WA_ACTIVE as usize, 0) };
        assert!(is_window_focused());

        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_WNDPROC, prev);
            DestroyWindow(hwnd);
            UnregisterClassW(class_name.as_ptr(), hinstance);
        }
        ORIG_WNDPROC.store(prev_orig, Ordering::Release);
        SUBCLASSED_HWND.store(prev_hwnd, Ordering::Release);
        WINDOW_FOCUSED.store(true, Ordering::Release);
        FRAME_THEME_CONFIGURED.store(false, Ordering::Release);
        MICA_ACTIVE.store(false, Ordering::Release);
        DWM_FRAME_EXTENDED.store(false, Ordering::Release);
    }
}
