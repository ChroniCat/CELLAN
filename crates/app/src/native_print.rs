//! Windows 原生 GDI 硬件矢量打印驱动 & 高清 PNG 离屏光栅化引擎。
//!
//! 系统打印对话框（`PrintDlgExW`）与后台 GDI 作业共用驱动设置。
//! - Winspool 枚举系统打印机与默认打印机；
//! - 系统对话框提供设备和纸盒/双面/黑白/份数/逐份设置；
//! - 直接按物理打印机原生 DPI（600–1200 DPI）发送矢量矩形、实虚边框、多边形、折线、高清图像、
//!   旋转/粗体/斜体/下划线/删除线硬件字体与斜角/平铺水印；
//! - 复用同一套 `render_out_to_hdc` 管线输出 150/300 DPI 高清 PNG 页面，实现“打印 = PNG = PDF = 预览”同源。

use anyhow::{Context, Result};
use sheetcore::print::Out;

#[cfg(windows)]
mod dialog;
#[cfg(windows)]
pub use dialog::{can_open_dialog, prepare_print_dialog, system_print_dialog};

#[derive(Clone, Debug, PartialEq)]
pub struct DriverSettings {
    pub printer: String,
    pub bytes: Vec<u8>,
}

pub struct DialogSelection {
    pub settings: DriverSettings,
    pub print: bool,
}

/// 打印作业硬件配置（直接写入 Win32 `DEVMODEW`）
#[derive(Clone, Debug, PartialEq)]
pub struct NativePrintOptions {
    /// 打印机名称；为空表示自动选用系统默认打印机
    pub printer: String,
    /// 打印份数（1..=999）
    pub copies: u16,
    /// 双面打印：0 = 打印机默认，1 = 单面，2 = 双面长边翻转，3 = 双面短边翻转
    pub duplex: u8,
    /// 逐份打印（多份多页时 1-2-3, 1-2-3）
    pub collate: bool,
    /// 彩色/黑白硬件模式（false = 强制单色黑白）
    pub color: bool,
    /// 通过系统“打印机属性…”对话框获取的驱动私有 DEVMODE 字节缓冲
    pub devmode_override: Option<DriverSettings>,
}

impl Default for NativePrintOptions {
    fn default() -> Self {
        Self {
            printer: String::new(),
            copies: 1,
            duplex: 0,
            collate: true,
            color: true,
            devmode_override: None,
        }
    }
}

/// 单页物理介质规格（仅纸型、方向与黑白模式，零矢量显示列表驻留内存）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PrintPageSpec {
    pub width_pt: f32,
    pub height_pt: f32,
    pub paper_code: u16,
    pub landscape: bool,
    pub black_and_white: bool,
}

/// 单页矢量显示列表载荷（支持零拷贝借用或流式拥有，无需 `Out: Clone`）。
pub enum PageOut<'a> {
    Borrowed(&'a Out),
    Owned(Out),
}

impl std::ops::Deref for PageOut<'_> {
    type Target = Out;

    #[inline]
    fn deref(&self) -> &Self::Target {
        match self {
            Self::Borrowed(out) => out,
            Self::Owned(out) => out,
        }
    }
}

impl AsRef<Out> for PageOut<'_> {
    #[inline]
    fn as_ref(&self) -> &Out {
        self
    }
}

/// 流式单页打印载荷：在 GDI `StartPage`/`EndPage` 循环内按需生成单页 `Out`，绘制完毕立即释放。
pub struct StreamingPage<'a> {
    pub spec: PrintPageSpec,
    pub out: PageOut<'a>,
}

/// 单页打印载荷（支持整本工作簿跨表混排不同纸张大小与横纵方向）
pub struct PrintPageJob<'a> {
    pub width_pt: f32,
    pub height_pt: f32,
    pub paper_code: u16,
    pub landscape: bool,
    pub black_and_white: bool,
    pub out: &'a Out,
}

/// 枚举本机与网络打印机（复用 `win_chrome::enumerate_printers_fast`）
pub fn enumerate_printers() -> (Vec<String>, Option<String>) {
    let (list, def) = crate::win_chrome::enumerate_printers_fast();
    let def_opt = (!def.is_empty()).then_some(def);
    (list, def_opt)
}

/// Windows GDI `ExtTextOutW` 的硬性单次字符上限（UTF-16 码元数）。
/// 超过 8,192 时 GDI 直接返回 FALSE 并静默跳过整段绘制。
#[cfg(any(windows, test))]
const GDI_EXT_TEXT_OUT_MAX_CHARS: usize = 8192;

/// Windows NT GDI 内部坐标采用 28.4 定点数（合法整数区间约 ±134,217,727）。
/// 将设备坐标夹紧到 `[-100_000_000, 100_000_000]`，既保留超高 DPI 大幅面与长文本定位精度，
/// 又保证所有邻近加减（如 `right - left`、`gy ± approx_h`）在 Debug/Release 下均不溢出或回绕。
#[cfg(any(windows, test))]
const GDI_COORD_MIN: i32 = -100_000_000;
#[cfg(any(windows, test))]
const GDI_COORD_MAX: i32 = 100_000_000;

/// GDI 字体像素高度与几何画笔宽度防御上限，避免极端异常 `.xlsx` 字号/线宽导致光栅化器内存暴涨。
#[cfg(windows)]
const GDI_MAX_FONT_HEIGHT_PX: i32 = 32_767;
#[cfg(windows)]
const GDI_MAX_PEN_WIDTH_PX: i32 = 4096;

/// 零分配 UTF-16 分块迭代器：每块至多 `max_units`（默认 8,192）个 UTF-16 码元，
/// 并在切点落在高代理项（`0xD800..=0xDBFF`）时回退 1 码元以保持代理对完整。
#[cfg(any(windows, test))]
struct Utf16GdiChunks<'a> {
    rest: &'a [u16],
    max_units: usize,
}

#[cfg(any(windows, test))]
impl<'a> Iterator for Utf16GdiChunks<'a> {
    type Item = &'a [u16];

    fn next(&mut self) -> Option<Self::Item> {
        if self.rest.is_empty() {
            return None;
        }
        let limit = self.max_units.max(1);
        if self.rest.len() <= limit {
            let chunk = self.rest;
            self.rest = &[];
            return Some(chunk);
        }
        let mut end = limit;
        if end > 1 && (0xD800..=0xDBFF).contains(&self.rest[end - 1]) {
            end -= 1;
        }
        let (head, tail) = self.rest.split_at(end);
        self.rest = tail;
        Some(head)
    }
}

#[cfg(any(windows, test))]
#[inline]
fn utf16_gdi_chunks_with_limit(wide: &[u16], max_units: usize) -> Utf16GdiChunks<'_> {
    Utf16GdiChunks {
        rest: wide,
        max_units,
    }
}

#[cfg(test)]
#[inline]
fn utf16_gdi_chunks(wide: &[u16]) -> Utf16GdiChunks<'_> {
    utf16_gdi_chunks_with_limit(wide, GDI_EXT_TEXT_OUT_MAX_CHARS)
}

/// 计算单次 `ExtTextOutW` 调用允许的最大 UTF-16 码元数：
/// - 水平文本（`esc == 0`）受 GDI 硬上限 8,192 制约；
/// - 旋转文本（`esc != 0`）还受 GDI 旋转字形光栅化器 ~65,536 px 单次总进距限制
///   （超限时 `ExtTextOutW` 返回 FALSE 不绘制像素，但开启 `TA_UPDATECP` 仍会推进当前点导致后续块偏出画布），
///   因此按字体像素高度动态收紧块上限至 `32,768 / |h_px|` 并保底 `>= 2` 以保持 UTF-16 代理对完整。
#[cfg(any(windows, test))]
#[inline]
fn gdi_ext_text_out_chunk_limit(h_px: i32, esc: i32) -> usize {
    if esc == 0 {
        return GDI_EXT_TEXT_OUT_MAX_CHARS;
    }
    let abs_h = h_px.unsigned_abs().max(1) as usize;
    (32_768usize / abs_h).clamp(2, GDI_EXT_TEXT_OUT_MAX_CHARS)
}

#[cfg(any(windows, test))]
#[inline]
fn clamp_gdi_coord(v: i32) -> i32 {
    v.clamp(GDI_COORD_MIN, GDI_COORD_MAX)
}

#[cfg(any(windows, test))]
#[inline]
fn scaled_pt_to_gdi_coord(scaled: f32, off: i32) -> i32 {
    if scaled.is_nan() {
        return 0;
    }
    let rounded = scaled.round();
    if !rounded.is_finite() || rounded.abs() >= 2_147_483_520.0 {
        let shifted = f64::from(rounded) - f64::from(off);
        return shifted.clamp(f64::from(GDI_COORD_MIN), f64::from(GDI_COORD_MAX)) as i32;
    }
    clamp_gdi_coord((rounded as i32).saturating_sub(off))
}

#[cfg(any(windows, test))]
#[inline]
fn pt_to_gdi_x(x_pt: f32, sx: f32, off_x: i32) -> i32 {
    scaled_pt_to_gdi_coord(x_pt * sx, off_x)
}

#[cfg(any(windows, test))]
#[inline]
fn pt_to_gdi_y(y_pt: f32, ph_pt: f32, sy: f32, off_y: i32) -> i32 {
    scaled_pt_to_gdi_coord((ph_pt - y_pt) * sy, off_y)
}

#[cfg(any(windows, test))]
#[inline]
fn band_visible_y(band_h_px: Option<i32>, y_top: i32, y_bot: i32, margin: i32) -> bool {
    match band_h_px {
        Some(bh) => {
            let m = margin.max(0);
            y_bot >= m.saturating_neg() && y_top <= bh.saturating_add(m)
        }
        None => true,
    }
}

#[cfg(any(windows, test))]
#[inline]
fn line_band_pad(lw: f32, sy: f32) -> i32 {
    let scaled = lw.max(0.0) * sy.max(0.0);
    if scaled.is_nan() {
        4
    } else {
        (scaled.ceil() as i32).saturating_add(4)
    }
}

#[cfg(windows)]
mod win_gdi {
    use super::*;
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::{null, null_mut};

    pub type HDC = *mut c_void;
    pub type HANDLE = *mut c_void;
    pub type HWND = *mut c_void;
    pub type HGDIOBJ = *mut c_void;
    pub type HBRUSH = *mut c_void;
    pub type HPEN = *mut c_void;
    pub type HFONT = *mut c_void;
    pub type HBITMAP = *mut c_void;
    pub type COLORREF = u32;

    pub const DM_OUT_BUFFER: u32 = 2;
    pub const DM_IN_BUFFER: u32 = 8;

    pub const DM_ORIENTATION: u32 = 0x0000_0001;
    pub const DM_PAPERSIZE: u32 = 0x0000_0002;
    pub const DM_PAPERLENGTH: u32 = 0x0000_0004;
    pub const DM_PAPERWIDTH: u32 = 0x0000_0008;
    pub const DM_FORMNAME: u32 = 0x0001_0000;
    pub const DM_COPIES: u32 = 0x0000_0100;
    pub const DM_DEFAULTSOURCE: u32 = 0x0000_0200;
    pub const DM_COLOR: u32 = 0x0000_0800;
    pub const DM_DUPLEX: u32 = 0x0000_1000;
    pub const DM_COLLATE: u32 = 0x0000_8000;

    pub const DMORIENT_PORTRAIT: i16 = 1;
    pub const DMORIENT_LANDSCAPE: i16 = 2;
    pub const DMCOLOR_MONOCHROME: i16 = 1;
    pub const DMDUP_SIMPLEX: i16 = 1;
    pub const DMDUP_VERTICAL: i16 = 2;
    pub const DMDUP_HORIZONTAL: i16 = 3;
    pub const DMCOLLATE_FALSE: i16 = 0;
    pub const DMCOLLATE_TRUE: i16 = 1;

    pub const LOGPIXELSX: i32 = 88;
    pub const LOGPIXELSY: i32 = 90;
    pub const PHYSICALOFFSETX: i32 = 112;
    pub const PHYSICALOFFSETY: i32 = 113;
    pub const PHYSICALWIDTH: i32 = 110;
    pub const PHYSICALHEIGHT: i32 = 111;

    pub const TRANSPARENT: i32 = 1;
    pub const TA_UPDATECP: u32 = 0x0001;
    pub const TA_LEFT: u32 = 0;
    pub const TA_CENTER: u32 = 6;
    pub const TA_BASELINE: u32 = 24;
    pub const HGDI_ERROR: HGDIOBJ = (-1isize) as HGDIOBJ;
    pub const PS_SOLID: i32 = 0;
    pub const PS_GEOMETRIC: u32 = 0x0001_0000;
    pub const PS_USERSTYLE: u32 = 7;
    pub const PS_ENDCAP_FLAT: u32 = 0x0000_0200;
    pub const PS_JOIN_MITER: u32 = 0x0000_2000;
    pub const BS_SOLID: u32 = 0;
    pub const NULL_PEN: i32 = 8;
    pub const HALFTONE: i32 = 4;
    pub const DIB_RGB_COLORS: u32 = 0;
    pub const SRCCOPY: u32 = 0x00CC_0020;
    pub const BI_RGB: u32 = 0;
    pub const FW_NORMAL: i32 = 400;
    pub const FW_BOLD: i32 = 700;
    pub const DEFAULT_CHARSET: u32 = 1;
    pub const OUT_TT_PRECIS: u32 = 4;
    pub const CLIP_DEFAULT_PRECIS: u32 = 0;
    pub const ANTIALIASED_QUALITY: u32 = 4;
    pub const CLEARTYPE_QUALITY: u32 = 5;
    pub const DEFAULT_PITCH: u32 = 0;
    pub const FF_SWISS: u32 = 2 << 4;

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct DevModeW {
        pub dm_device_name: [u16; 32],
        pub dm_spec_version: u16,
        pub dm_driver_version: u16,
        pub dm_size: u16,
        pub dm_driver_extra: u16,
        pub dm_fields: u32,
        pub dm_orientation: i16,
        pub dm_paper_size: i16,
        pub dm_paper_length: i16,
        pub dm_paper_width: i16,
        pub dm_scale: i16,
        pub dm_copies: i16,
        pub dm_default_source: i16,
        pub dm_print_quality: i16,
        pub dm_color: i16,
        pub dm_duplex: i16,
        pub dm_y_resolution: i16,
        pub dm_tt_option: i16,
        pub dm_collate: i16,
        pub dm_form_name: [u16; 32],
        pub dm_log_pixels: u16,
        pub dm_bits_per_pel: u32,
        pub dm_pels_width: u32,
        pub dm_pels_height: u32,
        pub dm_display_flags: u32,
        pub dm_display_frequency: u32,
        pub dm_icm_method: u32,
        pub dm_icm_intent: u32,
        pub dm_media_type: u32,
        pub dm_dither_type: u32,
        pub dm_reserved1: u32,
        pub dm_reserved2: u32,
        pub dm_panning_width: u32,
        pub dm_panning_height: u32,
    }

