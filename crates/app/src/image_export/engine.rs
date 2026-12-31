//! 高清图片导出核心规划与流式后台执行引擎（零 `SheetApp` 耦合）。
//!
//! 覆盖三大模式：
//! 1. 导出当前工作表高清长图（使用区域 + 浮动对象 + 合并边界，无缝单画布、跳过隐藏/筛选行）；
//! 2. 导出当前选区高清图片（支持 `sel_rects()` 多选区合并包围盒、整行/整列空尾裁剪、合并扩展、外边距，
//!    并支持“复制选区高清图到剪贴板”）；
//! 3. 全部页批量导出 PNG / JPG（按打印分页逐页流式输出，支持当前表全部页/自定义页码或整簿全部可见表，
//!    命名模板、输出目录校验与防覆盖、原子暂存取消零半成品）。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use sheetcore::model::{Sheet, Workbook, cell_name};
use sheetcore::page::{PageSetup, WatermarkConfig};
use sheetcore::print::{
    Layout, SheetPageRenderer, comment_summary_pages, continuous_layout,
    count_hidden_rows_in_range, effective_page_setup, expand_bounds_for_merges, paginate,
    parse_page_ranges, prepare_export_snapshot, sheet_visual_export_bounds,
};
use sheetcore::sheet_split::unique_file_stem;
use sheetcore::xlsx::SaveTarget;

use crate::i18n::{is_en, pick};
use crate::native_print::{
    RASTER_CANCELLED_ERR, RasterFormat, RasterOptions, raster_pixel_dims,
    render_out_to_image_bytes_banded, render_out_to_rgba_banded,
};

/// 单张导出图片单边宽上限（像素）
pub(crate) const MAX_IMG_WIDTH_PX: u32 = 16_384;
/// 单张导出图片单边高上限（像素）
pub(crate) const MAX_IMG_HEIGHT_PX: u32 = 32_768;
/// 单张导出图片总像素上限（6,400 万像素，RGBA 峰值约 256 MiB，RGB 约 192 MiB）
pub(crate) const MAX_IMG_PIXELS: u64 = 64_000_000;
/// 剪贴板图片总像素上限（2,500 万像素，约 100 MiB RGBA，避免 Windows 剪贴板卡顿）
pub(crate) const MAX_CLIPBOARD_PIXELS: u64 = 25_000_000;
/// 单次批量按页导出的最大页数上限
pub(crate) const MAX_BATCH_PAGES: usize = 500;
/// 自动降倍率适配的最低可读 DPI
pub(crate) const MIN_AUTO_FIT_DPI: f32 = 24.0;
/// 选区裁剪空尾阈值（与 `sheetcore::print::paginate` 保持一致）
const HUGE_SELECTION_CELL_THRESHOLD: u64 = 500_000;

/// 导出模式
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) enum ImageExportMode {
    #[default]
    SheetLongImage,
    SelectionImage,
    BatchPages,
}

/// 输出图片格式
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) enum ImageFormat {
    #[default]
    Png,
    Jpeg,
}

impl ImageFormat {
    #[inline]
    pub(crate) fn ext(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
        }
    }

    #[inline]
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Png => "PNG",
            Self::Jpeg => "JPEG",
        }
    }
}

/// 清晰度倍率档位（96 DPI = 1x 屏幕原生像素口径）
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) enum ClarityTier {
    X1,
    #[default]
    X2,
    X3,
}

impl ClarityTier {
    #[inline]
    pub(crate) fn dpi(self) -> f32 {
        match self {
            Self::X1 => 96.0,
            Self::X2 => 192.0,
            Self::X3 => 288.0,
        }
    }

    #[inline]
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::X1 => "1x (96 DPI)",
            Self::X2 => "2x (192 DPI)",
            Self::X3 => "3x (288 DPI)",
        }
    }
}

/// 长图 / 选区图外边距预设（单位：pt）
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) enum PaddingPreset {
    None,
    Compact,
    #[default]
    Standard,
    Wide,
}

impl PaddingPreset {
    #[inline]
    pub(crate) fn pt(self) -> f32 {
        match self {
            Self::None => 0.0,
            Self::Compact => 9.0,
            Self::Standard => 18.0,
            Self::Wide => 30.0,
        }
    }
}

/// 批量按页导出作用域
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) enum BatchScope {
    #[default]
    ActiveSheet,
    WholeWorkbook,
}

/// 图片导出完整选项（纯只读导出配置，不写回或弄脏原工作簿）
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ImageExportConfig {
    pub mode: ImageExportMode,
    pub format: ImageFormat,
    /// 仅 `format == ImageFormat::Png` 时生效；JPEG 固定白底
    pub transparent_bg: bool,
    /// 仅 `format == ImageFormat::Jpeg` 时生效（60..=100）
    pub jpeg_quality: u8,
    pub clarity: ClarityTier,
    pub padding: PaddingPreset,
    pub show_gridlines: bool,
    pub show_headings: bool,
    pub black_and_white: bool,
    pub enable_watermark: bool,
    pub watermark: WatermarkConfig,
    /// 超出单图尺寸/像素上限时是否允许自动下调 DPI 以适配安全上限
    pub auto_fit_to_cap: bool,
    pub batch_scope: BatchScope,
    /// 仅 `batch_scope == BatchScope::ActiveSheet` 时生效（如 `"1, 3-5"`；空串表示全部页）
    pub batch_page_range: String,
    /// 批量输出命名模板，支持 `{表名}`/`{工作簿}`/`{页码}`/`{总页数}`/`{序号}`
    pub batch_name_template: String,
}

impl ImageExportConfig {
    pub(crate) fn from_sheet(sheet: &Sheet, mode: ImageExportMode) -> Self {
        let p = &sheet.page;
        let wm_active = p.watermark.is_active();
        let default_tpl = if is_en() {
            "{sheet}_Page{page}".to_owned()
        } else {
            "{表名}_第{页码}页".to_owned()
        };
        Self {
            mode,
            format: ImageFormat::Png,
            transparent_bg: false,
            jpeg_quality: 92,
            clarity: ClarityTier::X2,
            padding: PaddingPreset::Standard,
            show_gridlines: p.gridlines,
            show_headings: p.headings,
            black_and_white: p.black_and_white,
            enable_watermark: wm_active,
            watermark: p.watermark.clone(),
            auto_fit_to_cap: false,
            batch_scope: BatchScope::ActiveSheet,
            batch_page_range: String::new(),
            batch_name_template: default_tpl,
        }
    }

    #[inline]
    pub(crate) fn effective_transparent_bg(&self) -> bool {
        self.format == ImageFormat::Png && self.transparent_bg
    }

