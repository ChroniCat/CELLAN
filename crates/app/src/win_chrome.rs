//! Windows 原生桌面集成辅助：
//! 1. 查询系统滚轮滚动行数（`SPI_GETWHEELSCROLLLINES`）；
//! 2. 为无边框窗口提供 Win11 最大化按钮贴靠布局（Snap Layouts：`WM_NCHITTEST -> HTMAXBUTTON`）子类化钩子；
//! 3. 多显示器窗口位置合法性校验（防止外接屏拔出后窗口恢复到屏外）；
//! 4. 原生 `winspool.drv` 快速枚举本机打印机（替代阻塞主线程的 PowerShell 子进程）。

use eframe::egui;

#[cfg(windows)]
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicIsize, AtomicU32, Ordering};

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

// -----------------------------------------------------------------------------
// Native Windows Excel-style white thick cross cell selection cursor (HCURSOR)
// -----------------------------------------------------------------------------

#[cfg(windows)]
static CELL_CURSOR_ACTIVE: AtomicBool = AtomicBool::new(false);
#[cfg(windows)]
static CELL_CURSOR_SCALE_PCT: AtomicU32 = AtomicU32::new(100);
#[cfg(windows)]
const WM_APP_SYNC_CELL_CURSOR: u32 = windows_sys::Win32::UI::WindowsAndMessaging::WM_APP + 0x41;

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

/// Convert an `egui::Color32` into a Win32 `COLORREF` (`0x00BBGGRR`) for DWM attributes.
#[cfg(windows)]
fn to_colorref(c: egui::Color32) -> u32 {
    u32::from(c.r()) | (u32::from(c.g()) << 8) | (u32::from(c.b()) << 16)
}

/// Let the desktop compositor draw the frame, choose the corner shape, and tint
/// the Win11 1px outer frame border subtly to match the active theme. Older Windows
/// versions ignore unsupported attributes cleanly.
#[cfg(windows)]
pub fn apply_frame_theme(dark: bool, border: egui::Color32) {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::Graphics::Dwm::{
        DwmSetWindowAttribute, DWMWA_BORDER_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE,
        DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
    };
    let hwnd = SUBCLASSED_HWND.load(Ordering::Acquire) as HWND;
    if hwnd.is_null() {
        return;
    }
    for (attribute, value) in [
        (DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND),
        (DWMWA_USE_IMMERSIVE_DARK_MODE, i32::from(dark)),
    ] {
        unsafe {
            DwmSetWindowAttribute(
                hwnd,
                attribute as u32,
                (&value as *const i32).cast(),
                std::mem::size_of_val(&value) as u32,
            );
        }
    }
    let border_ref = to_colorref(border);
    unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR as u32,
            (&border_ref as *const u32).cast(),
            std::mem::size_of_val(&border_ref) as u32,
        );
    }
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

/// 安装 Win32 窗口过程子类化，启用无边框窗口的 Win11 贴靠布局浮层（悬停最大化按钮弹出 Snap Layouts）。
pub fn install_snap_layouts(cc: &eframe::CreationContext<'_>) {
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
        unsafe {
            use windows_sys::Win32::UI::WindowsAndMessaging::{
                GetWindowLongPtrW, SetWindowLongPtrW, SetWindowPos, GWL_STYLE, GWLP_WNDPROC,
                SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
                WS_MAXIMIZEBOX, WS_MINIMIZEBOX,
            };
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
        }
    }
    #[cfg(not(windows))]
    {
        let _ = cc;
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
    use windows_sys::Win32::Graphics::Gdi::ScreenToClient;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetCapture;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallWindowProcW, GetClientRect, IsZoomed, SetCursor, HTCLIENT, HTMAXBUTTON, WM_NCHITTEST,
        WM_NCLBUTTONDOWN, WM_NCLBUTTONUP, WM_NCMOUSELEAVE, WM_NCMOUSEMOVE, WM_SETCURSOR,
    };
    const WM_MOUSELEAVE_MSG: u32 = 0x02A3;

    if msg == WM_NCHITTEST {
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

    let orig = ORIG_WNDPROC.load(Ordering::Acquire);
    if orig != 0 {
        let proc_fn: windows_sys::Win32::UI::WindowsAndMessaging::WNDPROC =
            unsafe { std::mem::transmute(orig) };
        unsafe { CallWindowProcW(proc_fn, hwnd, msg, wparam, lparam) }
    } else {
        0
    }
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