    #[repr(C)]
    pub struct DocInfoW {
        pub cb_size: i32,
        pub lpsz_doc_name: *const u16,
        pub lpsz_output: *const u16,
        pub lpsz_datatype: *const u16,
        pub fw_type: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct RectI {
        pub left: i32,
        pub top: i32,
        pub right: i32,
        pub bottom: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct PointI {
        pub x: i32,
        pub y: i32,
    }

    #[repr(C)]
    struct Xform {
        m11: f32,
        m12: f32,
        m21: f32,
        m22: f32,
        dx: f32,
        dy: f32,
    }

    #[repr(C)]
    pub struct LogBrush {
        pub lb_style: u32,
        pub lb_color: COLORREF,
        pub lb_hatch: usize,
    }

    #[repr(C)]
    pub struct BitmapInfoHeader {
        pub bi_size: u32,
        pub bi_width: i32,
        pub bi_height: i32,
        pub bi_planes: u16,
        pub bi_bit_count: u16,
        pub bi_compression: u32,
        pub bi_size_image: u32,
        pub bi_x_pels_per_meter: i32,
        pub bi_y_pels_per_meter: i32,
        pub bi_clr_used: u32,
        pub bi_clr_important: u32,
    }

    #[repr(C)]
    pub struct BitmapInfo {
        pub bmi_header: BitmapInfoHeader,
        pub bmi_colors: [u32; 1],
    }

    #[link(name = "winspool")]
    unsafe extern "system" {
        pub fn OpenPrinterW(
            p_printer_name: *const u16,
            ph_printer: *mut HANDLE,
            p_default: *const c_void,
        ) -> i32;
        pub fn ClosePrinter(h_printer: HANDLE) -> i32;
        pub fn DocumentPropertiesW(
            hwnd: HWND,
            h_printer: HANDLE,
            p_device_name: *const u16,
            p_dev_mode_output: *mut u8,
            p_dev_mode_input: *const u8,
            f_mode: u32,
        ) -> i32;
    }

    #[link(name = "gdi32")]
    unsafe extern "system" {
        pub fn CreateDCW(
            pwsz_driver: *const u16,
            pwsz_device: *const u16,
            psz_port: *const u16,
            pdm: *const u8,
        ) -> HDC;
        pub fn ResetDCW(hdc: HDC, lpdm: *const u8) -> HDC;
        pub fn DeleteDC(hdc: HDC) -> i32;
        pub fn CreateCompatibleDC(hdc: HDC) -> HDC;
        pub fn CreateDIBSection(
            hdc: HDC,
            lpbmi: *const BitmapInfo,
            usage: u32,
            ppv_bits: *mut *mut c_void,
            h_section: HANDLE,
            offset: u32,
        ) -> HBITMAP;
        pub fn GdiFlush() -> i32;
        pub fn GetDeviceCaps(hdc: HDC, index: i32) -> i32;
        pub fn StartDocW(hdc: HDC, lpdi: *const DocInfoW) -> i32;
        pub fn EndDoc(hdc: HDC) -> i32;
        pub fn AbortDoc(hdc: HDC) -> i32;
        pub fn StartPage(hdc: HDC) -> i32;
        pub fn EndPage(hdc: HDC) -> i32;
        pub fn SaveDC(hdc: HDC) -> i32;
        pub fn RestoreDC(hdc: HDC, n_saved_dc: i32) -> i32;
        pub fn IntersectClipRect(
            hdc: HDC,
            left: i32,
            top: i32,
            right: i32,
            bottom: i32,
        ) -> i32;
        pub fn SetBkMode(hdc: HDC, mode: i32) -> i32;
        pub fn SetTextColor(hdc: HDC, color: COLORREF) -> COLORREF;
        pub fn SetTextAlign(hdc: HDC, align: u32) -> u32;
        pub fn CreateSolidBrush(color: COLORREF) -> HBRUSH;
        pub fn CreatePen(style: i32, width: i32, color: COLORREF) -> HPEN;
        pub fn ExtCreatePen(
            i_pen_style: u32,
            c_width: u32,
            plbrush: *const LogBrush,
            c_style: u32,
            pstyle: *const u32,
        ) -> HPEN;
        pub fn GetStockObject(i: i32) -> HGDIOBJ;
        pub fn SelectObject(hdc: HDC, h: HGDIOBJ) -> HGDIOBJ;
        pub fn DeleteObject(ho: HGDIOBJ) -> i32;
        pub fn MoveToEx(hdc: HDC, x: i32, y: i32, lppt: *mut PointI) -> i32;
        pub fn LineTo(hdc: HDC, x: i32, y: i32) -> i32;
        pub fn Polygon(hdc: HDC, apt: *const PointI, cpt: i32) -> i32;
        pub fn Polyline(hdc: HDC, apt: *const PointI, cpt: i32) -> i32;
        pub fn SetStretchBltMode(hdc: HDC, mode: i32) -> i32;
        pub fn StretchDIBits(
            hdc: HDC,
            x_dest: i32,
            y_dest: i32,
            dest_width: i32,
            dest_height: i32,
            x_src: i32,
            y_src: i32,
            src_width: i32,
            src_height: i32,
            lp_bits: *const c_void,
            lpbmi: *const BitmapInfo,
            i_usage: u32,
            rop: u32,
        ) -> i32;
        pub fn CreateFontW(
            c_height: i32,
            c_width: i32,
            c_escapement: i32,
            c_orientation: i32,
            c_weight: i32,
            b_italic: u32,
            b_underline: u32,
            b_strike_out: u32,
            i_char_set: u32,
            i_out_precision: u32,
            i_clip_precision: u32,
            i_quality: u32,
            i_pitch_and_family: u32,
            psz_face_name: *const u16,
        ) -> HFONT;
        fn GetTextExtentPoint32W(hdc: HDC, text: *const u16, len: i32, size: *mut PointI) -> i32;
        fn SetGraphicsMode(hdc: HDC, mode: i32) -> i32;
        fn SetWorldTransform(hdc: HDC, transform: *const Xform) -> i32;
        pub fn ExtTextOutW(
            hdc: HDC,
            x: i32,
            y: i32,
            options: u32,
            lprect: *const RectI,
            lp_string: *const u16,
            c: u32,
            lp_dx: *const i32,
        ) -> i32;
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        pub fn FillRect(hdc: HDC, lprc: *const RectI, hbr: HBRUSH) -> i32;
    }

    pub fn to_wide(s: &str) -> Vec<u16> {
        std::ffi::OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    #[inline]
    pub fn colorref(rgb: [u8; 3]) -> COLORREF {
        (rgb[0] as u32) | ((rgb[1] as u32) << 8) | ((rgb[2] as u32) << 16)
    }

    #[inline]
    pub fn blend_over_bg(rgb: [u8; 3], alpha: f32, bg: [u8; 3]) -> [u8; 3] {
        let a = alpha.clamp(0.0, 1.0);
        let inv = 1.0 - a;
        [
            (rgb[0] as f32 * a + bg[0] as f32 * inv).round().clamp(0.0, 255.0) as u8,
            (rgb[1] as f32 * a + bg[1] as f32 * inv).round().clamp(0.0, 255.0) as u8,
            (rgb[2] as f32 * a + bg[2] as f32 * inv).round().clamp(0.0, 255.0) as u8,
        ]
    }

    #[inline]
    pub fn blend_over_white(rgb: [u8; 3], alpha: f32) -> [u8; 3] {
        blend_over_bg(rgb, alpha, [255, 255, 255])
    }

    pub fn mode_header(bytes: &[u8]) -> Result<DevModeW> {
        const MIN_PUBLIC: usize = std::mem::offset_of!(DevModeW, dm_collate) + 2;
        anyhow::ensure!(bytes.len() >= MIN_PUBLIC, "打印机设置不完整");
        let public = usize::from(u16::from_le_bytes([bytes[68], bytes[69]]));
        let extra = usize::from(u16::from_le_bytes([bytes[70], bytes[71]]));
        anyhow::ensure!(public >= MIN_PUBLIC && public + extra <= bytes.len(), "打印驱动返回了无效的设置长度");
        // Older drivers can put their private data before the end of today's public struct.
        let mut dm: DevModeW = unsafe { std::mem::zeroed() };
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), (&mut dm as *mut DevModeW).cast(), public.min(std::mem::size_of::<DevModeW>())); }
        Ok(dm)
    }

    struct Printer(HANDLE);

    impl Drop for Printer {
        fn drop(&mut self) {
            unsafe { ClosePrinter(self.0); }
        }
    }

    /// 工作表决定每页的物理介质。系统对话框返回的纸盒、颜色与厂商私有数据沿用原值。
    pub fn build_devmode(
        printer_name: &str,
        media: Option<(u16, bool)>,
        opts: &NativePrintOptions,
    ) -> Result<Vec<u8>> {
        let wname = to_wide(printer_name);
        unsafe {
            let mut hprinter: HANDLE = null_mut();
            if OpenPrinterW(wname.as_ptr(), &mut hprinter, null()) == 0 || hprinter.is_null() {
                anyhow::bail!("无法打开打印机 {printer_name}");
            }
            let printer = Printer(hprinter);
            let sz = DocumentPropertiesW(null_mut(), printer.0, wname.as_ptr(), null_mut(), null(), 0);
            anyhow::ensure!(sz > 0, "无法读取 {printer_name} 的驱动设置");
            let mut buf = vec![0u8; sz as usize];
            if let Some(ov) = opts.devmode_override.as_ref().filter(|d| d.printer == printer_name) {
                let hdr = mode_header(&ov.bytes)?;
                let size = usize::from(hdr.dm_size) + usize::from(hdr.dm_driver_extra);
                anyhow::ensure!(size <= buf.len(), "打印机驱动已更换，请重新选择打印属性");
                buf[..size].copy_from_slice(&ov.bytes[..size]);
            } else {
                let ok = DocumentPropertiesW(
                    null_mut(),
                    printer.0,
                    wname.as_ptr(),
                    buf.as_mut_ptr(),
                    null(),
                    DM_OUT_BUFFER,
                );
                anyhow::ensure!(ok == 1, "无法取得打印机默认设置");
            }
            let mut dm = mode_header(&buf)?;
            let driver_exposes_color = dm.dm_fields & DM_COLOR != 0;
            if let Some((paper_code, landscape)) = media {
                anyhow::ensure!((1..=i16::MAX as u16).contains(&paper_code), "无效的工作表纸型 {paper_code}");
                dm.dm_fields &= !(DM_PAPERLENGTH | DM_PAPERWIDTH | DM_FORMNAME);
                dm.dm_paper_length = 0;
                dm.dm_paper_width = 0;
                dm.dm_form_name.fill(0);
                dm.dm_fields |= DM_ORIENTATION | DM_PAPERSIZE;
                dm.dm_orientation = if landscape { DMORIENT_LANDSCAPE } else { DMORIENT_PORTRAIT };
                dm.dm_paper_size = paper_code as i16;
            }
            dm.dm_fields |= DM_COPIES | DM_COLLATE;
            dm.dm_copies = opts.copies.clamp(1, 999) as i16;
            if !opts.color {
                dm.dm_fields |= DM_COLOR;
                dm.dm_color = DMCOLOR_MONOCHROME;
            }
            dm.dm_collate = if opts.collate {
                DMCOLLATE_TRUE
            } else {
                DMCOLLATE_FALSE
            };
            if opts.duplex > 0 {
                dm.dm_fields |= DM_DUPLEX;
                dm.dm_duplex = match opts.duplex {
                    1 => DMDUP_SIMPLEX,
                    2 => DMDUP_VERTICAL,
                    3 => DMDUP_HORIZONTAL,
                    _ => DMDUP_SIMPLEX,
                };
            }
            std::ptr::copy_nonoverlapping((&dm as *const DevModeW).cast(), buf.as_mut_ptr(),
                usize::from(dm.dm_size).min(std::mem::size_of::<DevModeW>()));
            let mut validated = vec![0u8; sz as usize];
            let v = DocumentPropertiesW(
                null_mut(),
                printer.0,
                wname.as_ptr(),
                validated.as_mut_ptr(),
                buf.as_ptr(),
                DM_IN_BUFFER | DM_OUT_BUFFER,
            );
            anyhow::ensure!(v == 1, "打印驱动拒绝了作业设置：{printer_name}");
            let accepted = mode_header(&validated)?;
            if let Some((paper, landscape)) = media {
                anyhow::ensure!(accepted.dm_fields & DM_PAPERSIZE != 0 && accepted.dm_paper_size == paper as i16,
                    "{printer_name} 未接受纸型 {paper}（驱动返回 {}），请更换纸型或打印机", accepted.dm_paper_size);
                anyhow::ensure!(accepted.dm_orientation == if landscape { DMORIENT_LANDSCAPE } else { DMORIENT_PORTRAIT },
                    "{printer_name} 未接受工作表的打印方向");
                let copies = if accepted.dm_fields & DM_COPIES != 0 { accepted.dm_copies.max(1) } else { 1 };
                anyhow::ensure!(copies == dm.dm_copies,
                    "{printer_name} 未接受 {} 份，请调整打印份数", opts.copies);
                let collate = accepted.dm_fields & DM_COLLATE != 0 && accepted.dm_collate == DMCOLLATE_TRUE;
                anyhow::ensure!(opts.copies <= 1 || opts.collate == collate,
                    "{printer_name} 不支持所选的逐份打印");
                let duplex = if accepted.dm_fields & DM_DUPLEX != 0 { accepted.dm_duplex } else { DMDUP_SIMPLEX };
                anyhow::ensure!(opts.duplex == 0 || duplex == dm.dm_duplex,
                    "{printer_name} 未接受所选的双面打印方式");
                if opts.devmode_override.as_ref().is_some_and(|d|d.printer == printer_name) {
                    if dm.dm_fields & DM_DEFAULTSOURCE != 0 && dm.dm_default_source > 0 {
                        anyhow::ensure!(accepted.dm_fields & DM_DEFAULTSOURCE != 0 && accepted.dm_default_source == dm.dm_default_source,
                            "{printer_name} 未接受所选纸盒，请核对该纸盒支持的纸型");
                    }
                    if driver_exposes_color && dm.dm_color != DMCOLOR_MONOCHROME {
                        anyhow::ensure!(accepted.dm_fields & DM_COLOR == 0 || accepted.dm_color == dm.dm_color,
                            "{printer_name} 未接受彩色打印设置");
                    }
                }
            }
            Ok(validated)
        }
    }

    #[inline]
    pub fn is_valid_gdi_obj(h: HGDIOBJ) -> bool {
        !h.is_null() && h != HGDI_ERROR
    }