    #[inline]
    pub(crate) fn raster_format(&self) -> RasterFormat {
        match self.format {
            ImageFormat::Png => RasterFormat::Png {
                transparent_bg: self.transparent_bg,
            },
            ImageFormat::Jpeg => RasterFormat::Jpeg {
                quality: self.jpeg_quality.clamp(60, 100),
            },
        }
    }

    /// 构造叠加导出开关后的只读 `PageSetup` 副本（不修改工作簿）。
    pub(crate) fn apply_to_setup(&self, base: &PageSetup) -> PageSetup {
        let mut s = base.clone();
        s.gridlines = self.show_gridlines;
        s.headings = self.show_headings;
        s.black_and_white = self.black_and_white;
        if self.enable_watermark && self.watermark.is_active() {
            s.watermark = self.watermark.clone();
        } else {
            s.watermark = WatermarkConfig::default();
        }
        s
    }
}

/// 选区包围盒解析结果
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SelectionSummary {
    pub bounds: (u32, u32, u32, u32),
    pub rect_count: usize,
    pub trimmed_empty_tail: bool,
    pub expanded_for_merges: bool,
}

/// 合并主选区与多选区为单一包围盒，裁剪整行/整列空尾并自动扩展以完整覆盖跨界合并单元格。
pub(crate) fn compute_selection_bounds(
    sheet: &Sheet,
    sel_rects: &[(u32, u32, u32, u32)],
) -> Option<SelectionSummary> {
    let rects = if sel_rects.is_empty() {
        &[(0u32, 0u32, 0u32, 0u32)][..]
    } else {
        sel_rects
    };
    let mut r1 = u32::MAX;
    let mut c1 = u32::MAX;
    let mut r2 = 0u32;
    let mut c2 = 0u32;
    for &(a, b, c, d) in rects {
        let (ra, rb) = if a <= c { (a, c) } else { (c, a) };
        let (ca, cb) = if b <= d { (b, d) } else { (d, b) };
        r1 = r1.min(ra);
        c1 = c1.min(ca);
        r2 = r2.max(rb);
        c2 = c2.max(cb);
    }
    let full_rows = r1 == 0 && r2 >= sheetcore::sync::MAX_ROWS.saturating_sub(1);
    let full_cols = c1 == 0 && c2 >= sheetcore::sync::MAX_COLS.saturating_sub(1);
    let cell_span = u64::from(r2.saturating_sub(r1)).saturating_add(1)
        .saturating_mul(u64::from(c2.saturating_sub(c1)).saturating_add(1));

    let mut trimmed_empty_tail = false;
    if full_rows || full_cols || cell_span > HUGE_SELECTION_CELL_THRESHOLD {
        let (ur1, uc1, ur2, uc2) = sheet_visual_export_bounds(sheet)?;
        let nr1 = r1.max(ur1);
        let nc1 = c1.max(uc1);
        let nr2 = r2.min(ur2);
        let nc2 = c2.min(uc2);
        if nr1 > nr2 || nc1 > nc2 {
            return None;
        }
        trimmed_empty_tail = (nr1, nc1, nr2, nc2) != (r1, c1, r2, c2);
        r1 = nr1;
        c1 = nc1;
        r2 = nr2;
        c2 = nc2;
    }

    let raw_bounds = (r1, c1, r2, c2);
    let expanded = expand_bounds_for_merges(sheet, raw_bounds);
    Some(SelectionSummary {
        bounds: expanded,
        rect_count: rects.len(),
        trimmed_empty_tail,
        expanded_for_merges: expanded != raw_bounds,
    })
}

/// 计算单张画布在像素与内存安全上限下的有效 DPI 与像素尺寸。
/// 返回 `(raw_px, effective_dpi, effective_px, over_raw_cap, fit_failed)`。
pub(crate) fn evaluate_single_image_caps(
    width_pt: f32,
    height_pt: f32,
    requested_dpi: f32,
    auto_fit: bool,
) -> ((u32, u32), f32, (u32, u32), bool, bool) {
    let raw_px = raster_pixel_dims(width_pt, height_pt, requested_dpi);
    let within_cap = |w: u32, h: u32| -> bool {
        w <= MAX_IMG_WIDTH_PX
            && h <= MAX_IMG_HEIGHT_PX
            && u64::from(w).saturating_mul(u64::from(h)) <= MAX_IMG_PIXELS
    };
    if within_cap(raw_px.0, raw_px.1) {
        return (raw_px, requested_dpi, raw_px, false, false);
    }
    if !auto_fit {
        return (raw_px, requested_dpi, raw_px, true, true);
    }
    let w_pt = width_pt.max(1.0);
    let h_pt = height_pt.max(1.0);
    let dpi_w = (MAX_IMG_WIDTH_PX as f32) * 72.0 / w_pt;
    let dpi_h = (MAX_IMG_HEIGHT_PX as f32) * 72.0 / h_pt;
    let dpi_area = ((MAX_IMG_PIXELS as f64) * 72.0 * 72.0 / (f64::from(w_pt) * f64::from(h_pt)))
        .sqrt() as f32;
    let mut fit_dpi = requested_dpi.min(dpi_w).min(dpi_h).min(dpi_area) * 0.995;
    if !fit_dpi.is_finite() || fit_dpi < MIN_AUTO_FIT_DPI {
        return (raw_px, requested_dpi, raw_px, true, true);
    }
    let mut eff_px = raster_pixel_dims(width_pt, height_pt, fit_dpi);
    while !within_cap(eff_px.0, eff_px.1) && fit_dpi > MIN_AUTO_FIT_DPI {
        fit_dpi = (fit_dpi * 0.98).max(MIN_AUTO_FIT_DPI);
        eff_px = raster_pixel_dims(width_pt, height_pt, fit_dpi);
    }
    let fit_failed = !within_cap(eff_px.0, eff_px.1);
    (raw_px, fit_dpi, eff_px, true, fit_failed)
}

/// 批量按页导出中单张表的页面计划
pub(crate) struct BatchSheetPlan {
    pub sheet_idx: usize,
    pub sheet_name: String,
    pub layout: Layout,
    pub page_indices: Vec<usize>,
    pub comment_summary_count: usize,
    pub hidden_rows: u32,
}

impl BatchSheetPlan {
    /// 当前工作表的完整分页总数（含正文页与批注汇总页），用于 `{页码}` 补零宽度与 `{总页数}`。
    pub(crate) fn sheet_total_pages(&self) -> usize {
        self.layout.total_pages()
    }
}

/// 批量按页导出计划
pub(crate) struct BatchExportPlan {
    pub sheets: Vec<BatchSheetPlan>,
    pub total_pages: usize,
    pub total_hidden_rows: u32,
}

