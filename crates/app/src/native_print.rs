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
pub use dialog::system_print_dialog;

#[derive(Clone, Debug)]
pub struct DriverSettings {
    pub printer: String,
    pub bytes: Vec<u8>,
}

pub struct DialogSelection {
    pub settings: DriverSettings,
    pub print: bool,
}

/// 打印作业硬件配置（直接写入 Win32 `DEVMODEW`）
#[derive(Clone, Debug)]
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
    pub const TA_LEFT: u32 = 0;
    pub const TA_CENTER: u32 = 6;
    pub const TA_BASELINE: u32 = 24;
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

    fn make_pen(width_px: i32, color: [u8; 3], dash_pt: &[f32], scale_x: f32) -> HPEN {
        let w = width_px.max(1);
        let cref = colorref(color);
        unsafe {
            if dash_pt.is_empty() {
                CreatePen(PS_SOLID, w, cref)
            } else {
                let mut pattern: Vec<u32> = dash_pt
                    .iter()
                    .map(|&d| (d * scale_x).round().max(1.0) as u32)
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
    ) {
        let sx = dpi_x / 72.0;
        let sy = dpi_y / 72.0;
        let to_x = |x_pt: f32| -> i32 { (x_pt * sx).round() as i32 - off_x };
        let to_y = |y_pt: f32| -> i32 { ((ph_pt - y_pt) * sy).round() as i32 - off_y };
        let band_visible = |y_top: i32, y_bot: i32, margin: i32| -> bool {
            match band_h_px {
                Some(bh) => y_bot >= -margin && y_top <= bh + margin,
                None => true,
            }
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
                let bg = CreateSolidBrush(self::colorref(bg_col));
                let r = RectI {
                    left: 0,
                    top: 0,
                    right: band_w_px.unwrap_or_else(|| (pw_pt * sx).round() as i32),
                    bottom: band_h_px.unwrap_or_else(|| (ph_pt * sy).round() as i32),
                };
                FillRect(hdc, &r, bg);
                DeleteObject(bg);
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
                        FillRect(hdc, &r, br);
                        DeleteObject(br);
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
                        FillRect(hdc, &r, br);
                        DeleteObject(br);
                    }
                }

                // 3. 填充多边形（饼图扇区、雷达面积、条件格式矢量图标、批注角标）
                let null_pen = GetStockObject(NULL_PEN);
                for (pts, rgb) in &out.polys {
                    if pts.len() < 3 {
                        continue;
                    }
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
                    let old_br = SelectObject(hdc, br);
                    let old_pen = SelectObject(hdc, null_pen);
                    Polygon(hdc, gpts.as_ptr(), gpts.len() as i32);
                    SelectObject(hdc, old_pen);
                    SelectObject(hdc, old_br);
                    DeleteObject(br);
                }

                // 4. 嵌入图片（PNG 全色型/JPEG/BMP/GIF → 裁剪/翻转/旋转 → 32 位 BGRA DIB → HALFTONE StretchDIBits）
                SetStretchBltMode(hdc, HALFTONE);
                for (idx, (x, y, w, h, _name, bytes, _ext)) in out.images.iter().enumerate() {
                    let sheetcore::print::PrintImageTransform {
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
                    let (rx, ry, rw, rh) = if near_ortho && (rot_quarter == 1 || rot_quarter == 3) {
                        let cx = *x + *w * 0.5;
                        let cy = *y + *h * 0.5;
                        (cx - *h * 0.5, cy - *w * 0.5, *h, *w)
                    } else {
                        (*x, *y, *w, *h)
                    };
                    let dx = to_x(rx);
                    let dy = to_y(ry + rh);
                    let dw = (to_x(rx + rw) - dx).max(1);
                    let dh = (to_y(ry) - dy).max(1);
                    if !band_visible(dy, dy + dh, 4) {
                        continue;
                    }
                    if let Ok(mut img) = image::load_from_memory(bytes) {
                        if crop.iter().any(|&v| v > 1e-4) {
                            let (ow, oh) = (img.width(), img.height());
                            if ow > 0 && oh > 0 {
                                let u0 = crop[0].clamp(0.0, 0.9);
                                let v0 = crop[1].clamp(0.0, 0.9);
                                let u1 = (1.0 - crop[2]).clamp((u0 + 0.02).min(1.0), 1.0);
                                let v1 = (1.0 - crop[3]).clamp((v0 + 0.02).min(1.0), 1.0);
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
                        let mut bgra = Vec::with_capacity((iw * ih * 4) as usize);
                        for p in rgba.pixels() {
                            let a = p[3] as f32 / 255.0;
                            let [r, g, b] = device_rgb(blend_over_bg([p[0], p[1], p[2]], a, bg_rgb));
                            bgra.extend_from_slice(&[b, g, r, 255]);
                        }
                        let bmi = BitmapInfo {
                            bmi_header: BitmapInfoHeader {
                                bi_size: std::mem::size_of::<BitmapInfoHeader>() as u32,
                                bi_width: iw as i32,
                                bi_height: -(ih as i32), // top-down DIB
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
                        StretchDIBits(
                            hdc,
                            dx,
                            dy,
                            dw,
                            dh,
                            0,
                            0,
                            iw as i32,
                            ih as i32,
                            bgra.as_ptr() as *const c_void,
                            &bmi,
                            DIB_RGB_COLORS,
                            SRCCOPY,
                        );
                    }
                }

                // 5. 实线（网格线、实线边框、双线边框、图表坐标轴、删除线/下划线）
                for &(x1, y1, x2, y2, lw, rgb) in &out.lines {
                    let gy1 = to_y(y1);
                    let gy2 = to_y(y2);
                    let pad = (lw * sy).ceil() as i32 + 4;
                    if !band_visible(gy1.min(gy2), gy1.max(gy2), pad) {
                        continue;
                    }
                    let pen = make_pen((lw * sx).round() as i32, device_rgb(rgb), &[], sx);
                    let old = SelectObject(hdc, pen);
                    MoveToEx(hdc, to_x(x1), gy1, null_mut());
                    LineTo(hdc, to_x(x2), gy2);
                    SelectObject(hdc, old);
                    DeleteObject(pen);
                }

                // 6. 虚线 / 点线 / 点划线边框与参考线
                for sl in &out.styled_lines {
                    let gy1 = to_y(sl.y1);
                    let gy2 = to_y(sl.y2);
                    let pad = (sl.width * sy).ceil() as i32 + 4;
                    if !band_visible(gy1.min(gy2), gy1.max(gy2), pad) {
                        continue;
                    }
                    let pen = make_pen((sl.width * sx).round() as i32, device_rgb(sl.color), &sl.dash, sx);
                    let old = SelectObject(hdc, pen);
                    MoveToEx(hdc, to_x(sl.x1), gy1, null_mut());
                    LineTo(hdc, to_x(sl.x2), gy2);
                    SelectObject(hdc, old);
                    DeleteObject(pen);
                }

                // 7. 描边折线（折线图、散点连线、迷你图趋势线）
                for sp in &out.stroke_polys {
                    if sp.pts.len() < 2 {
                        continue;
                    }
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
                    let pad = (sp.width * sy).ceil() as i32 + 4;
                    if !band_visible(min_y, max_y, pad) {
                        continue;
                    }
                    let pen = make_pen((sp.width * sx).round() as i32, device_rgb(sp.color), &sp.dash, sx);
                    let old = SelectObject(hdc, pen);
                    Polyline(hdc, gpts.as_ptr(), gpts.len() as i32);
                    SelectObject(hdc, old);
                    DeleteObject(pen);
                }

                // 8. 硬件矢量文字（含精准裁剪、旋转角度、粗体/斜体/单双下划线/删除线）
                SetTextAlign(hdc, TA_LEFT | TA_BASELINE);
                for t in &out.texts {
                    if t.text.is_empty() {
                        continue;
                    }
                    let gy = to_y(t.baseline);
                    let approx_h = ((t.size * sy).ceil() as i32).max(16);
                    if let Some([_, cy, _, ch]) = t.clip {
                        let ctop = to_y(cy + ch);
                        let cbot = to_y(cy);
                        if !band_visible(ctop, cbot, 4) {
                            continue;
                        }
                    } else if t.rotation.abs() <= 0.5 && !band_visible(gy - approx_h * 2, gy + approx_h, 8) {
                        continue;
                    }
                    let saved = if t.clip.is_some() { SaveDC(hdc) } else { 0 };
                    if let Some([cx, cy, cw, ch]) = t.clip {
                        IntersectClipRect(hdc, to_x(cx), to_y(cy + ch), to_x(cx + cw), to_y(cy));
                    }
                    let h_px = -((t.size * sy).round() as i32).max(1);
                    let esc = (t.rotation * 10.0).round() as i32;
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
                    let old_font = SelectObject(hdc, font);
                    SetTextColor(hdc, colorref(t.color));
                    let wide: Vec<u16> = t.text.encode_utf16().collect();
                    let gx = to_x(t.x);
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
                    SelectObject(hdc, old_font);
                    DeleteObject(font);
                    if saved > 0 {
                        RestoreDC(hdc, saved);
                    }
                }
            }

            // 9. 原生矢量水印（`emit_watermarks` 已把 `(wm.x, wm.y)` 换算为旋转后左基线原点，用 TA_LEFT 对齐 PDF）
            if (draw_watermarks || only_watermarks) && !out.watermarks.is_empty() {
                SetTextAlign(hdc, TA_LEFT | TA_BASELINE);
                for wm in &out.watermarks {
                    let h_px = -((wm.size * sy).round() as i32).max(2);
                    let esc = (wm.angle_deg * 10.0).round() as i32;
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
                    let old_font = SelectObject(hdc, font);
                    SetTextColor(hdc, colorref(blend_over_bg(wm.color, wm.opacity, bg_rgb)));
                    let wide: Vec<u16> = wm.text.encode_utf16().collect();
                    ExtTextOutW(
                        hdc,
                        to_x(wm.x),
                        to_y(wm.y),
                        0,
                        null(),
                        wide.as_ptr(),
                        wide.len() as u32,
                        null(),
                    );
                    SelectObject(hdc, old_font);
                    DeleteObject(font);
                }
            }
        }
    }
}

#[cfg(not(windows))]
pub fn system_print_dialog(_: &NativePrintOptions, _: (u16,bool)) -> Result<Option<DialogSelection>> {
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
    let dpi = dpi.clamp(12.0, 600.0);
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

        unsafe {
            let hdc = CreateCompatibleDC(null_mut());
            if hdc.is_null() {
                anyhow::bail!("无法创建离屏 GDI 上下文");
            }
            let bmi = BitmapInfo {
                bmi_header: BitmapInfoHeader {
                    bi_size: std::mem::size_of::<BitmapInfoHeader>() as u32,
                    bi_width: width as i32,
                    bi_height: -(height as i32), // top-down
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
                DeleteDC(hdc);
                anyhow::bail!("无法分配离屏 DIB 位图（{width}×{height}）");
            }
            let old = SelectObject(hdc, hbmp);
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

    let dpi = dpi.clamp(12.0, 600.0);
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
        let black_band = if transparent_bg {
            Some(DibBand::new(px_w, band_max_h)?)
        } else {
            None
        };

        for band_idx in 0..total_bands {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                anyhow::bail!(RASTER_CANCELLED_ERR);
            }
            let y0 = (band_idx as u32) * band_max_h;
            let cur_h = (px_h - y0).min(band_max_h);
            let px_w_i32 = px_w as i32;
            let cur_h_i32 = cur_h as i32;
            let off_y = y0 as i32;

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
                        true,
                        false,
                    );
                    win_gdi::GdiFlush();
                }
                if want_rgba {
                    for chunk in white_band.bytes(cur_h).chunks_exact(4) {
                        out_buf.extend_from_slice(&[chunk[2], chunk[1], chunk[0], 255]);
                    }
                } else {
                    for chunk in white_band.bytes(cur_h).chunks_exact(4) {
                        out_buf.extend_from_slice(&[chunk[2], chunk[1], chunk[0]]);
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
}