    /// 分段输出宽字符串到 GDI 设备上下文：
    /// - 水平文本单次上限 8,192 个 UTF-16 码元，旋转文本按字体像素高度动态收紧单块上限以避开
    ///   GDI 旋转光栅化器 ~65,536 px 进距阈值；
    /// - 未超单块上限时直接单次调用 `ExtTextOutW`（零额外开销）；
    /// - 超过单块上限时按不拆断 UTF-16 代理对切块，先 `MoveToEx` 并临时开启 `TA_UPDATECP`
    ///   让 GDI 沿文本基线（含任意旋转角度）连续推进当前位置，绘毕无条件恢复 `TA_LEFT | TA_BASELINE`。
    pub unsafe fn ext_text_out_chunked(
        hdc: HDC,
        gx: i32,
        gy: i32,
        h_px: i32,
        esc: i32,
        wide: &[u16],
    ) {
        if wide.is_empty() {
            return;
        }
        let max_units = gdi_ext_text_out_chunk_limit(h_px, esc);
        unsafe {
            if wide.len() <= max_units {
                ExtTextOutW(
                    hdc,
                    gx,
                    gy,
                    0,
                    null(),
                    wide.as_ptr(),
                    wide.len() as u32,
                    null(),
                );
                return;
            }
            MoveToEx(hdc, gx, gy, null_mut());
            SetTextAlign(hdc, TA_LEFT | TA_BASELINE | TA_UPDATECP);
            for chunk in utf16_gdi_chunks_with_limit(wide, max_units) {
                ExtTextOutW(
                    hdc,
                    0,
                    0,
                    0,
                    null(),
                    chunk.as_ptr(),
                    chunk.len() as u32,
                    null(),
                );
            }
            SetTextAlign(hdc, TA_LEFT | TA_BASELINE);
        }
    }

    fn make_pen(width_px: i32, color: [u8; 3], dash_pt: &[f32], scale_x: f32) -> HPEN {
        let w = width_px.clamp(1, GDI_MAX_PEN_WIDTH_PX);
        let cref = colorref(color);
        unsafe {
            if dash_pt.is_empty() {
                CreatePen(PS_SOLID, w, cref)
            } else {
                let mut pattern: Vec<u32> = dash_pt
                    .iter()
                    .take(16)
                    .map(|&d| {
                        let v = d * scale_x;
                        if v.is_finite() {
                            v.round().clamp(1.0, GDI_MAX_PEN_WIDTH_PX as f32) as u32
                        } else {
                            1
                        }
                    })
                    .collect();
                if pattern.len() == 1 {
                    pattern.push(pattern[0]);
                }
                let lb = LogBrush {
                    lb_style: BS_SOLID,
                    lb_color: cref,
                    lb_hatch: 0,
                };
                ExtCreatePen(
                    PS_GEOMETRIC | PS_USERSTYLE | PS_ENDCAP_FLAT | PS_JOIN_MITER,
                    w as u32,
                    &lb,
                    pattern.len() as u32,
                    pattern.as_ptr(),
                )
            }
        }
    }

    /// 核心统一矢量 GDI 渲染器：同时服务于物理打印机 DC 与离屏 DIBSection 高清 PNG/JPEG 导出
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn render_out_to_hdc(
        hdc: HDC,
        pw_pt: f32,
        ph_pt: f32,
        dpi_x: f32,
        dpi_y: f32,
        off_x: i32,
        off_y: i32,
        out: &Out,
        fill_white_bg: bool,
        monochrome: bool,
    ) {
        unsafe {
            render_out_to_hdc_ex(
                hdc,
                pw_pt,
                ph_pt,
                dpi_x,
                dpi_y,
                off_x,
                off_y,
                out,
                fill_white_bg.then_some([255, 255, 255]),
                None,
                None,
                CLEARTYPE_QUALITY,
                monochrome,
                true,
                false,
                None,
            );
        }
    }

    /// 扩展矢量 GDI 渲染器：支持分带 Y 裁剪、自定义背景色（用于透明 PNG 双底色 alpha 恢复）、
    /// 字体抗锯齿模式切换，以及独立水印层渲染。
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn render_out_to_hdc_ex(
        hdc: HDC,
        pw_pt: f32,
        ph_pt: f32,
        dpi_x: f32,
        dpi_y: f32,
        off_x: i32,
        off_y: i32,
        out: &Out,
        bg_fill: Option<[u8; 3]>,
        band_w_px: Option<i32>,
        band_h_px: Option<i32>,
        font_quality: u32,
        monochrome: bool,
        draw_watermarks: bool,
        only_watermarks: bool,
        band: Option<&super::DibBand>,
    ) {
        let sx = dpi_x / 72.0;
        let sy = dpi_y / 72.0;
        let to_x = |x_pt: f32| -> i32 { pt_to_gdi_x(x_pt, sx, off_x) };
        let to_y = |y_pt: f32| -> i32 { pt_to_gdi_y(y_pt, ph_pt, sy, off_y) };
        let band_visible = |y_top: i32, y_bot: i32, margin: i32| -> bool {
            band_visible_y(band_h_px, y_top, y_bot, margin)
        };
        let bg_rgb = bg_fill.unwrap_or([255, 255, 255]);
        // Some drivers return COLOR from DocumentProperties even when monochrome
        // is requested. Keep text/lines vector and convert only their colours.
        let device_rgb = |rgb: [u8; 3]| -> [u8; 3] {
            if !monochrome { return rgb; }
            let [r, g, b] = rgb.map(u32::from);
            [((299 * r + 587 * g + 114 * b + 500) / 1000) as u8; 3]
        };
        let colorref = |rgb| self::colorref(device_rgb(rgb));

        unsafe {
            if let Some(bg_col) = bg_fill {
                let r = RectI {
                    left: 0,
                    top: 0,
                    right: band_w_px
                        .map(clamp_gdi_coord)
                        .unwrap_or_else(|| pt_to_gdi_x(pw_pt, sx, 0))
                        .max(0),
                    bottom: band_h_px
                        .map(clamp_gdi_coord)
                        .unwrap_or_else(|| pt_to_gdi_x(ph_pt, sy, 0))
                        .max(0),
                };
                let bg = CreateSolidBrush(self::colorref(bg_col));
                if !bg.is_null() {
                    FillRect(hdc, &r, bg);
                    DeleteObject(bg);
                }
            }
            SetBkMode(hdc, TRANSPARENT);
            let face_w = to_wide("Microsoft YaHei UI");

            if !only_watermarks {
                // 1. 实心矩形（单元格背景、图表面板、条形/柱形、表头底色）
                for &(x, y, w, h, rgb) in &out.rects {
                    let r = RectI {
                        left: to_x(x),
                        top: to_y(y + h),
                        right: to_x(x + w),
                        bottom: to_y(y),
                    };
                    if r.right > r.left && r.bottom > r.top && band_visible(r.top, r.bottom, 2) {
                        let br = CreateSolidBrush(colorref(rgb));
                        if !br.is_null() {
                            FillRect(hdc, &r, br);
                            DeleteObject(br);
                        }
                    }
                }

                // 2. 半透明矩形（数据条/面积叠加：与当前通道底色预混合）
                for &(x, y, w, h, rgb, alpha) in &out.alpha_rects {
                    let r = RectI {
                        left: to_x(x),
                        top: to_y(y + h),
                        right: to_x(x + w),
                        bottom: to_y(y),
                    };
                    if r.right > r.left && r.bottom > r.top && band_visible(r.top, r.bottom, 2) {
                        let br = CreateSolidBrush(colorref(blend_over_bg(rgb, alpha, bg_rgb)));
                        if !br.is_null() {
                            FillRect(hdc, &r, br);
                            DeleteObject(br);
                        }
                    }
                }

                // 3. 填充多边形（饼图扇区、雷达面积、条件格式矢量图标、批注角标）
                let null_pen = GetStockObject(NULL_PEN);
                for (pts, rgb) in &out.polys {
                    if pts.len() < 3 {
                        continue;
                    }
                    let Ok(cpt) = i32::try_from(pts.len()) else {
                        continue;
                    };
                    let mut min_y = i32::MAX;
                    let mut max_y = i32::MIN;
                    let gpts: Vec<PointI> = pts
                        .iter()
                        .map(|&(px, py)| {
                            let gy = to_y(py);
                            min_y = min_y.min(gy);
                            max_y = max_y.max(gy);
                            PointI { x: to_x(px), y: gy }
                        })
                        .collect();
                    if !band_visible(min_y, max_y, 4) {
                        continue;
                    }
                    let br = CreateSolidBrush(colorref(*rgb));
                    if !br.is_null() {
                        let old_br = SelectObject(hdc, br);
                        if is_valid_gdi_obj(old_br) {
                            let old_pen = SelectObject(hdc, null_pen);
                            if is_valid_gdi_obj(old_pen) {
                                Polygon(hdc, gpts.as_ptr(), cpt);
                                SelectObject(hdc, old_pen);
                            }
                            SelectObject(hdc, old_br);
                        }
                        DeleteObject(br);
                    }
                }

                let (base_text, labels) = out.texts.split_at(out.text_before_pictures.min(out.texts.len()));
                let paint_labels = |items: &[sheetcore::print::TextOp]| {
                    SetTextAlign(hdc, TA_LEFT | TA_BASELINE);
                    for t in items {
                        if t.text.is_empty() {
                            continue;
                        }
                        let gx = to_x(t.x);
                        let gy = to_y(t.baseline);
                        let approx_h =
                            ((t.size.max(0.0) * sy.max(0.0)).ceil() as i32).clamp(16, GDI_MAX_FONT_HEIGHT_PX);
                        let clip_rect = t
                            .clip
                            .map(|[cx, cy, cw, ch]| (to_x(cx), to_y(cy + ch), to_x(cx + cw), to_y(cy)));
                        if let Some((_, ctop, _, cbot)) = clip_rect {
                            if !band_visible(ctop.min(cbot), ctop.max(cbot), 4) {
                                continue;
                            }
                        } else if t.rotation.abs() <= 0.5
                            && !band_visible(
                                gy.saturating_sub(approx_h.saturating_mul(2)),
                                gy.saturating_add(approx_h),
                                8,
                            )
                        {
                            continue;
                        }
                        let h_px =
                            -((t.size.max(0.0) * sy.max(0.0)).round() as i32).clamp(1, GDI_MAX_FONT_HEIGHT_PX);
                        let esc = if t.rotation.is_finite() {
                            (t.rotation * 10.0).round() as i32
                        } else {
                            0
                        };
                        let text_color = colorref(t.color);
                        let wide: Vec<u16> = t.text.encode_utf16().collect();
                        let saved = if clip_rect.is_some() { SaveDC(hdc) } else { 0 };
                        if saved > 0
                            && let Some((cl, ct, cr, cb)) = clip_rect
                        {
                            IntersectClipRect(hdc, cl, ct, cr, cb);
                        }
                        let font = CreateFontW(
                            h_px,
                            0,
                            esc,
                            esc,
                            if t.bold { FW_BOLD } else { FW_NORMAL },
                            u32::from(t.italic),
                            // Underline, double underline, and strikethrough are already emitted as clipped
                            // vector primitives in `out.lines` by `sheetcore::print::emit_text_with_decorations`.
                            0,
                            0,
                            DEFAULT_CHARSET,
                            OUT_TT_PRECIS,
                            CLIP_DEFAULT_PRECIS,
                            font_quality,
                            DEFAULT_PITCH | FF_SWISS,
                            face_w.as_ptr(),
                        );
                        if !font.is_null() {
                            let old_font = SelectObject(hdc, font);
                            if is_valid_gdi_obj(old_font) {
                                SetTextColor(hdc, text_color);
                                // Only transform within a saved DC. The device clip has
                                // already been set, and RestoreDC resets the next run.
                                if saved > 0
                                    && esc == 0
                                    && let Some(width) = t.layout_width
                                {
                                    let mut extent = PointI { x: 0, y: 0 };
                                    let budget = width * sx;
                                    const GM_ADVANCED: i32 = 2;
                                    if GetTextExtentPoint32W(hdc, wide.as_ptr(), wide.len() as i32, &mut extent)
                                        != 0
                                        && extent.x as f32 > budget
                                        && budget > 0.0
                                        && SetGraphicsMode(hdc, GM_ADVANCED) != 0
                                    {
                                        let scale = budget / extent.x as f32;
                                        let transform = Xform {
                                            m11: scale,
                                            m12: 0.0,
                                            m21: 0.0,
                                            m22: 1.0,
                                            dx: gx as f32 * (1.0 - scale),
                                            dy: 0.0,
                                        };
                                        SetWorldTransform(hdc, &transform);
                                    }
                                }
                                ext_text_out_chunked(hdc, gx, gy, h_px, esc, &wide);
                                SelectObject(hdc, old_font);
                            }
                            DeleteObject(font);
                        }
                        if saved > 0 {
                            RestoreDC(hdc, saved);
                        }
                    }
                };
                paint_labels(base_text);
                // 4. 嵌入图片（PNG 全色型/JPEG/BMP/GIF → 裁剪/翻转/旋转 → 32 位 BGRA DIB → HALFTONE StretchDIBits）
                SetStretchBltMode(hdc, HALFTONE);
                for (idx, (x, y, w, h, _name, bytes, _ext)) in out.images.iter().enumerate() {
                    let sheetcore::print::PrintImageTransform {
                        clip,
                        crop,
                        rot_deg,
                        flip_h,
                        flip_v,
                    } = out
                        .image_transforms
                        .get(idx)
                        .copied()
                        .unwrap_or_default();
                    let rot = rot_deg.rem_euclid(360.0);
                    let mut rot_quarter = ((rot / 90.0).round() as i32).rem_euclid(4);
                    let near_ortho = (rot - (rot_quarter as f32 * 90.0)).abs() <= 0.5
                        || (360.0 - rot).abs() <= 0.5;
                    if (360.0 - rot).abs() <= 0.5 {
                        rot_quarter = 0;
                    }
                    let arbitrary = band.is_some() && !near_ortho && rot.is_finite();
                    let (rx, ry, rw, rh) = if arbitrary {
                        let (sin, cos) = rot.to_radians().sin_cos();
                        let rw = w * cos.abs() + h * sin.abs();
                        let rh = h * cos.abs() + w * sin.abs();
                        (*x + (*w - rw) * 0.5, *y + (*h - rh) * 0.5, rw, rh)
                    } else if near_ortho && (rot_quarter == 1 || rot_quarter == 3) {
                        let cx = *x + *w * 0.5;
                        let cy = *y + *h * 0.5;
                        (cx - *h * 0.5, cy - *w * 0.5, *h, *w)
                    } else {
                        (*x, *y, *w, *h)
                    };
                    let dx = to_x(rx);
                    let dy = to_y(ry + rh);
                    let dw = to_x(rx + rw).saturating_sub(dx).max(1);
                    let dh = to_y(ry).saturating_sub(dy).max(1);
                    if !band_visible(dy, dy.saturating_add(dh), 4) {
                        continue;
                    }
                    if let Ok(mut img) = image::load_from_memory(bytes) {
                        img.apply_orientation(crate::image_cache::image_orientation(bytes));
                        if crop.iter().any(|&v| v > 1e-4) {
                            let (ow, oh) = (img.width(), img.height());
                            if ow > 0 && oh > 0 {
                                let u0 = if crop[0].is_finite() { crop[0].clamp(0.0, 0.9) } else { 0.0 };
                                let v0 = if crop[1].is_finite() { crop[1].clamp(0.0, 0.9) } else { 0.0 };
                                let c2 = if crop[2].is_finite() { crop[2] } else { 0.0 };
                                let c3 = if crop[3].is_finite() { crop[3] } else { 0.0 };
                                let u1 = (1.0 - c2).clamp((u0 + 0.02).min(1.0), 1.0);
                                let v1 = (1.0 - c3).clamp((v0 + 0.02).min(1.0), 1.0);
                                let x0 = ((u0 * ow as f32).round() as u32).min(ow.saturating_sub(1));
                                let x1 = ((u1 * ow as f32).round() as u32).clamp(x0 + 1, ow);
                                let y0 = ((v0 * oh as f32).round() as u32).min(oh.saturating_sub(1));
                                let y1 = ((v1 * oh as f32).round() as u32).clamp(y0 + 1, oh);
                                img = img.crop_imm(x0, y0, x1 - x0, y1 - y0);
                            }
                        }
                        if flip_h {
                            img = img.fliph();
                        }
                        if flip_v {
                            img = img.flipv();
                        }
                        if near_ortho {
                            img = match rot_quarter {
                                1 => img.rotate90(),
                                2 => img.rotate180(),
                                3 => img.rotate270(),
                                _ => img,
                            };
                        }
                        let rgba = img.to_rgba8();
                        let (iw, ih) = rgba.dimensions();
                        if iw == 0 || ih == 0 {
                            continue;
                        }
                        let needs_alpha = arbitrary || rgba.pixels().any(|p| p[3] != 255);
                        let (dx, dy, dw, dh, iw, ih, bgra) = if needs_alpha
                            && let (Some(band), Some(width), Some(height)) = (band, band_w_px, band_h_px)
                        {
                            let left = dx.max(0);
                            let top = dy.max(0);
                            let right = dx.saturating_add(dw).min(width);
                            let bottom = dy.saturating_add(dh).min(height);
                            if right <= left || bottom <= top {
                                continue;
                            }
                            // DIB is owned by this render pass. Flush queued GDI commands before
                            // reading its pixels. Release this read before writing back with GDI.
                            if GdiFlush() == 0 {
                                continue;
                            }
                            let backing = band.bytes(height as u32);
                            let stride = band.width as usize * 4;
                            let ow = right - left;
                            let oh = bottom - top;
                            let Some(total) = (ow as usize)
                                .checked_mul(oh as usize)
                                .and_then(|n| n.checked_mul(4))
                            else {
                                continue;
                            };
                            let mut result = Vec::new();
                            if result.try_reserve_exact(total).is_err() {
                                continue;
                            }
                            let (sin, cos) = rot.to_radians().sin_cos();
                            for ty in top..bottom {
                                let v = ((ty - dy) as f32 + 0.5) / dh as f32;
                                for tx in left..right {
                                    let u = ((tx - dx) as f32 + 0.5) / dw as f32;
                                    let off = ty as usize * stride + tx as usize * 4;
                                    let bg = &backing[off..off + 4];
                                    let (u, v) = if arbitrary {
                                        let (xx, yy) = ((u - 0.5) * rw, (v - 0.5) * rh);
                                        ((cos * xx + sin * yy) / w + 0.5, (cos * yy - sin * xx) / h + 0.5)
                                    } else {
                                        (u, v)
                                    };
                                    if !(0.0..1.0).contains(&u) || !(0.0..1.0).contains(&v) {
                                        result.extend_from_slice(bg);
                                        continue;
                                    }
                                    let sx = u * iw as f32 - 0.5;
                                    let sy = v * ih as f32 - 0.5;
                                    let (x0, y0) = (sx.floor(), sy.floor());
                                    let (fx, fy) = (sx - x0, sy - y0);
                                    let mut color = [0f32; 3];
                                    let mut alpha = 0.;
                                    for (ox, wx) in [(0., 1. - fx), (1., fx)] {
                                        for (oy, wy) in [(0., 1. - fy), (1., fy)] {
                                            let p = rgba.get_pixel(
                                                ((x0 + ox) as u32).min(iw - 1),
                                                ((y0 + oy) as u32).min(ih - 1),
                                            );
                                            let a = wx * wy * p[3] as f32 / 255.;
                                            alpha += a;
                                            let pixel = device_rgb([p[0], p[1], p[2]]);
                                            for k in 0..3 {
                                                color[k] += pixel[2 - k] as f32 * a;
                                            }
                                        }
                                    }
                                    for k in 0..3 {
                                        result.push((color[k] + bg[k] as f32 * (1. - alpha)).round() as u8);
                                    }
                                    result.push(255);
                                }
                            }
                            (left, top, ow, oh, ow as u32, oh as u32, result)
                        } else {
                            let Some(bgra_len) = (iw as usize)
                                .checked_mul(ih as usize)
                                .and_then(|n| n.checked_mul(4))
                            else {
                                continue;
                            };
                            let mut bgra = Vec::new();
                            if bgra.try_reserve_exact(bgra_len).is_err() {
                                continue;
                            }
                            for p in rgba.pixels() {
                                let a = p[3] as f32 / 255.0;
                                let [r, g, b] = device_rgb(blend_over_bg([p[0], p[1], p[2]], a, bg_rgb));
                                bgra.extend_from_slice(&[b, g, r, 255]);
                            }
                            (dx, dy, dw, dh, iw, ih, bgra)
                        };
                        let (Ok(iw_i32), Ok(ih_i32)) = (i32::try_from(iw), i32::try_from(ih)) else {
                            continue;
                        };
                        let Some(neg_ih_i32) = ih_i32.checked_neg() else {
                            continue;
                        };
                        let bmi = BitmapInfo {
                            bmi_header: BitmapInfoHeader {
                                bi_size: std::mem::size_of::<BitmapInfoHeader>() as u32,
                                bi_width: iw_i32,
                                bi_height: neg_ih_i32, // top-down DIB
                                bi_planes: 1,
                                bi_bit_count: 32,
                                bi_compression: BI_RGB,
                                bi_size_image: 0,
                                bi_x_pels_per_meter: 0,
                                bi_y_pels_per_meter: 0,
                                bi_clr_used: 0,
                                bi_clr_important: 0,
                            },
                            bmi_colors: [0],
                        };
                        let saved = if let Some([x, y, w, h]) = clip {
                            let id = SaveDC(hdc);
                            if id <= 0 {
                                continue;
                            }
                            if IntersectClipRect(hdc, to_x(x), to_y(y + h), to_x(x + w), to_y(y)) == 0 {
                                RestoreDC(hdc, id);
                                continue;
                            }
                            id
                        } else {
                            0
                        };
                        StretchDIBits(
                            hdc,
                            dx,
                            dy,
                            dw,
                            dh,
                            0,
                            0,
                            iw_i32,
                            ih_i32,
                            bgra.as_ptr() as *const c_void,
                            &bmi,
                            DIB_RGB_COLORS,
                            SRCCOPY,
                        );
                        if saved > 0 {
                            RestoreDC(hdc, saved);
                        }
                    }
                }

                // 5. 实线（网格线、实线边框、双线边框、图表坐标轴、删除线/下划线）
                for &(x1, y1, x2, y2, lw, rgb) in &out.lines {
                    let gy1 = to_y(y1);
                    let gy2 = to_y(y2);
                    let pad = line_band_pad(lw, sy);
                    if !band_visible(gy1.min(gy2), gy1.max(gy2), pad) {
                        continue;
                    }
                    let gx1 = to_x(x1);
                    let gx2 = to_x(x2);
                    let pen = make_pen((lw * sx).round() as i32, device_rgb(rgb), &[], sx);
                    if !pen.is_null() {
                        let old = SelectObject(hdc, pen);
                        if is_valid_gdi_obj(old) {
                            MoveToEx(hdc, gx1, gy1, null_mut());
                            LineTo(hdc, gx2, gy2);
                            SelectObject(hdc, old);
                        }
                        DeleteObject(pen);
                    }
                }

                // 6. 虚线 / 点线 / 点划线边框与参考线
                for sl in &out.styled_lines {
                    let gy1 = to_y(sl.y1);
                    let gy2 = to_y(sl.y2);
                    let pad = line_band_pad(sl.width, sy);
                    if !band_visible(gy1.min(gy2), gy1.max(gy2), pad) {
                        continue;
                    }
                    let gx1 = to_x(sl.x1);
                    let gx2 = to_x(sl.x2);
                    let pen = make_pen((sl.width * sx).round() as i32, device_rgb(sl.color), &sl.dash, sx);
                    if !pen.is_null() {
                        let old = SelectObject(hdc, pen);
                        if is_valid_gdi_obj(old) {
                            MoveToEx(hdc, gx1, gy1, null_mut());
                            LineTo(hdc, gx2, gy2);
                            SelectObject(hdc, old);
                        }
                        DeleteObject(pen);
                    }
                }

                // 7. 描边折线（折线图、散点连线、迷你图趋势线）
                for sp in &out.stroke_polys {
                    if sp.pts.len() < 2 {
                        continue;
                    }
                    let Ok(cpt) = i32::try_from(sp.pts.len()) else {
                        continue;
                    };
                    let mut min_y = i32::MAX;
                    let mut max_y = i32::MIN;
                    let gpts: Vec<PointI> = sp
                        .pts
                        .iter()
                        .map(|&(px, py)| {
                            let gy = to_y(py);
                            min_y = min_y.min(gy);
                            max_y = max_y.max(gy);
                            PointI { x: to_x(px), y: gy }
                        })
                        .collect();
                    let pad = line_band_pad(sp.width, sy);
                    if !band_visible(min_y, max_y, pad) {
                        continue;
                    }
                    let pen = make_pen((sp.width * sx).round() as i32, device_rgb(sp.color), &sp.dash, sx);
                    if !pen.is_null() {
                        let old = SelectObject(hdc, pen);
                        if is_valid_gdi_obj(old) {
                            Polyline(hdc, gpts.as_ptr(), cpt);
                            SelectObject(hdc, old);
                        }
                        DeleteObject(pen);
                    }
                }

                paint_labels(labels);
            }

            // 9. 原生矢量水印（`emit_watermarks` 已把 `(wm.x, wm.y)` 换算为旋转后左基线原点，用 TA_LEFT 对齐 PDF）
            if (draw_watermarks || only_watermarks) && !out.watermarks.is_empty() {
                SetTextAlign(hdc, TA_LEFT | TA_BASELINE);
                for wm in &out.watermarks {
                    if wm.text.is_empty() {
                        continue;
                    }
                    let gx = to_x(wm.x);
                    let gy = to_y(wm.y);
                    let h_px = -((wm.size.max(0.0) * sy.max(0.0)).round() as i32)
                        .clamp(2, GDI_MAX_FONT_HEIGHT_PX);
                    let esc = if wm.angle_deg.is_finite() {
                        (wm.angle_deg * 10.0).round() as i32
                    } else {
                        0
                    };
                    let wm_color = colorref(blend_over_bg(wm.color, wm.opacity, bg_rgb));
                    let wide: Vec<u16> = wm.text.encode_utf16().collect();
                    let font = CreateFontW(
                        h_px,
                        0,
                        esc,
                        esc,
                        FW_BOLD,
                        0,
                        0,
                        0,
                        DEFAULT_CHARSET,
                        OUT_TT_PRECIS,
                        CLIP_DEFAULT_PRECIS,
                        font_quality,
                        DEFAULT_PITCH | FF_SWISS,
                        face_w.as_ptr(),
                    );
                    if !font.is_null() {
                        let old_font = SelectObject(hdc, font);
                        if is_valid_gdi_obj(old_font) {
                            SetTextColor(hdc, wm_color);
                            ext_text_out_chunked(hdc, gx, gy, h_px, esc, &wide);
                            SelectObject(hdc, old_font);
                        }
                        DeleteObject(font);
                    }
                }
            }
        }
    }
}