/// 构建批量按页导出计划（O(spans) 分页，不渲染矢量 `Out`）。
pub(crate) fn build_batch_plan(
    wb: &Workbook,
    active_sheet: usize,
    config: &ImageExportConfig,
) -> Result<BatchExportPlan, String> {
    let en = is_en();
    let sheet_indices: Vec<usize> = match config.batch_scope {
        BatchScope::ActiveSheet => vec![active_sheet],
        BatchScope::WholeWorkbook => wb
            .sheets
            .iter()
            .enumerate()
            .filter(|(_, s)| !s.hidden)
            .map(|(i, _)| i)
            .collect(),
    };
    if sheet_indices.is_empty() {
        return Err(pick("没有可见工作表可供导出", "No visible sheets to export").into());
    }

    let mut plans = Vec::with_capacity(sheet_indices.len());
    let mut total_pages = 0usize;
    let mut total_hidden_rows = 0u32;

    for si in sheet_indices {
        let sh = &wb.sheets[si];
        let eff_base = effective_page_setup(wb, si);
        let setup = config.apply_to_setup(&eff_base);
        let layout = paginate(sh, &setup);
        let page_indices = if config.batch_scope == BatchScope::ActiveSheet
            && !config.batch_page_range.trim().is_empty()
        {
            let sheet_total = layout.total_pages();
            let parsed = parse_page_ranges(&config.batch_page_range, sheet_total);
            if parsed.is_empty() {
                return Err(if en {
                    format!(
                        "Invalid page range \"{}\" ({sheet_total} pages total)",
                        config.batch_page_range.trim()
                    )
                } else {
                    format!(
                        "页码范围“{}”无效或超出总页数（共 {sheet_total} 页）",
                        config.batch_page_range.trim()
                    )
                });
            }
            parsed
        } else {
            (0..layout.pages.len()).collect()
        };

        let include_comments = (config.batch_scope == BatchScope::WholeWorkbook
            || config.batch_page_range.trim().is_empty())
            && setup.print_comments == 1
            && (!sh.notes.is_empty() || !sh.threads.is_empty());
        let comment_summary_count = if include_comments {
            layout.total_pages() - layout.pages.len()
        } else {
            0
        };
        let sheet_pages = page_indices.len() + comment_summary_count;
        if sheet_pages == 0 {
            continue;
        }
        let hidden_rows = sh
            .used_bounds()
            .map(|(r1, _, r2, _)| count_hidden_rows_in_range(sh, r1, r2))
            .unwrap_or(0);
        total_hidden_rows = total_hidden_rows.saturating_add(hidden_rows);
        total_pages = total_pages.saturating_add(sheet_pages);
        plans.push(BatchSheetPlan {
            sheet_idx: si,
            sheet_name: sh.name.clone(),
            layout,
            page_indices,
            comment_summary_count,
            hidden_rows,
        });
    }

    if total_pages == 0 {
        return Err(pick("所选范围没有可导出的页面", "No pages to export in the selected scope").into());
    }
    Ok(BatchExportPlan {
        sheets: plans,
        total_pages,
        total_hidden_rows,
    })
}

/// 按命名模板生成单页文件名主干（自动按总页数补零对齐，确保资源管理器按页序排列）。
pub(crate) fn render_batch_filename_stem(
    template: &str,
    sheet_name: &str,
    wb_title: &str,
    page_1based: usize,
    sheet_total_pages: usize,
    global_seq_1based: usize,
    global_total_pages: usize,
) -> String {
    let tpl = if template.trim().is_empty() {
        if is_en() {
            "{sheet}_Page{page}"
        } else {
            "{表名}_第{页码}页"
        }
    } else {
        template.trim()
    };
    let page_width = if sheet_total_pages >= 10 {
        sheet_total_pages.to_string().len()
    } else {
        1
    };
    let seq_width = if global_total_pages >= 10 {
        global_total_pages.to_string().len()
    } else {
        1
    };
    let page_str = format!("{page_1based:0page_width$}");
    let seq_str = format!("{global_seq_1based:0seq_width$}");
    let total_str = sheet_total_pages.to_string();

    let tokens: [(&str, &str); 10] = [
        ("{表名}", sheet_name),
        ("{sheet}", sheet_name),
        ("{工作簿}", wb_title),
        ("{workbook}", wb_title),
        ("{页码}", &page_str),
        ("{page}", &page_str),
        ("{总页数}", &total_str),
        ("{total}", &total_str),
        ("{序号}", &seq_str),
        ("{index}", &seq_str),
    ];
    let mut out = String::with_capacity(tpl.len() + sheet_name.len() + wb_title.len());
    let mut rest = tpl;
    while let Some(ch) = rest.chars().next() {
        if ch == '{'
            && let Some((tok, val)) = tokens.iter().find(|(t, _)| rest.starts_with(*t))
        {
            out.push_str(val);
            rest = &rest[tok.len()..];
            continue;
        }
        let step = ch.len_utf8();
        let next_brace = rest[step..]
            .find('{')
            .map(|i| step + i)
            .unwrap_or(rest.len());
        out.push_str(&rest[..next_brace]);
        rest = &rest[next_brace..];
    }
    out
}

/// 导出预检估算结果（UI 实时展示尺寸、内存、页数与拦截原因）
#[derive(Clone, Debug)]
pub(crate) struct ExportEstimate {
    pub bounds_label: String,
    pub merged_sel_count: usize,
    pub trimmed_empty_tail: bool,
    pub expanded_for_merges: bool,
    pub skipped_hidden_rows: u32,
    pub raw_px: Option<(u32, u32)>,
    pub effective_dpi: f32,
    pub effective_px: Option<(u32, u32)>,
    pub estimated_mem_mb: f32,
    pub batch_sheet_count: usize,
    pub batch_page_count: usize,
    pub sample_filename: Option<String>,
    pub over_single_cap: bool,
    pub over_clipboard_cap: bool,
    pub over_batch_cap: bool,
    pub blocker: Option<String>,
}

fn pixel_buffer_bytes(w: u32, h: u32, transparent_bg: bool) -> u64 {
    let width = u64::from(w);
    let band_h = u64::from(h.min(crate::native_print::RASTER_BAND_HEIGHT_PX));
    let (channels, band_channels) = if transparent_bg { (4, 8) } else { (3, 4) };
    width.saturating_mul(u64::from(h) * channels + band_h * band_channels)
}