#[cfg(not(windows))]
pub fn can_open_dialog() -> bool {
    true
}

#[cfg(not(windows))]
pub fn prepare_print_dialog(_: &NativePrintOptions, _: (u16, bool)) -> Option<Vec<u8>> {
    None
}

#[cfg(not(windows))]
pub fn system_print_dialog(_: &NativePrintOptions, _: Option<&[u8]>) -> Result<Option<DialogSelection>> {
    anyhow::bail!("此平台不支持 Windows 系统打印对话框")
}

impl DriverSettings {
    pub fn job_controls(&self) -> Result<(u16, u8, bool)> {
        #[cfg(windows)] {
            use win_gdi::*;
            let dm = mode_header(&self.bytes)?;
            let copies = if dm.dm_fields & DM_COPIES != 0 { dm.dm_copies.clamp(1, 999) as u16 } else { 1 };
            let duplex = if dm.dm_fields & DM_DUPLEX != 0 { dm.dm_duplex.clamp(0, 3) as u8 } else { 0 };
            Ok((copies, duplex, dm.dm_fields & DM_COLLATE != 0 && dm.dm_collate == DMCOLLATE_TRUE))
        }
        #[cfg(not(windows))]
        anyhow::bail!("此平台不支持 Windows 驱动设置")
    }
}

/// 通过 Windows 原生 GDI 硬件矢量管线直接打印多页作业（无临时文件、无 PowerShell、支持 600–1200 DPI）
#[allow(dead_code)]
pub fn print_pages_gdi(
    doc_name: &str,
    pages: &[PrintPageJob<'_>],
    opts: &NativePrintOptions,
) -> Result<String> {
    print_pages_to_device(doc_name, pages, opts, None)
}

/// 流式逐页通过 Windows 原生 GDI 硬件矢量管线打印：
/// - `media_specs` 声明作业涉及的物理介质规格（至少 1 项，首项用于 `CreateDCW`，
///   全部唯一规格在 `StartDocW` 前一次性预校验）；
/// - `pages` 按需逐页产出 `Result<StreamingPage<'a>>`，在 `StartPage`/`EndPage` 循环内绘制并立即释放 `Out`，
///   避免将整份作业的全部 `Out` 收集进 `Vec` 驻留内存。
pub fn print_pages_gdi_streaming<'a, I>(
    doc_name: &str,
    media_specs: &[PrintPageSpec],
    pages: I,
    opts: &NativePrintOptions,
) -> Result<String>
where
    I: IntoIterator<Item = Result<StreamingPage<'a>>>,
{
    print_pages_streaming_to_device(doc_name, media_specs, pages, opts, None)
}