/// 计算当前导出配置的实时预检估算（O(spans)，百万行表亦可瞬间响应）。
pub(crate) fn compute_export_estimate(
    wb: &Workbook,
    sheet_idx: usize,
    sel_rects: &[(u32, u32, u32, u32)],
    config: &ImageExportConfig,
    batch_folder: Option<&Path>,
) -> ExportEstimate {
    let en = is_en();
    let sheet = wb.sheet(sheet_idx);
    let requested_dpi = config.clarity.dpi();

    match config.mode {
        ImageExportMode::SheetLongImage | ImageExportMode::SelectionImage => {
            let (bounds, merged_sel_count, trimmed_empty_tail, expanded_for_merges) =
                if config.mode == ImageExportMode::SheetLongImage {
                    match sheet_visual_export_bounds(sheet) {
                        Some(b) => (b, 1, false, false),
                        None => {
                            return ExportEstimate {
                                bounds_label: pick("空工作表", "Empty sheet").into(),
                                merged_sel_count: 0,
                                trimmed_empty_tail: false,
                                expanded_for_merges: false,
                                skipped_hidden_rows: 0,
                                raw_px: None,
                                effective_dpi: requested_dpi,
                                effective_px: None,
                                estimated_mem_mb: 0.0,
                                batch_sheet_count: 0,
                                batch_page_count: 0,
                                sample_filename: None,
                                over_single_cap: false,
                                over_clipboard_cap: false,
                                over_batch_cap: false,
                                blocker: Some(
                                    pick(
                                        "当前工作表没有可导出的内容",
                                        "The active sheet has no content to export",
                                    )
                                    .into(),
                                ),
                            };
                        }
                    }
                } else {
                    match compute_selection_bounds(sheet, sel_rects) {
                        Some(s) => (
                            s.bounds,
                            s.rect_count,
                            s.trimmed_empty_tail,
                            s.expanded_for_merges,
                        ),
                        None => {
                            return ExportEstimate {
                                bounds_label: pick("空选区", "Empty selection").into(),
                                merged_sel_count: sel_rects.len(),
                                trimmed_empty_tail: true,
                                expanded_for_merges: false,
                                skipped_hidden_rows: 0,
                                raw_px: None,
                                effective_dpi: requested_dpi,
                                effective_px: None,
                                estimated_mem_mb: 0.0,
                                batch_sheet_count: 0,
                                batch_page_count: 0,
                                sample_filename: None,
                                over_single_cap: false,
                                over_clipboard_cap: false,
                                over_batch_cap: false,
                                blocker: Some(
                                    pick(
                                        "当前选区没有可导出的内容",
                                        "The selected range has no content to export",
                                    )
                                    .into(),
                                ),
                            };
                        }
                    }
                };

            let bounds_label = format!(
                "{}:{}",
                cell_name(bounds.0, bounds.1),
                cell_name(bounds.2, bounds.3)
            );
            let skipped_hidden_rows = count_hidden_rows_in_range(sheet, bounds.0, bounds.2);
            let eff_setup = config.apply_to_setup(&sheet.page);
            let layout = continuous_layout(sheet, &eff_setup, bounds, config.padding.pt());
            let (pw, ph) = layout.page_size;
            let (raw_px, effective_dpi, effective_px, over_single_cap, fit_failed) =
                evaluate_single_image_caps(pw, ph, requested_dpi, config.auto_fit_to_cap);
            let eff_pixels = u64::from(effective_px.0).saturating_mul(u64::from(effective_px.1));
            let over_clipboard_cap = fit_failed || eff_pixels > MAX_CLIPBOARD_PIXELS;
            let estimated_mem_mb = pixel_buffer_bytes(
                effective_px.0,
                effective_px.1,
                config.effective_transparent_bg(),
            ) as f32 / 1_048_576.0;

            let blocker = if fit_failed {
                Some(if en {
                    format!(
                        "Estimated size {}×{} px exceeds single-image limit (max {}×{} px / {} MP). Lower clarity, enable auto-fit, or use Batch Pages.",
                        raw_px.0,
                        raw_px.1,
                        MAX_IMG_WIDTH_PX,
                        MAX_IMG_HEIGHT_PX,
                        MAX_IMG_PIXELS / 1_000_000
                    )
                } else {
                    format!(
                        "预估尺寸 {}×{} px 超出单张长图安全上限（最大宽 {} / 高 {} px / {} 百万像素）。请降低清晰度、勾选自动适配，或改用「全部页批量导出」。",
                        raw_px.0,
                        raw_px.1,
                        MAX_IMG_WIDTH_PX,
                        MAX_IMG_HEIGHT_PX,
                        MAX_IMG_PIXELS / 1_000_000
                    )
                })
            } else {
                None
            };

            ExportEstimate {
                bounds_label,
                merged_sel_count,
                trimmed_empty_tail,
                expanded_for_merges,
                skipped_hidden_rows,
                raw_px: Some(raw_px),
                effective_dpi,
                effective_px: Some(effective_px),
                estimated_mem_mb,
                batch_sheet_count: 1,
                batch_page_count: 1,
                sample_filename: None,
                over_single_cap,
                over_clipboard_cap,
                over_batch_cap: false,
                blocker,
            }
        }
        ImageExportMode::BatchPages => match build_batch_plan(wb, sheet_idx, config) {
            Err(err) => ExportEstimate {
                bounds_label: String::new(),
                merged_sel_count: 0,
                trimmed_empty_tail: false,
                expanded_for_merges: false,
                skipped_hidden_rows: 0,
                raw_px: None,
                effective_dpi: requested_dpi,
                effective_px: None,
                estimated_mem_mb: 0.0,
                batch_sheet_count: 0,
                batch_page_count: 0,
                sample_filename: None,
                over_single_cap: false,
                over_clipboard_cap: false,
                over_batch_cap: false,
                blocker: Some(err),
            },
            Ok(plan) => {
                let first_sheet = &plan.sheets[0];
                // Pages render serially. Keep both dimensions of a real peak page
                // together, while the filename example still belongs to the first page.
                let transparent = config.effective_transparent_bg();
                let (peak, page_px) = plan.sheets.iter().map(|sheet| {
                    let (w, h) = sheet.layout.page_size;
                    let px = raster_pixel_dims(w, h, requested_dpi);
                    (pixel_buffer_bytes(px.0, px.1, transparent), px)
                }).max_by_key(|&(bytes, _)| bytes).expect("non-empty batch");
                let mem_mb = peak as f32 / 1_048_576.0;
                let first_page_1 = first_sheet
                    .page_indices
                    .first()
                    .map_or(first_sheet.layout.pages.len() + 1, |&idx| idx + 1);
                let sheet_total = first_sheet.sheet_total_pages();
                let raw_stem = render_batch_filename_stem(
                    &config.batch_name_template,
                    &first_sheet.sheet_name,
                    &wb.title(),
                    first_page_1,
                    sheet_total,
                    1,
                    plan.total_pages,
                );
                let mut taken = HashSet::new();
                let clean_stem = unique_file_stem(&raw_stem, &mut taken);
                let sample = format!("{clean_stem}.{}", config.format.ext());
                let over_batch_cap = plan.total_pages > MAX_BATCH_PAGES;
                let blocker = if over_batch_cap {
                    Some(if en {
                        format!(
                            "Selected {} pages exceeds single-batch cap ({MAX_BATCH_PAGES} pages). Specify a narrower page range.",
                            plan.total_pages
                        )
                    } else {
                        format!(
                            "当前共 {} 页，超过单次批量导出上限（最多 {MAX_BATCH_PAGES} 页），请缩小页码范围或分批导出。",
                            plan.total_pages
                        )
                    })
                } else if batch_folder.is_none() {
                    Some(pick("请选择输出文件夹", "Please choose an output folder").into())
                } else {
                    None
                };
                let bounds_label = match config.batch_scope {
                    BatchScope::ActiveSheet => sheet.name.clone(),
                    BatchScope::WholeWorkbook => {
                        if en {
                            format!("{} visible sheets", plan.sheets.len())
                        } else {
                            format!("{} 张可见工作表", plan.sheets.len())
                        }
                    }
                };
                ExportEstimate {
                    bounds_label,
                    merged_sel_count: 0,
                    trimmed_empty_tail: false,
                    expanded_for_merges: false,
                    skipped_hidden_rows: plan.total_hidden_rows,
                    raw_px: Some(page_px),
                    effective_dpi: requested_dpi,
                    effective_px: Some(page_px),
                    estimated_mem_mb: mem_mb,
                    batch_sheet_count: plan.sheets.len(),
                    batch_page_count: plan.total_pages,
                    sample_filename: Some(sample),
                    over_single_cap: false,
                    over_clipboard_cap: false,
                    over_batch_cap,
                    blocker,
                }
            }
        },
    }
}

/// 跨线程实时进度与取消控制器
pub(crate) struct ImageExportControl {
    pub(crate) cancel: AtomicBool,
    done: AtomicUsize,
    total: AtomicUsize,
    stage: Mutex<String>,
}

impl Default for ImageExportControl {
    fn default() -> Self {
        Self {
            cancel: AtomicBool::new(false),
            done: AtomicUsize::new(0),
            total: AtomicUsize::new(0),
            stage: Mutex::new(String::new()),
        }
    }
}

impl ImageExportControl {
    pub(crate) fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    pub(crate) fn set_total(&self, total: usize) {
        self.total.store(total, Ordering::Relaxed);
    }

    pub(crate) fn set_done(&self, done: usize) {
        self.done.store(done, Ordering::Relaxed);
    }

    pub(crate) fn set_stage(&self, stage: impl Into<String>) {
        if let Ok(mut guard) = self.stage.lock() {
            *guard = stage.into();
        }
    }

    pub(crate) fn progress(&self) -> (usize, usize, String) {
        let done = self.done.load(Ordering::Relaxed);
        let total = self.total.load(Ordering::Relaxed);
        let stage = self
            .stage
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        (done, total, stage)
    }
}

/// 图片导出完成结果
#[derive(Clone, Debug)]
pub(crate) enum ImageExportOutcome {
    SingleFile {
        path: PathBuf,
        width: u32,
        height: u32,
        bytes: usize,
        format: ImageFormat,
    },
    Clipboard {
        width: u32,
        height: u32,
    },
    BatchFolder {
        folder: PathBuf,
        files: usize,
        sheets: usize,
        format: ImageFormat,
    },
    Cancelled,
}

impl ImageExportOutcome {
    pub(crate) fn summary_message(&self) -> String {
        let en = is_en();
        match self {
            Self::SingleFile {
                path,
                width,
                height,
                bytes,
                format,
            } => {
                let kb = (*bytes as f64) / 1024.0;
                if en {
                    format!(
                        "Exported {} ({width}×{height} px, {kb:.0} KB): {}",
                        format.label(),
                        path.display()
                    )
                } else {
                    format!(
                        "已导出高清 {}（{width}×{height} px，{kb:.0} KB）：{}",
                        format.label(),
                        path.display()
                    )
                }
            }
            Self::Clipboard { width, height } => {
                if en {
                    format!("Copied selection HD image to clipboard ({width}×{height} px)")
                } else {
                    format!("已复制选区高清图到剪贴板（{width}×{height} px）")
                }
            }
            Self::BatchFolder {
                folder,
                files,
                sheets,
                format,
            } => {
                if en {
                    format!(
                        "Batch exported {files} {} images ({sheets} sheets) → {}",
                        format.label(),
                        folder.display()
                    )
                } else {
                    format!(
                        "已批量导出 {files} 张 {} 图片（共 {sheets} 张表）→ {}",
                        format.label(),
                        folder.display()
                    )
                }
            }
            Self::Cancelled => pick("已取消图片导出", "Image export cancelled").into(),
        }
    }
}

/// 后台图片导出任务句柄（`Drop` 自动触发取消，关标签/关弹窗绝不留后台孤儿任务或半成品文件）
pub(crate) struct ImageExportJob {
    pub(crate) doc_uid: u64,
    pub(crate) mode: ImageExportMode,
    pub(crate) ctl: Arc<ImageExportControl>,
    rx: mpsc::Receiver<Result<ImageExportOutcome, String>>,
}

impl Drop for ImageExportJob {
    fn drop(&mut self) {
        self.ctl.cancel();
    }
}

impl ImageExportJob {
    pub(crate) fn poll(&self) -> Option<Result<ImageExportOutcome, String>> {
        match self.rx.try_recv() {
            Ok(res) => Some(res),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => Some(Err(pick(
                "图片导出后台线程意外中止",
                "Image export background worker exited unexpectedly",
            )
            .into())),
        }
    }

    #[cfg(test)]
    pub(crate) fn wait(self) -> Result<ImageExportOutcome, String> {
        self.rx
            .recv_timeout(Duration::from_secs(60))
            .unwrap_or_else(|e| Err(format!("wait image export timed out: {e}")))
    }
}

/// 导出目标
pub(crate) enum ExportDestination {
    SingleFile(SaveTarget),
    Clipboard,
    BatchFolder(PathBuf),
}

/// 导出任务输入快照（全部独立拥有，线程安全）
pub(crate) struct ImageExportRequest {
    pub doc_uid: u64,
    pub book: Workbook,
    pub sheet_idx: usize,
    pub sel_rects: Vec<(u32, u32, u32, u32)>,
    pub needs_formula_refresh: bool,
    pub config: ImageExportConfig,
    pub dest: ExportDestination,
    #[cfg(test)]
    pub test_on_step: Option<Arc<dyn Fn(usize, &ImageExportControl) + Send + Sync>>,
}