fn print_pages_to_device(
    doc_name: &str,
    pages: &[PrintPageJob<'_>],
    opts: &NativePrintOptions,
    output: Option<&std::path::Path>,
) -> Result<String> {
    if pages.is_empty() {
        anyhow::bail!("没有可打印的页面");
    }
    let specs: Vec<PrintPageSpec> = pages
        .iter()
        .map(|p| PrintPageSpec {
            width_pt: p.width_pt,
            height_pt: p.height_pt,
            paper_code: p.paper_code,
            landscape: p.landscape,
            black_and_white: p.black_and_white,
        })
        .collect();
    let stream = pages.iter().zip(specs.iter().copied()).map(|(p, spec)| {
        Ok(StreamingPage {
            spec,
            out: PageOut::Borrowed(p.out),
        })
    });
    print_pages_streaming_to_device(doc_name, &specs, stream, opts, output)
}

fn print_pages_streaming_to_device<'a, I>(
    doc_name: &str,
    media_specs: &[PrintPageSpec],
    pages: I,
    opts: &NativePrintOptions,
    output: Option<&std::path::Path>,
) -> Result<String>
where
    I: IntoIterator<Item = Result<StreamingPage<'a>>>,
{
    if media_specs.is_empty() {
        anyhow::bail!("没有可打印的页面");
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use std::ptr::null;
        use win_gdi::*;

        let target_printer = if opts.printer.trim().is_empty() {
            enumerate_printers().1.context("未设置默认打印机，请选择打印机")?
        } else {
            opts.printer.clone()
        };

        let first = &media_specs[0];
        let driver_mode = opts
            .devmode_override
            .as_ref()
            .filter(|d| d.printer == target_printer)
            .map(|d| mode_header(&d.bytes))
            .transpose()?;
        let force_mono = !opts.color
            || driver_mode
                .is_some_and(|d| d.dm_fields & DM_COLOR != 0 && d.dm_color == DMCOLOR_MONOCHROME);
        let mut current_media = (first.paper_code, first.landscape, first.black_and_white);
        let mut modes = std::collections::HashMap::new();
        for spec in media_specs {
            let media = (spec.paper_code, spec.landscape, spec.black_and_white);
            if let std::collections::hash_map::Entry::Vacant(entry) = modes.entry(media) {
                let mut page_options = opts.clone();
                page_options.color &= !spec.black_and_white;
                entry.insert(build_devmode(
                    &target_printer,
                    Some((media.0, media.1)),
                    &page_options,
                )?);
            }
        }

        let driver_w = to_wide("WINSPOOL");
        let printer_w = to_wide(&target_printer);
        let hdc = unsafe {
            CreateDCW(
                driver_w.as_ptr(),
                printer_w.as_ptr(),
                null(),
                modes[&current_media].as_ptr(),
            )
        };
        if hdc.is_null() {
            anyhow::bail!("无法打开打印机设备上下文：{target_printer}");
        }

        struct PrintDc {
            handle: HDC,
            in_job: bool,
        }
        impl Drop for PrintDc {
            fn drop(&mut self) {
                unsafe {
                    if self.in_job {
                        AbortDoc(self.handle);
                    }
                    DeleteDC(self.handle);
                }
            }
        }
        let mut dc = PrintDc {
            handle: hdc,
            in_job: false,
        };
        let doc_w = to_wide(doc_name);
        let output =
            output.map(|p| p.as_os_str().encode_wide().chain(Some(0)).collect::<Vec<_>>());
        let di = DocInfoW {
            cb_size: std::mem::size_of::<DocInfoW>() as i32,
            lpsz_doc_name: doc_w.as_ptr(),
            lpsz_output: output.as_ref().map_or(null(), |s| s.as_ptr()),
            lpsz_datatype: null(),
            fw_type: 0,
        };
        let job_id = unsafe { StartDocW(hdc, &di) };
        anyhow::ensure!(
            job_id > 0,
            "打印机拒绝启动作业（可能未就绪或用户取消了输出对话框）"
        );
        dc.in_job = true;
        let mut printed_pages = 0usize;
        for (idx, page_res) in pages.into_iter().enumerate() {
            let page = page_res?;
            let spec = page.spec;
            let media = (spec.paper_code, spec.landscape, spec.black_and_white);
            if media != current_media {
                if let std::collections::hash_map::Entry::Vacant(entry) = modes.entry(media) {
                    let mut page_options = opts.clone();
                    page_options.color &= !spec.black_and_white;
                    entry.insert(build_devmode(
                        &target_printer,
                        Some((media.0, media.1)),
                        &page_options,
                    )?);
                }
                let new_dc = unsafe { ResetDCW(dc.handle, modes[&media].as_ptr()) };
                anyhow::ensure!(
                    !new_dc.is_null(),
                    "第 {} 页切换纸型或方向失败，已中止打印作业",
                    idx + 1
                );
                dc.handle = new_dc;
                current_media = media;
            }
            let hdc = dc.handle;
            let (dpi_x, dpi_y, off_x, off_y) = unsafe {
                (
                    GetDeviceCaps(hdc, LOGPIXELSX) as f32,
                    GetDeviceCaps(hdc, LOGPIXELSY) as f32,
                    GetDeviceCaps(hdc, PHYSICALOFFSETX).max(0),
                    GetDeviceCaps(hdc, PHYSICALOFFSETY).max(0),
                )
            };
            anyhow::ensure!(dpi_x > 0.0 && dpi_y > 0.0, "无法确认打印机的物理分辨率");
            let width = unsafe { GetDeviceCaps(hdc, PHYSICALWIDTH) } as f32 * 72.0 / dpi_x;
            let height = unsafe { GetDeviceCaps(hdc, PHYSICALHEIGHT) } as f32 * 72.0 / dpi_y;
            // Drivers round media dimensions to integer device units or tenths of a millimetre.
            anyhow::ensure!(
                (width - spec.width_pt).abs() <= 4.0 && (height - spec.height_pt).abs() <= 4.0,
                "第 {} 页请求 {:.0}×{:.0} pt，但驱动实际使用 {width:.0}×{height:.0} pt，已中止打印",
                idx + 1,
                spec.width_pt,
                spec.height_pt
            );
            let started = unsafe { StartPage(hdc) };
            anyhow::ensure!(started > 0, "打印中途失败（StartPage 返回 {started}）");
            unsafe {
                render_out_to_hdc(
                    hdc,
                    spec.width_pt,
                    spec.height_pt,
                    dpi_x,
                    dpi_y,
                    off_x,
                    off_y,
                    page.out.as_ref(),
                    false,
                    force_mono || spec.black_and_white,
                );
            }
            // 本页绘制完成后立即释放矢量显示列表，避免多页 `Out` 驻留内存。
            drop(page);
            let ended = unsafe { EndPage(hdc) };
            anyhow::ensure!(ended > 0, "页面提交失败（EndPage 返回 {ended}）");
            printed_pages += 1;
        }
        anyhow::ensure!(printed_pages > 0, "没有可打印的页面");
        anyhow::ensure!(unsafe { EndDoc(dc.handle) } > 0, "打印机未确认完成作业");
        dc.in_job = false;
        Ok(format!(
            "已通过原生矢量驱动提交打印（{} 份，共 {} 页）→ {}",
            opts.copies.clamp(1, 999),
            printed_pages,
            target_printer
        ))
    }
    #[cfg(not(windows))]
    {
        let _ = (doc_name, pages, opts, output);
        anyhow::bail!("当前平台暂不支持 Windows GDI 原生硬件打印")
    }
}

/// 离屏分带光栅化单带高度（像素）：避免超长表格在 Windows GDI 分配超大单块 HBITMAP。
pub const RASTER_BAND_HEIGHT_PX: u32 = 2048;

/// 光栅化中途被取消时的哨兵错误标识。
pub const RASTER_CANCELLED_ERR: &str = "__CELLAN_IMG_EXPORT_CANCELLED__";

/// 离屏光栅化输出格式
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RasterFormat {
    Png { transparent_bg: bool },
    Jpeg { quality: u8 },
}

/// 离屏光栅化参数
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RasterOptions {
    pub dpi: f32,
    pub format: RasterFormat,
    pub monochrome: bool,
}

/// 计算指定 pt 尺寸与 DPI 对应的最终像素尺寸 `(width_px, height_px)`。
pub fn raster_pixel_dims(width_pt: f32, height_pt: f32, dpi: f32) -> (u32, u32) {
    let dpi = if dpi.is_finite() { dpi.clamp(12.0, 600.0) } else { 96.0 };
    let px_w = ((f64::from(width_pt.max(1.0)) * f64::from(dpi) / 72.0).round() as u64)
        .clamp(16, u64::from(u32::MAX)) as u32;
    let px_h = ((f64::from(height_pt.max(1.0)) * f64::from(dpi) / 72.0).round() as u64)
        .clamp(16, u64::from(u32::MAX)) as u32;
    (px_w, px_h)
}

#[cfg(windows)]
fn recover_dual_bg_rgba(b_px: &[u8], w_px: &[u8]) -> [u8; 4] {
    let rb = b_px[2] as i32;
    let gb = b_px[1] as i32;
    let bb = b_px[0] as i32;
    let rw = w_px[2] as i32;
    let gw = w_px[1] as i32;
    let bw = w_px[0] as i32;
    let dr = (rw - rb).clamp(0, 255);
    let dg = (gw - gb).clamp(0, 255);
    let db = (bw - bb).clamp(0, 255);
    let inv_a = (dr + dg + db + 1) / 3;
    let alpha = (255 - inv_a).clamp(0, 255) as u32;
    if alpha == 0 {
        [0, 0, 0, 0]
    } else if alpha >= 255 {
        [rb as u8, gb as u8, bb as u8, 255]
    } else {
        let half = alpha / 2;
        let r = ((rb as u32 * 255 + half) / alpha).min(255) as u8;
        let g = ((gb as u32 * 255 + half) / alpha).min(255) as u8;
        let b = ((bb as u32 * 255 + half) / alpha).min(255) as u8;
        [r, g, b, alpha as u8]
    }
}

#[cfg(windows)]
fn src_over_rgba(dst: &mut [u8], src: [u8; 4]) {
    let sa = src[3] as u32;
    if sa == 0 {
        return;
    }
    if sa == 255 || dst[3] == 0 {
        dst.copy_from_slice(&src);
        return;
    }
    let da = dst[3] as u32;
    let inv_sa = 255 - sa;
    let out_a = sa * 255 + da * inv_sa;
    let out_a_u8 = ((out_a + 127) / 255).min(255) as u8;
    if out_a == 0 {
        dst.copy_from_slice(&[0, 0, 0, 0]);
        return;
    }
    for ch in 0..3 {
        let num = src[ch] as u32 * sa * 255 + dst[ch] as u32 * da * inv_sa;
        dst[ch] = ((num + out_a / 2) / out_a).min(255) as u8;
    }
    dst[3] = out_a_u8;
}

#[cfg(windows)]
fn src_over_rgb(dst: &mut [u8], src: [u8; 4]) {
    let sa = src[3] as u32;
    if sa == 0 {
        return;
    }
    if sa == 255 {
        dst[0] = src[0];
        dst[1] = src[1];
        dst[2] = src[2];
        return;
    }
    let inv_sa = 255 - sa;
    for ch in 0..3 {
        dst[ch] = ((src[ch] as u32 * sa + dst[ch] as u32 * inv_sa + 127) / 255).min(255) as u8;
    }
}

#[cfg(windows)]
struct DibBand {
    hdc: win_gdi::HDC,
    hbmp: win_gdi::HBITMAP,
    old: win_gdi::HGDIOBJ,
    bits: *mut std::ffi::c_void,
    width: u32,
    height: u32,
}