/// 启动后台高清图片导出任务（使用 `bg_gate` 命名线程，不阻塞 UI、不抢占 Ctrl+S 保存队列）。
pub(crate) fn spawn_image_export(req: ImageExportRequest) -> ImageExportJob {
    let doc_uid = req.doc_uid;
    let mode = req.config.mode;
    let ctl = Arc::new(ImageExportControl::default());
    let worker_ctl = Arc::clone(&ctl);
    let (tx, rx) = mpsc::channel();
    crate::bg_gate::spawn_named("cellan-image-export", move || {
        let res = execute_export(req, &worker_ctl);
        let _ = tx.send(res);
    });
    ImageExportJob {
        doc_uid,
        mode,
        ctl,
        rx,
    }
}

fn is_cancelled_err(err: &anyhow::Error) -> bool {
    err.chain().any(|c| c.to_string().contains(RASTER_CANCELLED_ERR))
}

fn execute_export(
    req: ImageExportRequest,
    ctl: &ImageExportControl,
) -> Result<ImageExportOutcome, String> {
    let ImageExportRequest {
        doc_uid,
        book,
        sheet_idx,
        sel_rects,
        needs_formula_refresh,
        config,
        dest,
        #[cfg(test)]
        test_on_step,
    } = req;

    if ctl.is_cancelled() {
        crate::recalc_sched::drop_large_workbook_and_collect(book);
        return Ok(ImageExportOutcome::Cancelled);
    }

    ctl.set_stage(pick("正在准备数据快照…", "Preparing workbook snapshot…"));
    let book = prepare_export_snapshot(book, needs_formula_refresh);
    if ctl.is_cancelled() {
        crate::recalc_sched::drop_large_workbook_and_collect(book);
        return Ok(ImageExportOutcome::Cancelled);
    }

    let result = match dest {
        ExportDestination::SingleFile(target) => run_single_file_export(
            &book,
            sheet_idx,
            &sel_rects,
            &config,
            target,
            ctl,
            #[cfg(test)]
            test_on_step.as_ref(),
        ),
        ExportDestination::Clipboard => run_clipboard_export(
            doc_uid,
            &book,
            sheet_idx,
            &sel_rects,
            &config,
            ctl,
            #[cfg(test)]
            test_on_step.as_ref(),
        ),
        ExportDestination::BatchFolder(parent_dir) => run_batch_folder_export(
            &book,
            sheet_idx,
            &config,
            &parent_dir,
            ctl,
            #[cfg(test)]
            test_on_step.as_ref(),
        ),
    };

    crate::recalc_sched::drop_large_workbook_and_collect(book);
    match result {
        Ok(outcome) => Ok(outcome),
        Err(err) if ctl.is_cancelled() || is_cancelled_err(&err) => {
            Ok(ImageExportOutcome::Cancelled)
        }
        Err(err) => Err(format!("{err:#}")),
    }
}

fn resolve_single_layout(
    book: &Workbook,
    sheet_idx: usize,
    sel_rects: &[(u32, u32, u32, u32)],
    config: &ImageExportConfig,
) -> Result<(Layout, f32)> {
    let sheet = book
        .sheets
        .get(sheet_idx)
        .context("目标工作表不存在")?;
    let bounds = match config.mode {
        ImageExportMode::SheetLongImage => sheet_visual_export_bounds(sheet)
            .ok_or_else(|| anyhow::anyhow!("当前工作表没有可导出的内容"))?,
        ImageExportMode::SelectionImage | ImageExportMode::BatchPages => {
            compute_selection_bounds(sheet, sel_rects)
                .ok_or_else(|| anyhow::anyhow!("当前选区没有可导出的内容"))?
                .bounds
        }
    };
    let eff_setup = config.apply_to_setup(&sheet.page);
    let layout = continuous_layout(sheet, &eff_setup, bounds, config.padding.pt());
    let (pw, ph) = layout.page_size;
    let (raw_px, eff_dpi, _, _, fit_failed) =
        evaluate_single_image_caps(pw, ph, config.clarity.dpi(), config.auto_fit_to_cap);
    ensure!(
        !fit_failed,
        "预估图片尺寸 {}×{} px 超出安全上限（最大宽 {} / 高 {} px / {} 百万像素）",
        raw_px.0,
        raw_px.1,
        MAX_IMG_WIDTH_PX,
        MAX_IMG_HEIGHT_PX,
        MAX_IMG_PIXELS / 1_000_000
    );
    Ok((layout, eff_dpi))
}

fn run_single_file_export(
    book: &Workbook,
    sheet_idx: usize,
    sel_rects: &[(u32, u32, u32, u32)],
    config: &ImageExportConfig,
    target: SaveTarget,
    ctl: &ImageExportControl,
    #[cfg(test)] test_on_step: Option<&Arc<dyn Fn(usize, &ImageExportControl) + Send + Sync>>,
) -> Result<ImageExportOutcome> {
    let (layout, eff_dpi) = resolve_single_layout(book, sheet_idx, sel_rects, config)?;
    if ctl.is_cancelled() {
        anyhow::bail!(RASTER_CANCELLED_ERR);
    }
    ctl.set_stage(pick("正在生成矢量页面…", "Building vector layout…"));
    let mut renderer = SheetPageRenderer::new(book, sheet_idx);
    let out = renderer.page_ops(&layout, 0, book.path.as_deref());
    drop(renderer);
    if ctl.is_cancelled() {
        anyhow::bail!(RASTER_CANCELLED_ERR);
    }

    let (pw, ph) = layout.page_size;
    let opts = RasterOptions {
        dpi: eff_dpi,
        format: config.raster_format(),
        monochrome: config.black_and_white,
    };
    let en = is_en();
    let (width, height, bytes) = render_out_to_image_bytes_banded(
        pw,
        ph,
        opts,
        &out,
        Some(&ctl.cancel),
        |band_done, band_total| {
            ctl.set_total(band_total.saturating_add(1));
            ctl.set_done(band_done);
            ctl.set_stage(if en {
                format!("Rendering strip {band_done}/{band_total}…")
            } else {
                format!("正在分带渲染高清图像（{band_done}/{band_total}）…")
            });
            #[cfg(test)]
            if let Some(cb) = test_on_step {
                cb(band_done, ctl);
            }
        },
    )?;
    drop(out);
    if ctl.is_cancelled() {
        anyhow::bail!(RASTER_CANCELLED_ERR);
    }

    ctl.set_stage(pick("正在原子写入图片文件…", "Writing image file atomically…"));
    let byte_len = bytes.len();
    target.write_export(|stage| {
        if ctl.is_cancelled() {
            anyhow::bail!(RASTER_CANCELLED_ERR);
        }
        std::fs::write(stage, &bytes)?;
        if ctl.is_cancelled() {
            anyhow::bail!(RASTER_CANCELLED_ERR);
        }
        Ok(())
    })?;
    let total = ctl.progress().1.max(1);
    ctl.set_done(total);

    Ok(ImageExportOutcome::SingleFile {
        path: target.path().to_owned(),
        width,
        height,
        bytes: byte_len,
        format: config.format,
    })
}

fn run_clipboard_export(
    doc_uid: u64,
    book: &Workbook,
    sheet_idx: usize,
    sel_rects: &[(u32, u32, u32, u32)],
    config: &ImageExportConfig,
    ctl: &ImageExportControl,
    #[cfg(test)] test_on_step: Option<&Arc<dyn Fn(usize, &ImageExportControl) + Send + Sync>>,
) -> Result<ImageExportOutcome> {
    let mut sel_cfg = config.clone();
    sel_cfg.mode = ImageExportMode::SelectionImage;
    let (layout, eff_dpi) = resolve_single_layout(book, sheet_idx, sel_rects, &sel_cfg)?;
    let (pw, ph) = layout.page_size;
    let (est_w, est_h) = raster_pixel_dims(pw, ph, eff_dpi);
    ensure!(
        u64::from(est_w).saturating_mul(u64::from(est_h)) <= MAX_CLIPBOARD_PIXELS,
        "所选区域像素（{est_w}×{est_h} px）超过剪贴板安全上限（{} 百万像素），请降低清晰度或导出为文件",
        MAX_CLIPBOARD_PIXELS / 1_000_000
    );
    if ctl.is_cancelled() {
        anyhow::bail!(RASTER_CANCELLED_ERR);
    }
    ctl.set_stage(pick("正在渲染选区高清图…", "Rendering selection image…"));
    let mut renderer = SheetPageRenderer::new(book, sheet_idx);
    let out = renderer.page_ops(&layout, 0, book.path.as_deref());
    drop(renderer);

    let (width, height, rgba) = render_out_to_rgba_banded(
        pw,
        ph,
        eff_dpi,
        sel_cfg.effective_transparent_bg(),
        sel_cfg.black_and_white,
        &out,
        Some(&ctl.cancel),
        |band_done, band_total| {
            ctl.set_total(band_total.saturating_add(1));
            ctl.set_done(band_done);
            #[cfg(test)]
            if let Some(cb) = test_on_step {
                cb(band_done, ctl);
            }
        },
    )?;
    drop(out);
    if ctl.is_cancelled() {
        anyhow::bail!(RASTER_CANCELLED_ERR);
    }
    ctl.set_stage(pick("正在写入系统剪贴板…", "Copying to clipboard…"));
    copy_rgba_to_clipboard(doc_uid, width, height, rgba).map_err(anyhow::Error::msg)?;
    let total = ctl.progress().1.max(1);
    ctl.set_done(total);
    Ok(ImageExportOutcome::Clipboard { width, height })
}

fn run_batch_folder_export(
    book: &Workbook,
    sheet_idx: usize,
    config: &ImageExportConfig,
    parent_dir: &Path,
    ctl: &ImageExportControl,
    #[cfg(test)] test_on_step: Option<&Arc<dyn Fn(usize, &ImageExportControl) + Send + Sync>>,
) -> Result<ImageExportOutcome> {
    ensure!(
        parent_dir.exists() && parent_dir.is_dir(),
        "输出文件夹不存在或不可访问：{}",
        parent_dir.display()
    );
    let plan = build_batch_plan(book, sheet_idx, config).map_err(anyhow::Error::msg)?;
    ensure!(
        plan.total_pages <= MAX_BATCH_PAGES,
        "当前共 {} 页，超过单次批量导出上限（最多 {MAX_BATCH_PAGES} 页）",
        plan.total_pages
    );
    ctl.set_total(plan.total_pages);
    ctl.set_done(0);

    let wb_title = book.title();
    let folder_base_raw = if is_en() {
        format!("{wb_title}_Images")
    } else {
        format!("{wb_title}_导出图片")
    };
    let mut folder_taken = HashSet::new();
    let folder_base = unique_file_stem(&folder_base_raw, &mut folder_taken);
    let ext = config.format.ext();
    let raster_opts = RasterOptions {
        dpi: config.clarity.dpi(),
        format: config.raster_format(),
        monochrome: config.black_and_white,
    };
    let sheet_count = plan.sheets.len();
    let total_pages = plan.total_pages;
    let en = is_en();

    let published_folder = sheetcore::xlsx::export_folder(parent_dir, &folder_base, 1, |stage| {
        let mut taken_stems: HashSet<String> = HashSet::new();
        let mut exported = 0usize;

        for sp in &plan.sheets {
            if ctl.is_cancelled() {
                anyhow::bail!(RASTER_CANCELLED_ERR);
            }
            let (pw, ph) = sp.layout.page_size;
            let (raw_w, raw_h) = raster_pixel_dims(pw, ph, raster_opts.dpi);
            ensure!(
                raw_w <= MAX_IMG_WIDTH_PX
                    && raw_h <= MAX_IMG_HEIGHT_PX
                    && u64::from(raw_w).saturating_mul(u64::from(raw_h)) <= MAX_IMG_PIXELS,
                "工作表「{}」单页尺寸 {raw_w}×{raw_h} px 超出安全上限，请降低清晰度",
                sp.sheet_name
            );

            let sheet_total = sp.sheet_total_pages();
            let mut renderer = SheetPageRenderer::new(book, sp.sheet_idx);
            for &pi in &sp.page_indices {
                if ctl.is_cancelled() {
                    anyhow::bail!(RASTER_CANCELLED_ERR);
                }
                let seq_1 = exported + 1;
                ctl.set_stage(if en {
                    format!("Exporting {} — page {} ({seq_1}/{total_pages})…", sp.sheet_name, pi + 1)
                } else {
                    format!("正在导出「{}」第 {} 页（{seq_1}/{total_pages}）…", sp.sheet_name, pi + 1)
                });
                let out = renderer.page_ops(&sp.layout, pi, book.path.as_deref());
                let (_, _, bytes) = render_out_to_image_bytes_banded(
                    pw,
                    ph,
                    raster_opts,
                    &out,
                    Some(&ctl.cancel),
                    |_, _| {},
                )?;
                drop(out);
                if ctl.is_cancelled() {
                    anyhow::bail!(RASTER_CANCELLED_ERR);
                }
                let raw_stem = render_batch_filename_stem(
                    &config.batch_name_template,
                    &sp.sheet_name,
                    &wb_title,
                    pi + 1,
                    sheet_total,
                    seq_1,
                    total_pages,
                );
                let stem = unique_file_stem(&raw_stem, &mut taken_stems);
                std::fs::write(stage.join(format!("{stem}.{ext}")), &bytes)
                    .with_context(|| format!("写入图片 {stem}.{ext} 失败"))?;
                exported += 1;
                ctl.set_done(exported);
                #[cfg(test)]
                if let Some(cb) = test_on_step {
                    cb(exported, ctl);
                }
            }
            drop(renderer);

            if sp.comment_summary_count > 0 {
                let cpages = comment_summary_pages(book, sp.sheet_idx, &sp.layout);
                for (ci, cout) in cpages.into_iter().enumerate() {
                    if ctl.is_cancelled() {
                        anyhow::bail!(RASTER_CANCELLED_ERR);
                    }
                    let seq_1 = exported + 1;
                    let page_1 = sp.layout.pages.len() + ci + 1;
                    ctl.set_stage(if en {
                        format!("Exporting {} — comments ({seq_1}/{total_pages})…", sp.sheet_name)
                    } else {
                        format!("正在导出「{}」批注汇总页（{seq_1}/{total_pages}）…", sp.sheet_name)
                    });
                    let (_, _, bytes) = render_out_to_image_bytes_banded(
                        pw,
                        ph,
                        raster_opts,
                        &cout,
                        Some(&ctl.cancel),
                        |_, _| {},
                    )?;
                    drop(cout);
                    if ctl.is_cancelled() {
                        anyhow::bail!(RASTER_CANCELLED_ERR);
                    }
                    let raw_stem = render_batch_filename_stem(
                        &config.batch_name_template,
                        &sp.sheet_name,
                        &wb_title,
                        page_1,
                        sheet_total,
                        seq_1,
                        total_pages,
                    );
                    let stem = unique_file_stem(&raw_stem, &mut taken_stems);
                    std::fs::write(stage.join(format!("{stem}.{ext}")), &bytes)
                        .with_context(|| format!("写入批注汇总图片 {stem}.{ext} 失败"))?;
                    exported += 1;
                    ctl.set_done(exported);
                    #[cfg(test)]
                    if let Some(cb) = test_on_step {
                        cb(exported, ctl);
                    }
                }
            }
        }
        // The last page (including a comment summary) is still staged. Honor
        // cancellation before the directory rename makes the batch visible.
        if ctl.is_cancelled() {
            anyhow::bail!(RASTER_CANCELLED_ERR);
        }
        Ok(())
    })?;

    Ok(ImageExportOutcome::BatchFolder {
        folder: published_folder,
        files: total_pages,
        sheets: sheet_count,
        format: config.format,
    })
}