#[cfg(windows)]
impl DibBand {
    fn new(width: u32, height: u32) -> Result<Self> {
        use std::ffi::c_void;
        use std::ptr::null_mut;
        use win_gdi::*;

        let bi_width = i32::try_from(width)
            .ok()
            .filter(|&w| w > 0)
            .with_context(|| format!("离屏 DIB 位图宽度无效（{width}×{height}）"))?;
        let bi_height = i32::try_from(height)
            .ok()
            .and_then(|h| (h > 0).then(|| h.checked_neg()).flatten())
            .with_context(|| format!("离屏 DIB 位图高度无效（{width}×{height}）"))?;

        unsafe {
            let hdc = CreateCompatibleDC(null_mut());
            if hdc.is_null() {
                anyhow::bail!("无法创建离屏 GDI 上下文");
            }
            let bmi = BitmapInfo {
                bmi_header: BitmapInfoHeader {
                    bi_size: std::mem::size_of::<BitmapInfoHeader>() as u32,
                    bi_width,
                    bi_height, // top-down
                    bi_planes: 1,
                    bi_bit_count: 32,
                    bi_compression: BI_RGB,
                    bi_size_image: 0,
                    bi_x_pels_per_meter: 0,
                    bi_y_pels_per_meter: 0,
                    bi_clr_used: 0,
                    bi_clr_important: 0,
                },
                bmi_colors: [0],
            };
            let mut bits: *mut c_void = null_mut();
            let hbmp = CreateDIBSection(hdc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            if hbmp.is_null() || bits.is_null() {
                if !hbmp.is_null() {
                    DeleteObject(hbmp);
                }
                DeleteDC(hdc);
                anyhow::bail!("无法分配离屏 DIB 位图（{width}×{height}）");
            }
            let old = SelectObject(hdc, hbmp);
            if !is_valid_gdi_obj(old) {
                DeleteObject(hbmp);
                DeleteDC(hdc);
                anyhow::bail!("无法将离屏 DIB 位图选入 GDI 上下文（{width}×{height}）");
            }
            Ok(Self {
                hdc,
                hbmp,
                old,
                bits,
                width,
                height,
            })
        }
    }

    #[inline]
    fn bytes(&self, rows: u32) -> &[u8] {
        let len = (self.width as usize)
            .saturating_mul(rows.min(self.height) as usize)
            .saturating_mul(4);
        unsafe { std::slice::from_raw_parts(self.bits as *const u8, len) }
    }
}

#[cfg(windows)]
impl Drop for DibBand {
    fn drop(&mut self) {
        unsafe {
            win_gdi::SelectObject(self.hdc, self.old);
            win_gdi::DeleteObject(self.hbmp);
            win_gdi::DeleteDC(self.hdc);
        }
    }
}

/// 分带光栅化为原始像素缓冲（`transparent_bg` 为 `true` 输出 RGBA8，否则输出 RGB8 或按 `want_rgba` 补齐 alpha=255）。
#[allow(clippy::too_many_arguments)]
fn rasterize_out_banded_raw(
    width_pt: f32,
    height_pt: f32,
    dpi: f32,
    transparent_bg: bool,
    want_rgba: bool,
    monochrome: bool,
    out: &Out,
    cancel: Option<&std::sync::atomic::AtomicBool>,
    mut on_band: impl FnMut(usize, usize),
) -> Result<(u32, u32, Vec<u8>)> {
    use std::sync::atomic::Ordering;

    let dpi = if dpi.is_finite() { dpi.clamp(12.0, 600.0) } else { 96.0 };
    let (px_w, px_h) = raster_pixel_dims(width_pt, height_pt, dpi);
    let bpp: usize = if transparent_bg || want_rgba { 4 } else { 3 };
    let total_bytes = (px_w as usize)
        .checked_mul(px_h as usize)
        .and_then(|n| n.checked_mul(bpp))
        .context("目标图像像素缓冲溢出")?;

    let band_max_h = px_h.min(RASTER_BAND_HEIGHT_PX).max(1);
    let total_bands = (px_h as usize).div_ceil(band_max_h as usize).max(1);

    #[cfg(windows)]
    {
        let mut out_buf = Vec::new();
        out_buf
            .try_reserve_exact(total_bytes)
            .with_context(|| format!("图像缓冲内存分配失败（{px_w}×{px_h}）"))?;

        let white_band = DibBand::new(px_w, band_max_h)?;
        let black_band = if transparent_bg || !out.watermarks.is_empty() {
            Some(DibBand::new(px_w, band_max_h)?)
        } else {
            None
        };

        for band_idx in 0..total_bands {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                anyhow::bail!(RASTER_CANCELLED_ERR);
            }
            let y0 = (band_idx as u32).saturating_mul(band_max_h);
            let cur_h = (px_h - y0).min(band_max_h);
            let px_w_i32 = i32::try_from(px_w).context("图像宽度超出 GDI 坐标上限")?;
            let cur_h_i32 = i32::try_from(cur_h).context("图像分带高度超出 GDI 坐标上限")?;
            let off_y = i32::try_from(y0).context("图像分带偏移超出 GDI 坐标上限")?;

            if transparent_bg {
                let black = black_band.as_ref().expect("black band allocated");
                unsafe {
                    win_gdi::render_out_to_hdc_ex(
                        black.hdc,
                        width_pt,
                        height_pt,
                        dpi,
                        dpi,
                        0,
                        off_y,
                        out,
                        Some([0, 0, 0]),
                        Some(px_w_i32),
                        Some(cur_h_i32),
                        win_gdi::ANTIALIASED_QUALITY,
                        monochrome,
                        false,
                        false,
                        Some(black),
                    );
                    win_gdi::render_out_to_hdc_ex(
                        white_band.hdc,
                        width_pt,
                        height_pt,
                        dpi,
                        dpi,
                        0,
                        off_y,
                        out,
                        Some([255, 255, 255]),
                        Some(px_w_i32),
                        Some(cur_h_i32),
                        win_gdi::ANTIALIASED_QUALITY,
                        monochrome,
                        false,
                        false,
                        Some(&white_band),
                    );
                    win_gdi::GdiFlush();
                }

                let band_start = out_buf.len();
                for (b_px, w_px) in black
                    .bytes(cur_h)
                    .chunks_exact(4)
                    .zip(white_band.bytes(cur_h).chunks_exact(4))
                {
                    out_buf.extend_from_slice(&recover_dual_bg_rgba(b_px, w_px));
                }

                // 透明背景叠加水印时走独立双底色通道 + Porter-Duff SRC_OVER 合成，
                // 既保留空白区真实半透明水印，又避免覆盖不透明填充单元格产生白晕。
                if !out.watermarks.is_empty() {
                    unsafe {
                        win_gdi::render_out_to_hdc_ex(
                            black.hdc,
                            width_pt,
                            height_pt,
                            dpi,
                            dpi,
                            0,
                            off_y,
                            out,
                            Some([0, 0, 0]),
                            Some(px_w_i32),
                            Some(cur_h_i32),
                            win_gdi::ANTIALIASED_QUALITY,
                            monochrome,
                            true,
                            true,
                            None,
                        );
                        win_gdi::render_out_to_hdc_ex(
                            white_band.hdc,
                            width_pt,
                            height_pt,
                            dpi,
                            dpi,
                            0,
                            off_y,
                            out,
                            Some([255, 255, 255]),
                            Some(px_w_i32),
                            Some(cur_h_i32),
                            win_gdi::ANTIALIASED_QUALITY,
                            monochrome,
                            true,
                            true,
                            None,
                        );
                        win_gdi::GdiFlush();
                    }
                    let dst_slice = &mut out_buf[band_start..];
                    for ((dst, b_px), w_px) in dst_slice
                        .chunks_exact_mut(4)
                        .zip(black.bytes(cur_h).chunks_exact(4))
                        .zip(white_band.bytes(cur_h).chunks_exact(4))
                    {
                        let wm_px = recover_dual_bg_rgba(b_px, w_px);
                        src_over_rgba(dst, wm_px);
                    }
                }
            } else {
                let has_wm = !out.watermarks.is_empty();
                unsafe {
                    win_gdi::render_out_to_hdc_ex(
                        white_band.hdc,
                        width_pt,
                        height_pt,
                        dpi,
                        dpi,
                        0,
                        off_y,
                        out,
                        Some([255, 255, 255]),
                        Some(px_w_i32),
                        Some(cur_h_i32),
                        win_gdi::CLEARTYPE_QUALITY,
                        monochrome,
                        false,
                        false,
                        Some(&white_band),
                    );
                    win_gdi::GdiFlush();
                }
                let band_start = out_buf.len();
                if want_rgba {
                    for chunk in white_band.bytes(cur_h).chunks_exact(4) {
                        out_buf.extend_from_slice(&[chunk[2], chunk[1], chunk[0], 255]);
                    }
                } else {
                    for chunk in white_band.bytes(cur_h).chunks_exact(4) {
                        out_buf.extend_from_slice(&[chunk[2], chunk[1], chunk[0]]);
                    }
                }
                // 白底 PNG / JPEG 叠加半透明水印时走双底色通道提取 + SRC_OVER 合成，
                // 确保覆盖深色/彩色填充单元格时与已绘像素真实混色，而非按白纸预混发白。
                if has_wm {
                    let black = black_band.as_ref().expect("black band allocated for watermark");
                    unsafe {
                        win_gdi::render_out_to_hdc_ex(
                            black.hdc,
                            width_pt,
                            height_pt,
                            dpi,
                            dpi,
                            0,
                            off_y,
                            out,
                            Some([0, 0, 0]),
                            Some(px_w_i32),
                            Some(cur_h_i32),
                            win_gdi::ANTIALIASED_QUALITY,
                            monochrome,
                            true,
                            true,
                            None,
                        );
                        win_gdi::render_out_to_hdc_ex(
                            white_band.hdc,
                            width_pt,
                            height_pt,
                            dpi,
                            dpi,
                            0,
                            off_y,
                            out,
                            Some([255, 255, 255]),
                            Some(px_w_i32),
                            Some(cur_h_i32),
                            win_gdi::ANTIALIASED_QUALITY,
                            monochrome,
                            true,
                            true,
                            None,
                        );
                        win_gdi::GdiFlush();
                    }
                    let dst_slice = &mut out_buf[band_start..];
                    if want_rgba {
                        for ((dst, b_px), w_px) in dst_slice
                            .chunks_exact_mut(4)
                            .zip(black.bytes(cur_h).chunks_exact(4))
                            .zip(white_band.bytes(cur_h).chunks_exact(4))
                        {
                            let wm_px = recover_dual_bg_rgba(b_px, w_px);
                            src_over_rgba(dst, wm_px);
                        }
                    } else {
                        for ((dst, b_px), w_px) in dst_slice
                            .chunks_exact_mut(3)
                            .zip(black.bytes(cur_h).chunks_exact(4))
                            .zip(white_band.bytes(cur_h).chunks_exact(4))
                        {
                            let wm_px = recover_dual_bg_rgba(b_px, w_px);
                            src_over_rgb(dst, wm_px);
                        }
                    }
                }
            }
            on_band(band_idx + 1, total_bands);
        }
        Ok((px_w, px_h, out_buf))
    }

    #[cfg(not(windows))]
    {
        let _ = (out, monochrome);
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            anyhow::bail!(RASTER_CANCELLED_ERR);
        }
        let fill = if transparent_bg { 0u8 } else { 255u8 };
        let out_buf = vec![fill; total_bytes];
        on_band(total_bands, total_bands);
        Ok((px_w, px_h, out_buf))
    }
}

/// 分带光栅化为 RGBA8 像素缓冲（供剪贴板复制高清选区图使用）。
#[allow(clippy::too_many_arguments)]
pub fn render_out_to_rgba_banded(
    width_pt: f32,
    height_pt: f32,
    dpi: f32,
    transparent_bg: bool,
    monochrome: bool,
    out: &Out,
    cancel: Option<&std::sync::atomic::AtomicBool>,
    on_band: impl FnMut(usize, usize),
) -> Result<(u32, u32, Vec<u8>)> {
    rasterize_out_banded_raw(
        width_pt,
        height_pt,
        dpi,
        transparent_bg,
        true,
        monochrome,
        out,
        cancel,
        on_band,
    )
}

/// 分带光栅化并编码为 PNG（支持透明/白底）或 JPEG（白底可调质量）字节流。
pub fn render_out_to_image_bytes_banded(
    width_pt: f32,
    height_pt: f32,
    opts: RasterOptions,
    out: &Out,
    cancel: Option<&std::sync::atomic::AtomicBool>,
    on_band: impl FnMut(usize, usize),
) -> Result<(u32, u32, Vec<u8>)> {
    use std::sync::atomic::Ordering;

    let transparent_bg = matches!(opts.format, RasterFormat::Png { transparent_bg: true });
    let (px_w, px_h, raw) = rasterize_out_banded_raw(
        width_pt,
        height_pt,
        opts.dpi,
        transparent_bg,
        false,
        opts.monochrome,
        out,
        cancel,
        on_band,
    )?;
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        anyhow::bail!(RASTER_CANCELLED_ERR);
    }

    let mut encoded = Vec::new();
    match opts.format {
        RasterFormat::Png { transparent_bg } => {
            let encoder = image::codecs::png::PngEncoder::new(&mut encoded);
            let color = if transparent_bg {
                image::ExtendedColorType::Rgba8
            } else {
                image::ExtendedColorType::Rgb8
            };
            image::ImageEncoder::write_image(encoder, &raw, px_w, px_h, color)
                .context("编码 PNG 失败")?;
        }
        RasterFormat::Jpeg { quality } => {
            let encoder =
                image::codecs::jpeg::JpegEncoder::new_with_quality(&mut encoded, quality.clamp(50, 100));
            image::ImageEncoder::write_image(
                encoder,
                &raw,
                px_w,
                px_h,
                image::ExtendedColorType::Rgb8,
            )
            .context("编码 JPEG 失败")?;
        }
    }
    Ok((px_w, px_h, encoded))
}

/// 将单页矢量显示列表 `Out` 光栅化为指定 DPI（如 150 / 300 DPI）的高清 PNG 字节流
pub fn render_out_to_png_bytes(width_pt: f32, height_pt: f32, dpi: u32, out: &Out) -> Result<Vec<u8>> {
    let dpi = dpi.clamp(72, 600) as f32;
    let (_, _, bytes) = render_out_to_image_bytes_banded(
        width_pt,
        height_pt,
        RasterOptions {
            dpi,
            format: RasterFormat::Png {
                transparent_bg: false,
            },
            monochrome: false,
        },
        out,
        None,
        |_, _| {},
    )?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn devmodew_layout_matches_win32_220_bytes() {
        assert_eq!(std::mem::size_of::<win_gdi::DevModeW>(), 220);
    }

    #[cfg(windows)]
    #[test]
    fn rejected_driver_data_cannot_set_job_controls() {
        let mut bytes = vec![0; std::mem::size_of::<win_gdi::DevModeW>()];
        assert!(win_gdi::mode_header(&bytes).is_err());
        bytes[68..70].copy_from_slice(&220u16.to_le_bytes());
        bytes[70..72].copy_from_slice(&100u16.to_le_bytes());
        assert!(win_gdi::mode_header(&bytes).is_err());
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires local Microsoft Print To PDF, pdfinfo, and Python with pypdf"]
    fn microsoft_pdf_job_preserves_mixed_paper_sizes() {
        use std::ptr::{null, null_mut};
        #[link(name = "winspool")]
        unsafe extern "system" {
            fn GetPrinterDriverW(printer: win_gdi::HANDLE, env: *const u16, level: u32,
                buffer: *mut u8, length: u32, required: *mut u32) -> i32;
        }
        let env = crate::test_env::TestEnv::new("native-mixed-paper");
        let mut opts = NativePrintOptions { printer: "Microsoft Print to PDF".into(), ..Default::default() };
        // Check the installed driver as well as the queue name before any job is submitted.
        unsafe {
            let name = win_gdi::to_wide(&opts.printer);
            let mut printer = null_mut();
            assert_ne!(win_gdi::OpenPrinterW(name.as_ptr(), &mut printer, null()), 0);
            let mut size = 0;
            GetPrinterDriverW(printer, null(), 1, null_mut(), 0, &mut size);
            let mut buffer = vec![0; size as usize];
            let ok = GetPrinterDriverW(printer, null(), 1, buffer.as_mut_ptr(), size, &mut size);
            win_gdi::ClosePrinter(printer);
            assert_ne!(ok, 0);
            let address = buffer.as_ptr().cast::<*const u16>().read_unaligned() as usize;
            let end = buffer.as_ptr() as usize + buffer.len();
            assert!(address >= buffer.as_ptr() as usize && address + 2 <= end);
            let words = std::slice::from_raw_parts(address as *const u16, (end - address) / 2);
            let nul = words.iter().position(|&w| w == 0).unwrap();
            assert_eq!(String::from_utf16(&words[..nul]).unwrap(), "Microsoft Print To PDF");
        }
        // Reuse driver-private bytes just as PrintDlgEx would when its user
        // confirms the queue and properties before a mixed-media job.
        opts.devmode_override = Some(DriverSettings {
            printer: opts.printer.clone(),
            bytes: win_gdi::build_devmode(&opts.printer, Some((9, false)), &opts).unwrap(),
        });
        let mut drawing = Out::default();
        drawing.texts.push(sheetcore::print::TextOp::simple(48., 48., 9., "营业收入 12,345.67".into(),
            [0, 0, 192], false, false, 0.));
        drawing.lines.push((46., 45., 160., 45., 0.35, [192, 0, 0]));
        let (w4, h4) = sheetcore::page::paper_pt(9);
        let (w3, h3) = sheetcore::page::paper_pt(8);
        assert!(win_gdi::build_devmode(&opts.printer, Some((u16::MAX, false)), &opts).is_err());
        let pages = [
            PrintPageJob { width_pt: w4, height_pt: h4, paper_code: 9, landscape: false, black_and_white: false, out: &drawing },
            PrintPageJob { width_pt: h3, height_pt: w3, paper_code: 8, landscape: true, black_and_white: true, out: &drawing },
            PrintPageJob { width_pt: w4, height_pt: h4, paper_code: 9, landscape: false, black_and_white: false, out: &drawing },
        ];
        let path = env.root().join("mixed.pdf");
        print_pages_to_device("CELLAN mixed media test", &pages, &opts, Some(&path)).unwrap();
        let started = std::time::Instant::now();
        loop {
            let info = std::process::Command::new("pdfinfo")
                .args(["-f", "1", "-l", "3"]).arg(&path).output().expect("pdfinfo");
            if info.status.success() {
                let text = String::from_utf8_lossy(&info.stdout);
                eprintln!("{text}");
                let sizes: Vec<_> = text.lines().filter(|l| l.starts_with("Page") && l.contains("size:"))
                    .map(|l| l.split_once("size:").unwrap().1.trim()).collect();
                assert_eq!(sizes.len(), 3);
                for (line, page) in sizes.into_iter().zip(&pages) {
                    let dims: Vec<_> = line.split_whitespace().take(3).collect();
                    let w = dims[0].parse::<f32>().unwrap();
                    let h = dims[2].parse::<f32>().unwrap();
                    assert!((w - page.width_pt).abs() < 4. && (h - page.height_pt).abs() < 4., "{line}");
                }
                break;
            }
            assert!(started.elapsed().as_secs() < 20, "{}", String::from_utf8_lossy(&info.stderr));
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        // Verify the emitted vector operations. Checking DEVMODE alone misses
        // drivers that accept a grayscale request and emit coloured output.
        let check = std::process::Command::new("python").arg("-c").arg(r#"
import sys
from pypdf import PdfReader
book = PdfReader(sys.argv[1])
for page, colour in zip(book.pages, [True, False, True], strict=True):
    assert "营业收入12,345.67" in page.extract_text().replace(" ", "")
    assert not page.images and page["/Resources"]["/Font"]
    operations = page.get_contents().operations
    assert any(op in (b"S", b"s", b"f", b"f*", b"B", b"B*") for _, op in operations)
    colours = [args for args, op in operations if op in (b"rg", b"RG", b"sc", b"SC", b"scn", b"SCN")
               and len(args) == 3 and all(isinstance(x, (int, float)) for x in args)]
    assert any(max(rgb) - min(rgb) > 0.02 for rgb in colours) == colour
"#).arg(&path).output().expect("python with pypdf");
        assert!(check.status.success(), "{}", String::from_utf8_lossy(&check.stderr));
    }
    #[cfg(windows)]
    #[test]
    fn gdi_fits_amount_within_its_reserved_advance_before_clipping() {
        let _env = crate::test_env::TestEnv::new("gdi-amount");
        let mut out = Out::default();
        let mut t = sheetcore::print::TextOp::simple(
            10.0, 10.0, 11.0, "24,326.33".into(), [0, 0, 0], false, false, 0.0,
        );
        t.clip = Some([0.0, 0.0, 100.0, 30.0]);
        t.layout_width = Some(40.0);
        out.texts.push(t);
        let png = render_out_to_png_bytes(100.0, 30.0, 288, &out).unwrap();
        let img = image::load_from_memory(&png).unwrap().to_rgb8();
        let right = img.enumerate_pixels()
            .filter_map(|(x, _, p)| (p[0] < 128).then_some(x))
            .max().expect("amount rendered");
        assert!((184..=204).contains(&right), "expected right edge near 50pt, got {right}px");
    }

    #[test]
    fn render_out_to_png_produces_valid_high_dpi_image() {
        let mut out = Out::default();
        out.rects.push((36.0, 700.0, 200.0, 40.0, [24, 92, 168]));
        out.lines.push((36.0, 680.0, 500.0, 680.0, 1.5, [0, 0, 0]));
        out.styled_lines.push(sheetcore::print::StyledLine {
            x1: 36.0,
            y1: 660.0,
            x2: 500.0,
            y2: 660.0,
            width: 1.0,
            color: [180, 30, 30],
            dash: vec![4.0, 2.0],
        });
        out.texts.push(sheetcore::print::TextOp::simple(
            42.0,
            712.0,
            14.0,
            "CELLAN 原生高清财务报表 123,456.78".into(),
            [255, 255, 255],
            true,
            false,
            0.0,
        ));
        out.watermarks.push(sheetcore::print::WatermarkOp {
            x: 297.0,
            y: 420.0,
            size: 42.0,
            text: "机密文件".into(),
            color: [148, 163, 184],
            angle_deg: 35.0,
            opacity: 0.2,
        });

        let png = render_out_to_png_bytes(595.28, 841.89, 150, &out).expect("render png");
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        let decoded = image::load_from_memory(&png).expect("decode png").to_rgb8();
        assert_eq!(decoded.width(), 1240);
        assert_eq!(decoded.height(), 1754);
        // 确认页面并非纯白（包含绘制的蓝底矩形、线条、文字与水印像素）
        let non_white = decoded
            .pixels()
            .filter(|p| p[0] < 250 || p[1] < 250 || p[2] < 250)
            .count();
        assert!(non_white > 10_000, "rendered PNG should contain visible vector elements, got {non_white} pixels");
    }

    #[test]
    fn streaming_gdi_print_rejects_empty_and_unavailable_printer_before_pulling_pages() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        let opts = NativePrintOptions {
            printer: "__CELLAN_NONEXISTENT_STREAMING_TEST_PRINTER__".into(),
            ..Default::default()
        };
        let empty: Vec<Result<StreamingPage<'static>>> = Vec::new();
        assert!(
            print_pages_gdi_streaming("Empty", &[], empty, &opts).is_err(),
            "empty media_specs must fail"
        );

        let (w4, h4) = sheetcore::page::paper_pt(9);
        let spec = PrintPageSpec {
            width_pt: w4,
            height_pt: h4,
            paper_code: 9,
            landscape: false,
            black_and_white: false,
        };
        let pulled = Arc::new(AtomicUsize::new(0));
        let pulled_in_iter = pulled.clone();
        let lazy_pages = (0..10).map(move |_| {
            pulled_in_iter.fetch_add(1, Ordering::SeqCst);
            Ok(StreamingPage {
                spec,
                out: PageOut::Owned(Out::default()),
            })
        });
        let err = print_pages_gdi_streaming("LazyCheck", &[spec], lazy_pages, &opts);
        assert!(err.is_err(), "nonexistent printer must fail before printing");
        assert_eq!(
            pulled.load(Ordering::SeqCst),
            0,
            "streaming GDI print must validate printer/DEVMODE before pulling any Out page"
        );
    }

    #[test]
    fn render_out_to_png_applies_floating_picture_flip_before_rotation() {
        // 40x40 4-quadrant PNG: TL=Red, TR=Green, BL=Blue, BR=Yellow.
        let mut src = image::RgbImage::new(40, 40);
        for y in 0..40 {
            for x in 0..40 {
                let px = match (x < 20, y < 20) {
                    (true, true) => image::Rgb([240, 20, 20]),
                    (false, true) => image::Rgb([20, 220, 20]),
                    (true, false) => image::Rgb([20, 60, 240]),
                    (false, false) => image::Rgb([240, 220, 20]),
                };
                src.put_pixel(x, y, px);
            }
        }
        let mut png_cur = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(src)
            .write_to(&mut png_cur, image::ImageFormat::Png)
            .unwrap();
        let png_bytes = sheetcore::print::SharedImageBytes::from_arc(std::sync::Arc::new(
            png_cur.into_inner(),
        ));

        let render_quadrants = |xform: sheetcore::print::PrintImageTransform| {
            let mut out = Out::default();
            out.images.push((0.0, 0.0, 100.0, 100.0, "quad".into(), png_bytes.clone(), "png".into()));
            out.image_transforms.push(xform);
            let rendered = render_out_to_png_bytes(100.0, 100.0, 72, &out).expect("render png");
            let img = image::load_from_memory(&rendered).expect("decode rendered").to_rgb8();
            let (w, h) = img.dimensions();
            let sample = |fx: f32, fy: f32| *img.get_pixel((w as f32 * fx) as u32, (h as f32 * fy) as u32);
            (sample(0.25, 0.25), sample(0.75, 0.25), sample(0.25, 0.75), sample(0.75, 0.75))
        };
        let is_red = |p: image::Rgb<u8>| p[0] > 180 && p[1] < 80 && p[2] < 80;
        let is_green = |p: image::Rgb<u8>| p[1] > 170 && p[0] < 80 && p[2] < 80;
        let is_blue = |p: image::Rgb<u8>| p[2] > 180 && p[0] < 80 && p[1] < 110;
        let is_yellow = |p: image::Rgb<u8>| p[0] > 180 && p[1] > 170 && p[2] < 80;

        // 1. Horizontal flip: TL=Green, TR=Red, BL=Yellow, BR=Blue.
        let (tl, tr, bl, br) = render_quadrants(sheetcore::print::PrintImageTransform {
            flip_h: true,
            ..Default::default()
        });
        assert!(is_green(tl) && is_red(tr) && is_yellow(bl) && is_blue(br), "flip_h: {tl:?} {tr:?} {bl:?} {br:?}");

        // 2. Vertical flip: TL=Blue, TR=Yellow, BL=Red, BR=Green.
        let (tl, tr, bl, br) = render_quadrants(sheetcore::print::PrintImageTransform {
            flip_v: true,
            ..Default::default()
        });
        assert!(is_blue(tl) && is_yellow(tr) && is_red(bl) && is_green(br), "flip_v: {tl:?} {tr:?} {bl:?} {br:?}");

        // 3. flip_h BEFORE 90° CW rotation (matches OOXML & canvas):
        //    after flip_h: TL=Green, TR=Red, BL=Yellow, BR=Blue
        //    after 90° CW: TL=Yellow, TR=Green, BR=Red, BL=Blue.
        let (tl, tr, bl, br) = render_quadrants(sheetcore::print::PrintImageTransform {
            rot_deg: 90.0,
            flip_h: true,
            ..Default::default()
        });
        assert!(is_yellow(tl) && is_green(tr) && is_blue(bl) && is_red(br), "flip_h+rot90: {tl:?} {tr:?} {bl:?} {br:?}");
    }

    #[test]
    fn printed_photos_stand_upright_like_on_the_screen() {
        let print = |photo: &[u8], w: f32, h: f32, transform| {
            let mut out = Out::default();
            let bytes = sheetcore::print::SharedImageBytes::from_arc(std::sync::Arc::new(photo.to_vec()));
            out.images.push((0.0, 0.0, w, h, "photo".into(), bytes, "jpg".into()));
            out.image_transforms.push(transform);
            let png = render_out_to_png_bytes(w, h, 72, &out).expect("render png");
            let img = image::load_from_memory(&png).expect("decode").to_rgb8();
            let (w, h) = img.dimensions();
            // The stored pixels are red in the top left quarter and blue elsewhere.
            [(1, 1), (3, 1), (1, 3), (3, 3)].map(|(x, y)| img.get_pixel(w * x / 4, h * y / 4)[0] > 130)
        };
        for orientation in 1..=8u8 {
            let photo = crate::image_cache::make_exif_jpeg_for_test(80, 40, orientation);
            assert_eq!(
                sheetcore::image_embed::exif_orientation(&photo),
                crate::image_cache::image_orientation(&photo).to_exif(),
                "PDF export reads the same tag as the screen"
            );
            let screen = crate::image_cache::ImgCache::decode_color_image(&photo, 0).unwrap();
            let [sw, sh] = screen.size;
            let shown = [(1, 1), (3, 1), (1, 3), (3, 3)]
                .map(|(x, y)| screen.pixels[sh * y / 4 * sw + sw * x / 4].r() > 130);
            assert_eq!(shown.iter().filter(|red| **red).count(), 1);

            let (w, h) = (sw as f32 * 2.0, sh as f32 * 2.0);
            assert_eq!(print(&photo, w, h, Default::default()), shown, "orientation {orientation}");
            // Turned upside down by the user, on top of the upright photo.
            let turned = sheetcore::print::PrintImageTransform { rot_deg: 180.0, ..Default::default() };
            let [a, b, c, d] = shown;
            assert_eq!(print(&photo, w, h, turned), [d, c, b, a], "orientation {orientation}, turned");
        }
    }

    #[test]
    fn utf16_gdi_chunks_handles_boundaries_surrogates_and_32767_limit() {
        // 空串与短串
        assert!(utf16_gdi_chunks(&[]).next().is_none());
        let short: Vec<u16> = "hello".encode_utf16().collect();
        let short_chunks: Vec<&[u16]> = utf16_gdi_chunks(&short).collect();
        assert_eq!(short_chunks, vec![short.as_slice()]);

        // 恰好 8,192 码元：单块零切分
        let exact_8192: Vec<u16> = "A".repeat(8192).encode_utf16().collect();
        let exact_chunks: Vec<&[u16]> = utf16_gdi_chunks(&exact_8192).collect();
        assert_eq!(exact_chunks.len(), 1);
        assert_eq!(exact_chunks[0].len(), 8192);

        // 8,193 码元：切成 8192 + 1
        let over_by_one: Vec<u16> = "B".repeat(8193).encode_utf16().collect();
        let over_chunks: Vec<usize> = utf16_gdi_chunks(&over_by_one).map(<[u16]>::len).collect();
        assert_eq!(over_chunks, vec![8192, 1]);

        // 代理对跨 8191..8192 边界：必须回退至 8191 保持高/低代理完整
        let straddle_src = format!("{}😀tail", "a".repeat(8191));
        let straddle_w: Vec<u16> = straddle_src.encode_utf16().collect();
        assert_eq!(straddle_w.len(), 8191 + 2 + 4);
        assert!((0xD800..=0xDBFF).contains(&straddle_w[8191]));
        let straddle_chunks: Vec<&[u16]> = utf16_gdi_chunks(&straddle_w).collect();
        assert_eq!(
            straddle_chunks.iter().map(|c| c.len()).collect::<Vec<_>>(),
            vec![8191, 6]
        );
        let rejoined: String = straddle_chunks
            .iter()
            .map(|c| {
                assert!(c.len() <= GDI_EXT_TEXT_OUT_MAX_CHARS);
                String::from_utf16(c).expect("chunk must not split UTF-16 surrogate pair")
            })
            .collect();
        assert_eq!(rejoined, straddle_src);

        // 代理对恰好结束于 8190..8191：不应多余回退，首块完整取 8192
        let aligned_src = format!("{}😀x", "a".repeat(8190));
        let aligned_w: Vec<u16> = aligned_src.encode_utf16().collect();
        let aligned_chunks: Vec<&[u16]> = utf16_gdi_chunks(&aligned_w).collect();
        assert_eq!(
            aligned_chunks.iter().map(|c| c.len()).collect::<Vec<_>>(),
            vec![8192, 1]
        );
        let aligned_rejoined: String = aligned_chunks
            .iter()
            .map(|c| String::from_utf16(c).expect("aligned surrogate chunk valid"))
            .collect();
        assert_eq!(aligned_rejoined, aligned_src);

        // 连续多次跨界代理对
        let multi_src = format!(
            "{}😀{}🚀{}🎉end",
            "a".repeat(8191),
            "b".repeat(8189),
            "c".repeat(8189)
        );
        let multi_w: Vec<u16> = multi_src.encode_utf16().collect();
        let multi_chunks: Vec<&[u16]> = utf16_gdi_chunks(&multi_w).collect();
        assert_eq!(
            multi_chunks.iter().map(|c| c.len()).collect::<Vec<_>>(),
            vec![8191, 8191, 8191, 5]
        );
        let multi_rejoined: String = multi_chunks
            .iter()
            .map(|c| String::from_utf16(c).expect("multi-boundary surrogate chunk valid"))
            .collect();
        assert_eq!(multi_rejoined, multi_src);

        // Excel 单格上限 32,767 ASCII 与含代理对 32,767 码元
        let max_ascii: Vec<u16> = "X".repeat(32_767).encode_utf16().collect();
        let max_ascii_lens: Vec<usize> = utf16_gdi_chunks(&max_ascii).map(<[u16]>::len).collect();
        assert_eq!(max_ascii_lens, vec![8192, 8192, 8192, 8191]);
        assert_eq!(max_ascii_lens.iter().sum::<usize>(), 32_767);

        let max_emoji_src = format!("a{}", "😀".repeat(16_383));
        let max_emoji_w: Vec<u16> = max_emoji_src.encode_utf16().collect();
        assert_eq!(max_emoji_w.len(), 32_767);
        let max_emoji_chunks: Vec<&[u16]> = utf16_gdi_chunks(&max_emoji_w).collect();
        assert_eq!(
            max_emoji_chunks.iter().map(|c| c.len()).collect::<Vec<_>>(),
            vec![8191, 8192, 8192, 8192]
        );
        let max_emoji_rejoined: String = max_emoji_chunks
            .iter()
            .map(|c| String::from_utf16(c).expect("32767 emoji chunk valid"))
            .collect();
        assert_eq!(max_emoji_rejoined, max_emoji_src);

        // 畸形孤立高代理与最小块上限=1：保证严格前进不死循环
        let mut lone_high = vec![0x0041u16; 8191];
        lone_high.push(0xD800);
        lone_high.push(0x0042);
        let lone_chunks: Vec<&[u16]> = utf16_gdi_chunks(&lone_high).collect();
        assert_eq!(
            lone_chunks.iter().map(|c| c.len()).collect::<Vec<_>>(),
            vec![8191, 2]
        );
        let flat: Vec<u16> = lone_chunks.into_iter().flatten().copied().collect();
        assert_eq!(flat, lone_high);

        let tiny = Utf16GdiChunks {
            rest: &[0xD83D, 0xDE00],
            max_units: 1,
        };
        assert_eq!(tiny.map(<[u16]>::len).collect::<Vec<_>>(), vec![1, 1]);

        // 水平与旋转文本动态分块上限（避开 GDI 旋转字形 ~65,536 px 进距限制）
        assert_eq!(gdi_ext_text_out_chunk_limit(-16, 0), GDI_EXT_TEXT_OUT_MAX_CHARS);
        assert_eq!(gdi_ext_text_out_chunk_limit(-200, 0), GDI_EXT_TEXT_OUT_MAX_CHARS);
        assert_eq!(gdi_ext_text_out_chunk_limit(-1, 250), GDI_EXT_TEXT_OUT_MAX_CHARS);
        assert_eq!(gdi_ext_text_out_chunk_limit(0, 250), GDI_EXT_TEXT_OUT_MAX_CHARS);
        assert_eq!(gdi_ext_text_out_chunk_limit(-16, 250), 2048);
        assert_eq!(gdi_ext_text_out_chunk_limit(-64, 250), 512);
        assert_eq!(gdi_ext_text_out_chunk_limit(-200, 250), 163);
        assert_eq!(gdi_ext_text_out_chunk_limit(-350, -450), 93);
        assert_eq!(gdi_ext_text_out_chunk_limit(-2000, 350), 16);
        assert_eq!(gdi_ext_text_out_chunk_limit(-32_767, 250), 2);
        assert_eq!(gdi_ext_text_out_chunk_limit(i32::MIN, 250), 2);

        // 旋转收紧分块上限下同样不拆断代理对（h=-64 -> max_units=512，边界 511..512 处放代理对）
        let rot_limit = gdi_ext_text_out_chunk_limit(-64, 250);
        let rot_src = format!("{}😀rest", "w".repeat(rot_limit - 1));
        let rot_w: Vec<u16> = rot_src.encode_utf16().collect();
        let rot_chunks: Vec<&[u16]> = utf16_gdi_chunks_with_limit(&rot_w, rot_limit).collect();
        assert_eq!(
            rot_chunks.iter().map(|c| c.len()).collect::<Vec<_>>(),
            vec![rot_limit - 1, 6]
        );
        let rot_rejoined: String = rot_chunks
            .iter()
            .map(|c| String::from_utf16(c).expect("rotated chunk must keep surrogate pair intact"))
            .collect();
        assert_eq!(rot_rejoined, rot_src);
    }

    #[test]
    fn gdi_coord_conversion_saturates_and_clamps_extreme_values() {
        let sx = 300.0_f32 / 72.0;
        let sy = 300.0_f32 / 72.0;
        let ph = 841.89_f32;

        // 常规坐标精确映射
        assert_eq!(pt_to_gdi_x(72.0, sx, 0), 300);
        assert_eq!(pt_to_gdi_x(72.0, sx, 15), 285);
        assert_eq!(pt_to_gdi_y(72.0, 842.0, 1.0, 20), 750);

        // 极端正向/负向/NaN 坐标配合非零与极值偏移，永不 panic/回绕，始终位于 NT GDI 28 位安全区间
        for &off in &[0, 128, -128, 2048, i32::MAX, i32::MIN] {
            assert_eq!(pt_to_gdi_x(f32::MAX, sx, off), GDI_COORD_MAX);
            assert_eq!(pt_to_gdi_x(1e15, sx, off), GDI_COORD_MAX);
            assert_eq!(pt_to_gdi_x(f32::INFINITY, sx, off), GDI_COORD_MAX);
            assert_eq!(pt_to_gdi_x(-1e15, sx, off), GDI_COORD_MIN);
            assert_eq!(pt_to_gdi_x(f32::MIN, sx, off), GDI_COORD_MIN);
            assert_eq!(pt_to_gdi_x(f32::NEG_INFINITY, sx, off), GDI_COORD_MIN);
            assert_eq!(pt_to_gdi_x(f32::NAN, sx, off), 0);

            // Y 轴反向（ph_pt - y_pt）
            assert_eq!(pt_to_gdi_y(f32::MAX, ph, sy, off), GDI_COORD_MIN);
            assert_eq!(pt_to_gdi_y(1e15, ph, sy, off), GDI_COORD_MIN);
            assert_eq!(pt_to_gdi_y(f32::INFINITY, ph, sy, off), GDI_COORD_MIN);
            assert_eq!(pt_to_gdi_y(-1e15, ph, sy, off), GDI_COORD_MAX);
            assert_eq!(pt_to_gdi_y(f32::MIN, ph, sy, off), GDI_COORD_MAX);
            assert_eq!(pt_to_gdi_y(f32::NEG_INFINITY, ph, sy, off), GDI_COORD_MAX);
            assert_eq!(pt_to_gdi_y(f32::NAN, ph, sy, off), 0);
        }

        // 零坐标搭配极值偏移（i32::MIN / i32::MAX）经 saturating_sub 后正确夹紧
        assert_eq!(pt_to_gdi_x(0.0, sx, i32::MIN), GDI_COORD_MAX);
        assert_eq!(pt_to_gdi_x(0.0, sx, i32::MAX), GDI_COORD_MIN);
        assert_eq!(pt_to_gdi_y(ph, ph, sy, i32::MIN), GDI_COORD_MAX);
        assert_eq!(pt_to_gdi_y(ph, ph, sy, i32::MAX), GDI_COORD_MIN);

        // band_visible_y 与 line_band_pad 饱和算术边界
        assert!(band_visible_y(None, i32::MIN, i32::MAX, i32::MAX));
        assert!(band_visible_y(Some(2048), 0, 100, 4));
        assert!(!band_visible_y(Some(2048), -100, -10, 4));
        assert!(!band_visible_y(Some(2048), 2060, 2100, 4));
        assert!(band_visible_y(Some(2048), -100, 100, i32::MAX));
        assert!(band_visible_y(Some(2048), 10, 20, i32::MIN));
        assert!(band_visible_y(Some(i32::MAX), 0, 10, 4));

        assert_eq!(line_band_pad(1.0, 1.0), 5);
        assert_eq!(line_band_pad(0.0, sy), 4);
        assert_eq!(line_band_pad(-5.0, sy), 4);
        assert_eq!(line_band_pad(f32::NAN, sy), 4);
        assert_eq!(line_band_pad(f32::INFINITY, 0.0), 4);
        assert_eq!(line_band_pad(f32::MAX, sy), i32::MAX);
    }

    #[cfg(windows)]
    #[test]
    fn gdi_raster_renders_32767_char_text_and_long_watermark_and_restores_text_align() {
        let mut out = Out::default();
        let mut long_op = sheetcore::print::TextOp::simple(
            12.0,
            100.0,
            12.0,
            "A".repeat(32_767),
            [0, 0, 0],
            false,
            false,
            0.0,
        );
        long_op.clip = Some([10.0, 90.0, 280.0, 36.0]);
        out.texts.push(long_op);
        // 紧随超长文本后的短文本位于完全独立的 Y 区间且无裁剪：
        // 若 TA_UPDATECP 未恢复或 SaveDC/RestoreDC 失衡，此条短文本会被推到屏幕外或被裁剪掉。
        out.texts.push(sheetcore::print::TextOp::simple(
            12.0,
            24.0,
            14.0,
            "FOLLOWUP".into(),
            [0, 0, 0],
            true,
            false,
            0.0,
        ));

        let png = render_out_to_png_bytes(300.0, 140.0, 72, &out).expect("render 32767-char text");
        let img = image::load_from_memory(&png).expect("decode png").to_rgb8();

        let mut long_dark = 0usize;
        for y in 14..50 {
            for x in 10..290 {
                let p = img.get_pixel(x, y);
                if p[0] < 200 || p[1] < 200 || p[2] < 200 {
                    long_dark += 1;
                }
            }
        }
        assert!(
            long_dark > 50,
            "32,767-char cell text must render visible pixels via chunked ExtTextOutW, got {long_dark}"
        );

        let mut followup_dark = 0usize;
        for y in 95..128 {
            for x in 10..160 {
                let p = img.get_pixel(x, y);
                if p[0] < 200 || p[1] < 200 || p[2] < 200 {
                    followup_dark += 1;
                }
            }
        }
        assert!(
            followup_dark > 20,
            "subsequent text after chunked ExtTextOutW must render at its own (gx, gy), got {followup_dark}"
        );

        // 超长旋转水印同样不得因 >8,192 码元被 GDI 静默丢弃
        let mut wm_out = Out::default();
        wm_out.watermarks.push(sheetcore::print::WatermarkOp {
            x: 20.0,
            y: 30.0,
            size: 16.0,
            text: "W".repeat(9_000),
            color: [20, 20, 20],
            angle_deg: 25.0,
            opacity: 0.8,
        });
        let wm_png = render_out_to_png_bytes(300.0, 140.0, 72, &wm_out).expect("render long watermark");
        let wm_img = image::load_from_memory(&wm_png).expect("decode wm png").to_rgb8();
        let wm_dark = wm_img
            .pixels()
            .filter(|p| p[0] < 240 || p[1] < 240 || p[2] < 240)
            .count();
        assert!(
            wm_dark > 50,
            "rotated >8,192-char watermark must render visible pixels, got {wm_dark}"
        );

        // 300 DPI 下大号旋转单元格文本（h_px = -64, esc = 250, 2,500 字符 > 1,024 旋转阈值）
        let mut rot_out = Out::default();
        rot_out.texts.push(sheetcore::print::TextOp::simple(
            10.0,
            15.0,
            15.36,
            "W".repeat(2_500),
            [0, 0, 0],
            false,
            false,
            25.0,
        ));
        let rot_png = render_out_to_png_bytes(100.0, 60.0, 300, &rot_out)
            .expect("render 300dpi rotated long text");
        let rot_img = image::load_from_memory(&rot_png)
            .expect("decode 300dpi rotated png")
            .to_rgb8();
        let rot_dark = rot_img
            .pixels()
            .filter(|p| p[0] < 200 || p[1] < 200 || p[2] < 200)
            .count();
        assert!(
            rot_dark > 500,
            "300 DPI rotated text (h=-64, 2,500 chars) must render visible pixels via dynamic chunking, got {rot_dark}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn gdi_raster_survives_extreme_emu_coordinates_without_panic() {
        // 1) 页面外极端 EMU / NaN 图元不得引发溢出/panic，也不得污染或错误裁剪正常可见区域
        let mut out = Out::default();
        out.rects.push((f32::MAX, 10.0, 20.0, 20.0, [255, 0, 0]));
        out.rects.push((-1e15, -1e15, 20.0, 20.0, [255, 0, 0]));
        out.rects.push((f32::NAN, f32::NAN, 20.0, 20.0, [255, 0, 0]));
        out.alpha_rects
            .push((1e15, f32::MAX, 50.0, 50.0, [0, 255, 0], 0.5));
        out.polys.push((
            vec![(f32::MAX, -1e15), (-1e15, -1e15), (0.0, -2e15)],
            [100, 100, 100],
        ));
        out.images.push((
            f32::MAX,
            -1e15,
            f32::MAX,
            f32::MAX,
            "extreme.png".into(),
            sheetcore::print::SharedImageBytes(std::sync::Arc::new(Vec::new())),
            "png".into(),
        ));
        out.lines
            .push((-1e15, f32::MAX, f32::MAX, f32::MAX, f32::MAX, [0, 0, 0]));
        out.styled_lines.push(sheetcore::print::StyledLine {
            x1: -1e15,
            y1: -1e15,
            x2: f32::MAX,
            y2: -1e15,
            width: f32::MAX,
            color: [0, 0, 0],
            dash: vec![f32::MAX; 24],
        });
        out.stroke_polys.push(sheetcore::print::StrokePoly {
            pts: vec![(-1e15, -1e15), (f32::MAX, -1e15)],
            width: f32::INFINITY,
            color: [0, 0, 0],
            dash: vec![f32::NAN],
        });
        let mut bad_text = sheetcore::print::TextOp::simple(
            -1e15,
            -1e15,
            f32::MAX,
            "extreme".into(),
            [0, 0, 0],
            false,
            false,
            f32::NAN,
        );
        bad_text.clip = Some([f32::MAX, -1e15, f32::NAN, f32::MAX]);
        out.texts.push(bad_text);
        out.watermarks.push(sheetcore::print::WatermarkOp {
            x: f32::MAX,
            y: -1e15,
            size: f32::MAX,
            text: "EXTREME".into(),
            color: [120, 120, 120],
            angle_deg: f32::INFINITY,
            opacity: 0.3,
        });
        // 正常可见蓝色矩形用于确认极端图元不会破坏后续正常绘制
        out.rects.push((20.0, 20.0, 60.0, 40.0, [20, 80, 200]));

        let png = render_out_to_png_bytes(200.0, 120.0, 72, &out).expect("render extreme coords");
        let img = image::load_from_memory(&png).expect("decode png").to_rgb8();
        assert_eq!(img.get_pixel(50, 80).0, [20, 80, 200]);

        // 2) 横跨画布的对角极值/NaN 线与多边形同样不得触发溢出或 GDI 异常
        let mut crossing = Out::default();
        crossing.polys.push((
            vec![(f32::MAX, -1e15), (-1e15, f32::MAX), (f32::NAN, 0.0)],
            [100, 100, 100],
        ));
        crossing
            .lines
            .push((-1e15, f32::MAX, f32::MAX, -1e15, f32::MAX, [0, 0, 0]));
        crossing.styled_lines.push(sheetcore::print::StyledLine {
            x1: f32::NAN,
            y1: -1e15,
            x2: f32::MAX,
            y2: f32::INFINITY,
            width: f32::MAX,
            color: [0, 0, 0],
            dash: vec![f32::MAX; 24],
        });
        let crossing_png =
            render_out_to_png_bytes(200.0, 120.0, 72, &crossing).expect("render crossing extremes");
        assert!(crossing_png.starts_with(b"\x89PNG\r\n\x1a\n"));
    }

    #[cfg(windows)]
    #[test]
    fn dib_band_validates_dimensions_and_gdi_handle_sentinel() {
        assert!(!win_gdi::is_valid_gdi_obj(std::ptr::null_mut()));
        assert!(!win_gdi::is_valid_gdi_obj(win_gdi::HGDI_ERROR));
        assert!(win_gdi::is_valid_gdi_obj(1usize as win_gdi::HGDIOBJ));

        assert!(DibBand::new(0, 16).is_err());
        assert!(DibBand::new(16, 0).is_err());
        assert!(DibBand::new(u32::MAX, 16).is_err());
        assert!(DibBand::new(16, (i32::MAX as u32) + 1).is_err());

        let band = DibBand::new(32, 24).expect("valid 32x24 DIB band");
        assert!(!band.hdc.is_null());
        assert!(!band.hbmp.is_null());
        assert!(!band.bits.is_null());
        assert!(win_gdi::is_valid_gdi_obj(band.old));
        assert_eq!(band.bytes(24).len(), 32 * 24 * 4);
    }
}