#[cfg(test)]
static TEST_CLIP_IMAGE: std::sync::OnceLock<Mutex<std::collections::HashMap<u64, (u32, u32, Vec<u8>)>>> =
    std::sync::OnceLock::new();

#[cfg(test)]
pub(crate) fn take_test_clipboard_image(doc_uid: u64) -> Option<(u32, u32, Vec<u8>)> {
    TEST_CLIP_IMAGE
        .get_or_init(|| Mutex::new(std::collections::HashMap::new()))
        .lock()
        .ok()
        .and_then(|mut g| g.remove(&doc_uid))
}

/// 将渲染好的 RGBA8 图像写入系统剪贴板（集中加锁；测试模式下按 `doc_uid` 隔离，绝不污染真实剪贴板或并行单测）。
pub(crate) fn copy_rgba_to_clipboard(
    doc_uid: u64,
    width: u32,
    height: u32,
    rgba: Vec<u8>,
) -> Result<(), String> {
    #[cfg(test)]
    {
        if let Ok(mut g) = TEST_CLIP_IMAGE
            .get_or_init(|| Mutex::new(std::collections::HashMap::new()))
            .lock()
        {
            g.insert(doc_uid, (width, height, rgba));
        }
        Ok(())
    }
    #[cfg(not(test))]
    {
        let _ = doc_uid;
        use std::borrow::Cow;
        static CLIP_IMG_IO: Mutex<()> = Mutex::new(());
        let _guard = CLIP_IMG_IO
            .lock()
            .map_err(|_| "剪贴板访问锁异常".to_owned())?;
        let mut cb = arboard::Clipboard::new()
            .map_err(|e| format!("无法打开系统剪贴板：{e}"))?;
        cb.set_image(arboard::ImageData {
            width: width as usize,
            height: height as usize,
            bytes: Cow::Owned(rgba),
        })
        .map_err(|e| format!("写入图片到系统剪贴板失败：{e}"))
    }
}

/// 使用系统默认查看器打开已导出的图片文件（测试环境下不拉起外部进程）。
pub(crate) fn open_file_in_shell(path: &Path) -> Result<(), String> {
    #[cfg(test)]
    {
        let _ = path;
        Ok(())
    }
    #[cfg(all(windows, not(test)))]
    {
        std::process::Command::new("explorer.exe")
            .arg(path)
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("无法打开图片文件：{e}"))
    }
    #[cfg(all(not(windows), not(test)))]
    {
        let _ = path;
        Err("当前平台不支持自动打开文件".into())
    }
}

/// 在资源管理器中定位文件或打开输出文件夹（测试环境下不拉起外部进程）。
pub(crate) fn reveal_in_explorer(path: &Path) -> Result<(), String> {
    if path.is_dir() {
        return crate::backup_center::open_folder_in_explorer(path);
    }
    #[cfg(test)]
    {
        let _ = path;
        Ok(())
    }
    #[cfg(all(windows, not(test)))]
    {
        let mut arg = std::ffi::OsString::from("/select,");
        arg.push(path.as_os_str());
        std::process::Command::new("explorer.exe")
            .arg(arg)
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("无法在资源管理器中定位文件：{e}"))
    }
    #[cfg(all(not(windows), not(test)))]
    {
        let _ = path;
        Err("当前平台不支持打开资源管理器".into())
    }
}

/// 默认单图保存文件名（供保存对话框预填）
pub(crate) fn default_single_filename(
    wb: &Workbook,
    sheet_idx: usize,
    config: &ImageExportConfig,
) -> String {
    let sh_name = wb.sheet(sheet_idx).name.as_str();
    let suffix = match (config.mode, is_en()) {
        (ImageExportMode::SheetLongImage, false) => "长图",
        (ImageExportMode::SheetLongImage, true) => "LongImage",
        (ImageExportMode::SelectionImage, false) => "选区",
        (ImageExportMode::SelectionImage, true) => "Selection",
        (ImageExportMode::BatchPages, false) => "图片",
        (ImageExportMode::BatchPages, true) => "Image",
    };
    let mut taken = HashSet::new();
    let stem = unique_file_stem(&format!("{sh_name}_{suffix}"), &mut taken);
    format!("{stem}.{}", config.format.ext())
}

#[allow(dead_code)]
pub(crate) const POLL_INTERVAL: Duration = Duration::from_millis(50);
