//! 工作簿瘦身（Workbook Slimmer / Optimizer）核心分析、安全边界与单步可逆事务引擎。
//!
//! 职责：
//! 1. **深度诊断分析（纯只读，支持后台线程并发运行）**：
//!    - 幽灵空行/空列与尾部残留样式（严格保护真实内容、对象锚点、公式目标、打印区域、
//!      用户隐藏视口行列及紧邻数据的连续有边框/底色模板区）；
//!    - 冗余定义名称（区分高安全级别的 `#REF!`/失效名称与可选的未引用孤立名称，
//!      完整追踪公式/`LET`/`LAMBDA`/嵌套名称/数据验证/条件格式/图表/透视表/表格，
//!      并对 `INDIRECT` 动态引用发出显式风险提示，严禁触碰 `_xlnm.*`/隐藏/`solver_*`/`_sc_*`）；
//!    - 冗余样式与重复样式检测（**铁律**：内存 `Workbook::styles` 永不删槽/重排索引，
//!      保证 `UndoStack` 全部历史 `u16` 样式号 100% 永不失真；活表仅做严格等价规范号映射，
//!      同时通过可逆 `save_compaction.styles` 在落盘时经 `FreshStyles` 紧缩 `xl/styles.xml`）；
//!    - 内嵌 `DISPIMG` / 浮动图片（含延迟加载 `data == None`）体积与 SHA-256 重复统计，
//!      以及未被任何公式引用的孤立 `cell_images` 检测。
//! 2. **单步可逆事务 (`WorkbookSlimIntent` / `WorkbookSlimUndo`)**：
//!    - 经 `WorkbookTx::execute` 原子预检与提交，受保护工作表一律跳过/拒绝越权写入；
//!    - 替换延迟加载浮动图片前强制水合原始字节进撤销快照，确保 `瘦身 → 保存 → 撤销 → 再保存` 无损往返。

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use crate::cell_images::CellImage;
use crate::cf::{CfKind, CfvoKind};
use crate::formula::{ErrKind, Node, RefExpr};
use crate::layout::{Axis, AxisStyles, HiddenIndices};
use crate::model::{Sheet, Workbook};
use crate::pic::{MediaDigest, Picture};
use crate::store::CellStyles;
use crate::sync::{MAX_COLS, MAX_ROWS};
use crate::tx::{RecalcScope, TxChangeSet, TxCollabSync, TxCommit, TxDelta, TxEffects, TxError};

/// 紧邻真实数据边界、存在可见边框或底色的空白模板区保护宽限（行）。
/// 保护常见财务报表/发票预留的空白填写区与隔行审批签字栏，避免误删用户有意留出的表格线模板。
pub const TEMPLATE_ROW_GRACE: u32 = 64;
/// 紧邻真实数据边界、存在可见边框或底色的空白模板区保护宽限（列）。
pub const TEMPLATE_COL_GRACE: u32 = 16;
/// 模板区探测允许与数据正文之间存在的小型空白分隔行（如 1–3 行空行后接签字栏/备注框）。
const TEMPLATE_MAX_GAP_ROWS: u32 = 3;
/// 模板区探测允许与数据正文之间存在的小型空白分隔列。
const TEMPLATE_MAX_GAP_COLS: u32 = 2;
/// 整列打印区域（如 `$A:$D`）内保守保留有限可见框线模板块的最大行数上限（防万行级幽灵边框失控）。
const PRINT_AREA_VISIBLE_ROW_CAP: u32 = 512;
/// 整行打印区域（如 `$1:$20`）内保守保留有限可见框线模板块的最大列数上限。
const PRINT_AREA_VISIBLE_COL_CAP: u32 = 64;

/// 工作簿保存紧缩标记（随 `WorkbookSlimUndo` 单步可逆，保存回执应用后清除）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SaveCompactionFlags {
    /// 落盘时跳过仅追加的 `xlsx_delta`，通过 `FreshStyles` 重建最小化 `xl/styles.xml`。
    pub styles: bool,
    /// 落盘时扫描全包 `.rels` 并清理无任何引用的孤立 `xl/media/*` 部件。
    pub media: bool,
    /// 落盘时通过 `rebuild_from_base` 重流化已清理幽灵行列的工作表以移除冗余 `<row>`/`<c>` XML。
    pub sheets: bool,
}

impl SaveCompactionFlags {
    #[inline]
    pub fn is_empty(self) -> bool {
        !self.styles && !self.media && !self.sheets
    }

    #[inline]
    pub fn merge(&mut self, other: Self) {
        self.styles |= other.styles;
        self.media |= other.media;
        self.sheets |= other.sheets;
    }
}

/// 图片压缩预设档位。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ImageQualityPreset {
    /// 屏幕查看：最长边 960 px，推荐 JPEG 质量 78。
    Screen960,
    /// 办公通用：最长边 1440 px，推荐 JPEG 质量 82（默认）。
    #[default]
    Office1440,
    /// 高清打印：最长边 2048 px，推荐 JPEG 质量 88。
    HighDef2048,
    /// 仅去重重复媒体字节，不重新编码或降采样。
    DedupOnly,
}

impl ImageQualityPreset {
    pub const ALL: [Self; 4] = [
        Self::Screen960,
        Self::Office1440,
        Self::HighDef2048,
        Self::DedupOnly,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Screen960 => "屏幕 (960px)",
            Self::Office1440 => "办公 (1440px)",
            Self::HighDef2048 => "高清 (2048px)",
            Self::DedupOnly => "仅去重",
        }
    }

    pub fn max_dim(self) -> Option<u32> {
        match self {
            Self::Screen960 => Some(960),
            Self::Office1440 => Some(1440),
            Self::HighDef2048 => Some(2048),
            Self::DedupOnly => None,
        }
    }

    pub fn default_jpeg_quality(self) -> u8 {
        match self {
            Self::Screen960 => 78,
            Self::Office1440 => 82,
            Self::HighDef2048 => 88,
            Self::DedupOnly => 85,
        }
    }
}

/// 用户在工作簿瘦身界面中勾选的清理选项。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlimOptions {
    pub clean_ghost_ranges: bool,
    pub clean_broken_names: bool,
    pub clean_unreferenced_names: bool,
    /// 用户在预览清单中显式取消勾选的未引用定义名称（按 `wb.names` 原始下标）。
    pub excluded_unreferenced_names: BTreeSet<usize>,
    pub clean_styles: bool,
    pub compress_images: bool,
    pub dedup_media: bool,
    pub clean_orphan_cell_images: bool,
    pub image_preset: ImageQualityPreset,
    pub jpeg_quality: u8,
    pub auto_backup: bool,
}

impl Default for SlimOptions {
    fn default() -> Self {
        Self {
            clean_ghost_ranges: true,
            clean_broken_names: true,
            clean_unreferenced_names: false,
            excluded_unreferenced_names: BTreeSet::new(),
            clean_styles: true,
            compress_images: true,
            dedup_media: true,
            clean_orphan_cell_images: true,
            image_preset: ImageQualityPreset::Office1440,
            jpeg_quality: ImageQualityPreset::Office1440.default_jpeg_quality(),
            auto_backup: true,
        }
    }
}

/// 工作簿中的单条媒体资源定位。
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MediaRefKind {
    Floating { sheet: usize, pic_idx: usize },
    CellImage { id: String },
}

/// 单条图片资源的只读扫描元数据（供分析预估与后台压缩复用）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaScanItem {
    pub kind: MediaRefKind,
    pub sheet_name: String,
    pub label: String,
    pub ext: String,
    pub part: Option<String>,
    pub is_lazy: bool,
    pub protected: bool,
    pub digest: Option<MediaDigest>,
    pub byte_len: u64,
    pub pixel_size: Option<(u32, u32)>,
    pub compressible_format: bool,
}

impl MediaScanItem {
    pub fn compression_candidate(&self) -> bool {
        self.compressible_format && self.byte_len >= 8 * 1024
    }
}

/// 磁盘与媒体头扫描输入（由 `scan_media_metadata` 在后台线程一次打开包收集）。
#[derive(Clone, Debug, Default)]
pub struct MediaScanInput {
    pub disk_file_bytes: Option<u64>,
    pub disk_xf_count: Option<usize>,
    pub items: Vec<MediaScanItem>,
    /// 磁盘包里 `_xlnm.*` 内置名称的公式，动态打印区域等可能引用自定义名称。
    pub builtin_name_formulas: Vec<String>,
}

/// 单条冗余定义名称条目（用于名称清单预览与精准删除）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlimNameItem {
    pub index: usize,
    pub name: String,
    pub scope: Option<usize>,
    pub scope_label: String,
    pub formula: String,
    pub reason: String,
}

/// 单张工作表的幽灵行列与尾部样式诊断结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SheetSlimReport {
    pub sheet_idx: usize,
    pub sheet_identity: u64,
    pub sheet_name: String,
    pub skipped_protected: bool,
    /// 真实内容边界（含数据、合并、对象、公式目标、打印区域等）；`None` 表示完全空白表。
    pub content_bounds: Option<(u32, u32)>,
    /// 保留连续可见边框/底色模板区后的受保护边界；仅清理严格超出该边界的尾部幽灵项。
    pub protected_bounds: Option<(u32, u32)>,
    /// 清理前尾部样式/尺寸触达的最大行列（用于对比展示）。
    pub tail_extent: Option<(u32, u32)>,
    pub ghost_style_cells: usize,
    pub ghost_row_style_rows: usize,
    pub ghost_col_style_cols: usize,
    pub ghost_row_heights: usize,
    pub ghost_col_widths: usize,
    /// 本表实际参与保护的连续模板行数（仅用于向用户透明展示安全边界）。
    pub preserved_template_rows: u32,
    pub preserved_template_cols: u32,
}

impl SheetSlimReport {
    pub fn total_ghost_items(&self) -> usize {
        self.ghost_style_cells
            + self.ghost_row_style_rows
            + self.ghost_col_style_cols
            + self.ghost_row_heights
            + self.ghost_col_widths
    }

    pub fn has_ghost_bloat(&self) -> bool {
        !self.skipped_protected && self.total_ghost_items() > 0
    }
}

/// 瘦身前后体积预估（按当前勾选选项即时重算）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SlimSizeEstimate {
    pub before_bytes: u64,
    pub before_is_exact_disk: bool,
    pub estimated_ghost_bytes: u64,
    pub estimated_name_bytes: u64,
    pub estimated_style_bytes: u64,
    pub estimated_dedup_bytes: u64,
    pub estimated_orphan_media_bytes: u64,
    pub estimated_compress_bytes: u64,
    pub total_estimated_savings: u64,
    pub estimated_after_bytes: u64,
}

/// 完整工作簿瘦身诊断报告。
#[derive(Clone, Debug, Default)]
pub struct SlimAnalysis {
    pub coord_epoch: u64,
    pub total_sheets: usize,
    pub protected_sheets: Vec<String>,
    pub sheet_reports: Vec<SheetSlimReport>,
    pub total_ghost_style_cells: usize,
    pub total_ghost_row_style_rows: usize,
    pub total_ghost_col_style_cols: usize,
    pub total_ghost_row_heights: usize,
    pub total_ghost_col_widths: usize,
    pub broken_names: Vec<SlimNameItem>,
    /// 包含 `#REF!` 但仍被活公式/验证/条件格式/图表/超链接等引用的定义名称（默认跳过，避免引用方变为 `#NAME?`）。
    pub referenced_broken_names: Vec<SlimNameItem>,
    pub unreferenced_names: Vec<SlimNameItem>,
    pub has_indirect_formulas: bool,
    // Keep only the graph already discovered by the analysis pass. No cell
    // scanning or recompilation is needed when changing the selected items.
    name_edges: std::sync::Arc<HashMap<usize, Vec<usize>>>,
    pub total_style_entries: usize,
    pub used_style_entries: usize,
    pub unused_style_entries: usize,
    pub duplicate_style_groups: usize,
    pub duplicate_style_entries: usize,
    pub disk_xf_count: Option<usize>,
    pub disk_xf_bloat: usize,
    pub floating_image_count: usize,
    pub cell_image_count: usize,
    pub lazy_image_count: usize,
    pub protected_image_count: usize,
    pub orphan_cell_image_ids: Vec<String>,
    pub orphan_cell_image_bytes: u64,
    pub duplicate_media_groups: usize,
    pub duplicate_media_items: usize,
    pub duplicate_media_bytes: u64,
    pub total_media_bytes: u64,
    pub compressible_image_count: usize,
    pub media_items: Vec<MediaScanItem>,
    pub disk_file_bytes: Option<u64>,
    pub estimated_logical_bytes: u64,
    pub is_legacy_binary_source: bool,
    pub has_vba: bool,
    pub load_incomplete: bool,
}

impl SlimAnalysis {
    pub fn removable_names(&self, opts: &SlimOptions) -> HashSet<usize> {
        let mut remove = HashSet::new();
        if opts.clean_broken_names {
            remove.extend(self.broken_names.iter().map(|item| item.index));
        }
        if opts.clean_unreferenced_names {
            remove.extend(self.unreferenced_names.iter()
                .filter(|it| !opts.excluded_unreferenced_names.contains(&it.index))
                .map(|it| it.index));
        }
        if remove.is_empty() || self.name_edges.is_empty() {
            return remove;
        }
        // A disconnected cycle can be removed. Keeping any parent, including a
        // hidden or system name, pins every descendant exactly once.
        let mut work: Vec<_> = self.name_edges.keys().copied()
            .filter(|i| !remove.contains(i)).collect();
        while let Some(i) = work.pop() {
            if let Some(children) = self.name_edges.get(&i) {
                work.extend(children.iter().copied().filter(|j| remove.remove(j)));
            }
        }
        remove
    }

    pub fn ghost_sheet_count(&self) -> usize {
        self.sheet_reports.iter().filter(|r| r.has_ghost_bloat()).count()
    }

    pub fn total_ghost_items(&self) -> usize {
        self.total_ghost_style_cells
            + self.total_ghost_row_style_rows
            + self.total_ghost_col_style_cols
            + self.total_ghost_row_heights
            + self.total_ghost_col_widths
    }

    pub fn total_redundant_styles(&self) -> usize {
        self.unused_style_entries
            .saturating_add(self.duplicate_style_entries)
            .max(self.disk_xf_bloat)
    }

    pub fn has_any_findings(&self) -> bool {
        self.total_ghost_items() > 0
            || !self.broken_names.is_empty()
            || !self.unreferenced_names.is_empty()
            || self.total_redundant_styles() > 0
            || self.duplicate_media_items > 0
            || !self.orphan_cell_image_ids.is_empty()
            || self.compressible_image_count > 0
    }

    /// 结合当前选项实时估算各项与总计可节省字节数（无 I/O，O(媒体数)）。
    pub fn estimate_savings(&self, opts: &SlimOptions) -> SlimSizeEstimate {
        let before_bytes = self
            .disk_file_bytes
            .unwrap_or(self.estimated_logical_bytes)
            .max(self.total_media_bytes);
        let before_is_exact_disk = self
            .disk_file_bytes
            .is_some_and(|disk| disk == before_bytes);

        // OOXML 压缩后保守估算：每个空样式格 ~14 B、行/列样式与尺寸 ~18 B
        let estimated_ghost_bytes = if opts.clean_ghost_ranges {
            (self.total_ghost_style_cells as u64).saturating_mul(14)
                + ((self.total_ghost_row_style_rows
                    + self.total_ghost_col_style_cols
                    + self.total_ghost_row_heights
                    + self.total_ghost_col_widths) as u64)
                    .saturating_mul(18)
        } else {
            0
        };

        let estimated_name_bytes = (self.removable_names(opts).len() as u64).saturating_mul(64);

        let estimated_style_bytes = if opts.clean_styles {
            (self.total_redundant_styles() as u64).saturating_mul(42)
        } else {
            0
        };

        let estimated_orphan_media_bytes = if opts.clean_orphan_cell_images {
            self.orphan_cell_image_bytes
        } else {
            0
        };

        let estimated_dedup_bytes = if opts.dedup_media {
            self.duplicate_media_bytes
        } else {
            0
        };

        let estimated_compress_bytes = if opts.compress_images
            && opts.image_preset != ImageQualityPreset::DedupOnly
        {
            estimate_image_compression_savings(&self.media_items, opts)
        } else {
            0
        };

        let raw_total = estimated_ghost_bytes
            .saturating_add(estimated_name_bytes)
            .saturating_add(estimated_style_bytes)
            .saturating_add(estimated_orphan_media_bytes)
            .saturating_add(estimated_dedup_bytes)
            .saturating_add(estimated_compress_bytes);
        // 估算值永不超过总大小（保留基础 OOXML 骨架下限）
        let cap = before_bytes.saturating_sub(2_048.min(before_bytes));
        let total_estimated_savings = raw_total.min(cap);
        let estimated_after_bytes = before_bytes.saturating_sub(total_estimated_savings);

        SlimSizeEstimate {
            before_bytes,
            before_is_exact_disk,
            estimated_ghost_bytes,
            estimated_name_bytes,
            estimated_style_bytes,
            estimated_dedup_bytes,
            estimated_orphan_media_bytes,
            estimated_compress_bytes,
            total_estimated_savings,
            estimated_after_bytes,
        }
    }
}

fn estimate_image_compression_savings(items: &[MediaScanItem], opts: &SlimOptions) -> u64 {
    let Some(max_dim) = opts.image_preset.max_dim() else {
        return 0;
    };
    let mut seen_digests: HashSet<MediaDigest> = HashSet::new();
    let mut total = 0u64;
    let q_factor = ((opts.jpeg_quality.clamp(50, 95) as f64) / 85.0).clamp(0.55, 1.15);
    for item in items {
        if item.protected || !item.compression_candidate() {
            continue;
        }
        if let Some(d) = item.digest {
            if !seen_digests.insert(d) {
                continue;
            }
        }
        let ratio = match item.pixel_size {
            Some((w, h)) if w > 0 && h > 0 => {
                let long_edge = w.max(h);
                let scale = if long_edge > max_dim {
                    (max_dim as f64 / long_edge as f64).powi(2)
                } else {
                    1.0
                };
                let fmt_factor = match item.ext.as_str() {
                    "bmp" | "dib" | "tif" | "tiff" => 0.12,
                    "png" => 0.35,
                    _ => 0.72,
                };
                (scale * fmt_factor * q_factor).clamp(0.08, 0.92)
            }
            _ => match item.ext.as_str() {
                "bmp" | "dib" | "tif" | "tiff" => 0.15,
                "png" => 0.45,
                _ => 0.80,
            },
        };
        let target = ((item.byte_len as f64) * ratio).round() as u64;
        if target < item.byte_len {
            total = total.saturating_add(item.byte_len - target);
        }
    }
    total
}

/// 后台图片压缩阶段针对单条图片产出的优化结果（仅在确实更小或发生去重时提交）。
#[derive(Clone, Debug)]
pub struct CompressedMediaResult {
    pub kind: MediaRefKind,
    pub original_bytes: Arc<Vec<u8>>,
    pub new_bytes: Arc<Vec<u8>>,
    pub new_ext: String,
    pub new_width: Option<u32>,
    pub new_height: Option<u32>,
    pub was_compressed: bool,
    pub was_deduplicated: bool,
}

/// 单张工作表的瘦身修改载荷。
#[derive(Clone, Debug)]
pub struct SheetSlimPatch {
    pub sheet: usize,
    pub sheet_identity: u64,
    /// `Some((max_keep_row, max_keep_col))` 表示裁剪超出此保护边界的尾部幽灵样式与尺寸；
    /// `None` 表示不执行本表的幽灵清理。内层 `None` 代表工作表完全空白，清理全部幽灵项。
    pub trim_ghost_bounds: Option<(Option<u32>, Option<u32>)>,
    /// 严格等价样式号规范化映射 `(old_sid -> canonical_sid)`（仅含 `old != canonical`）。
    pub style_remap: Vec<(u16, u16)>,
    /// 需要替换的浮动图片更新（已含水合后的 `original_bytes` 供无损撤销）。
    pub picture_updates: Vec<PictureSlimUpdate>,
}

/// 单张浮动图片的替换载荷（含原始水合字节，保障 `瘦身 → 保存 → 撤销 → 再保存` 无损）。
#[derive(Clone, Debug)]
pub struct PictureSlimUpdate {
    pub pic_idx: usize,
    pub original_bytes: Option<Arc<Vec<u8>>>,
    pub new_part: String,
    pub new_ext: String,
    pub new_data: Arc<Vec<u8>>,
    pub was_compressed: bool,
    pub was_deduplicated: bool,
}

/// 单条内嵌单元格图片的替换载荷。
#[derive(Clone, Debug)]
pub struct CellImageSlimUpdate {
    pub id: String,
    pub new_asset: CellImage,
    pub was_compressed: bool,
    pub was_deduplicated: bool,
}

/// 统一工作簿瘦身事务意图（通过 `TxIntent::WorkbookSlim` 提交）。
#[derive(Clone, Debug)]
pub struct WorkbookSlimIntent {
    pub expected_coord_epoch: u64,
    pub sheet_patches: Vec<SheetSlimPatch>,
    pub next_names: Option<Vec<(String, Option<usize>, String)>>,
    pub cell_image_updates: Vec<CellImageSlimUpdate>,
    pub remove_orphan_cell_images: Vec<String>,
    pub save_compaction: SaveCompactionFlags,
    pub skipped_protected_sheets: Vec<String>,
}

/// 瘦身执行后的真实结果汇总（用于结果对比报告与状态提示）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SlimExecutionSummary {
    pub ghost_style_cells_removed: usize,
    pub ghost_row_style_rows_removed: usize,
    pub ghost_col_style_cols_removed: usize,
    pub ghost_row_heights_reset: usize,
    pub ghost_col_widths_reset: usize,
    pub names_removed: usize,
    pub style_refs_remapped: usize,
    pub styles_compacted_on_save: bool,
    pub images_compressed: usize,
    pub images_deduplicated: usize,
    pub orphan_cell_images_removed: usize,
    pub media_bytes_before: u64,
    pub media_bytes_after: u64,
    pub estimated_xml_bytes_freed: u64,
    pub skipped_protected_sheets: Vec<String>,
}

impl SlimExecutionSummary {
    pub fn media_bytes_saved(&self) -> u64 {
        self.media_bytes_before.saturating_sub(self.media_bytes_after)
    }

    pub fn total_estimated_saved(&self) -> u64 {
        self.media_bytes_saved()
            .saturating_add(self.estimated_xml_bytes_freed)
    }

    pub fn is_noop(&self) -> bool {
        self.ghost_style_cells_removed == 0
            && self.ghost_row_style_rows_removed == 0
            && self.ghost_col_style_cols_removed == 0
            && self.ghost_row_heights_reset == 0
            && self.ghost_col_widths_reset == 0
            && self.names_removed == 0
            && self.style_refs_remapped == 0
            && !self.styles_compacted_on_save
            && self.images_compressed == 0
            && self.images_deduplicated == 0
            && self.orphan_cell_images_removed == 0
    }
}

/// 单张工作表的 CoW 可逆快照（所有字段均为 O(1) `Arc` 共享结构）。
#[derive(Clone, Debug)]
pub struct SheetSlimUndo {
    pub sheet: usize,
    pub sheet_identity: u64,
    pub styles: Option<(CellStyles, CellStyles)>,
    pub row_styles: Option<(AxisStyles, AxisStyles)>,
    pub col_styles: Option<(AxisStyles, AxisStyles)>,
    pub rows: Option<(Axis, Axis)>,
    pub cols: Option<(Axis, Axis)>,
    pub auto_row_heights: Option<(HiddenIndices, HiddenIndices)>,
    pub pictures: Option<(Vec<Picture>, Vec<Picture>)>,
}

/// 工作簿瘦身单步撤销/重做载荷（挂载于 `TxDelta::WorkbookSlim`）。
#[derive(Clone, Debug)]
pub struct WorkbookSlimUndo {
    pub sheets: Vec<SheetSlimUndo>,
    pub names: Option<(
        Vec<(String, Option<usize>, String)>,
        Vec<(String, Option<usize>, String)>,
    )>,
    /// 受影响的 `cell_images` 条目：`(id, before_opt, after_opt)`。
    pub cell_images: Vec<(String, Option<CellImage>, Option<CellImage>)>,
    /// 受影响的 `cell_image_catalog` 成员变化：`(id, before_present, after_present)`。
    pub catalog_changes: Vec<(String, bool, bool)>,
    /// 受影响的 `retired_cell_images` 成员变化：`(id, before_present, after_present)`。
    pub retired_changes: Vec<(String, bool, bool)>,
    pub save_compaction: (SaveCompactionFlags, SaveCompactionFlags),
    pub cell_images_dirty: (bool, bool),
    pub summary: SlimExecutionSummary,
}

impl WorkbookSlimUndo {
    pub fn is_empty(&self) -> bool {
        self.sheets.is_empty()
            && self.names.is_none()
            && self.cell_images.is_empty()
            && self.catalog_changes.is_empty()
            && self.retired_changes.is_empty()
            && self.save_compaction.0 == self.save_compaction.1
            && self.cell_images_dirty.0 == self.cell_images_dirty.1
    }

    pub fn touched_media(&self) -> bool {
        !self.cell_images.is_empty()
            || self.sheets.iter().any(|s| s.pictures.is_some())
            || self.save_compaction.1.media
    }
}

// ============================================================================
// 1. 磁盘与媒体只读扫描（零 `image` crate 依赖，单次打开 ZIP）
// ============================================================================

/// 判断图片扩展名是否属于可安全解码压缩的位图格式（跳过动图 GIF 与矢量 SVG/EMF/WMF）。
pub fn is_compressible_image_ext(ext: &str, bytes_prefix: Option<&[u8]>) -> bool {
    if let Some(b) = bytes_prefix {
        if b.len() >= 6 && (&b[..6] == b"GIF87a" || &b[..6] == b"GIF89a") {
            return false;
        }
        if b.len() >= 8 && &b[..8] == b"\x89PNG\r\n\x1a\n" {
            let mut rest = &b[8..];
            while rest.len() >= 8 {
                match &rest[4..8] {
                    b"acTL" => return false,
                    b"IDAT" | b"IEND" => break,
                    _ => {}
                }
                let n = u32::from_be_bytes(rest[..4].try_into().unwrap()) as usize;
                let Some(next) = rest.get(n.saturating_add(12)..) else {
                    break;
                };
                rest = next;
            }
            return true;
        }
        if b.len() >= 3 && b[0] == 0xFF && b[1] == 0xD8 {
            return true;
        }
        if b.len() >= 2 && &b[..2] == b"BM" {
            return true;
        }
        if b.len() >= 12 && &b[..4] == b"RIFF" && &b[8..12] == b"WEBP" {
            return true;
        }
        if b.len() >= 4 && (&b[..4] == b"II*\0" || &b[..4] == b"MM\0*") {
            return true;
        }
    }
    matches!(
        ext.trim_start_matches('.').to_ascii_lowercase().as_str(),
        "png" | "jpg" | "jpeg" | "bmp" | "dib" | "tif" | "tiff" | "webp"
    )
}

fn parse_styles_xf_count(styles_xml: &str) -> Option<usize> {
    let pos = styles_xml.find("<cellXfs")?;
    let rest = &styles_xml[pos..];
    let gt = rest.find('>')?;
    let tag = &rest[..gt];
    if let Some(cp) = tag.find("count=\"") {
        let after = &tag[cp + 7..];
        if let Some(end) = after.find('"') {
            if let Ok(n) = after[..end].parse::<usize>() {
                return Some(n);
            }
        }
    }
    let close = rest.find("</cellXfs>")?;
    Some(rest[..close].matches("<xf").count())
}

/// 收集工作簿中所有受保护工作表引用的 `DISPIMG` 图片 ID。
pub fn protected_sheet_cell_image_ids(wb: &Workbook) -> HashSet<String> {
    let mut ids = HashSet::new();
    let mut calc = None;
    let mut has_dynamic = false;
    for (si, sh) in wb.sheets.iter().enumerate() {
        if sh.protection.is_none() {
            continue;
        }
        for (loc, cell) in sh.formula_cells() {
            if let Some(fr) = cell.formula_ref() {
                let formula = fr.as_cow();
                if !crate::cell_images::referenced_ids(formula.as_ref(), loc.row, loc.col, &mut ids)
                {
                    has_dynamic = true;
                    calc.get_or_insert_with(|| crate::formula::Calc::new(wb))
                        .collect_image_ids(si, loc.row, loc.col, &mut ids);
                }
            }
        }
    }
    if has_dynamic {
        ids.extend(wb.cell_image_catalog.iter().cloned());
    }
    ids
}

/// 单次打开磁盘归档（如存在）收集真实文件体积、`xl/styles.xml` 的 `<cellXfs>` 数，
/// 以及所有浮动图片（含延迟加载）和内嵌 `cell_images` 的字节数、SHA-256 与像素尺寸。
pub fn scan_media_metadata(wb: &Workbook) -> MediaScanInput {
    let disk_file_bytes = wb
        .path
        .as_deref()
        .and_then(|p| std::fs::metadata(p).ok())
        .map(|m| m.len());

    let mut zip_src = wb.open_media_zip_source();
    let disk_xf_count = zip_src
        .as_mut()
        .and_then(|src| {
            src.read_part("xl/styles.xml", crate::fixups::MAX_META_PART_BYTES as usize)
        })
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .and_then(|xml| parse_styles_xf_count(&xml));
    let builtin_name_formulas = zip_src
        .as_mut()
        .filter(|_| !wb.names.is_empty())
        .and_then(|src| {
            src.read_part("xl/workbook.xml", crate::fixups::MAX_META_PART_BYTES as usize)
        })
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .map(|xml| crate::patch::builtin_name_formulas_xml(&xml))
        .unwrap_or_default();

    // 预索引所有磁盘延迟加载的浮动图片（单次打开 ZIP，按 part 去重）
    let mut lazy_parts: BTreeSet<String> = BTreeSet::new();
    for sh in &wb.sheets {
        for pic in &sh.pictures {
            if pic.data.is_none() && !pic.part.is_empty() {
                lazy_parts.insert(pic.part.clone());
            }
        }
    }
    let mut lazy_meta: HashMap<String, (MediaDigest, Option<(u32, u32)>, bool)> =
        HashMap::new();
    if let Some(src) = zip_src.as_mut() {
        for part in &lazy_parts {
            if let Some(bytes) = src.read_part(part, crate::sync::MAX_MEDIA_ASSET_BYTES as usize) {
                let digest = MediaDigest::of_bytes(&bytes);
                let dims = crate::pic_write::image_size(&bytes);
                // Animation control chunks follow IHDR. The old 16-byte prefix never included them.
                let ext = part.rsplit_once('.').map_or("", |(_, ext)| ext);
                let compressible = is_compressible_image_ext(ext, Some(&bytes));
                lazy_meta.insert(part.clone(), (digest, dims, compressible));
            }
        }
    }

    let protected_cell_imgs = protected_sheet_cell_image_ids(wb);
    let mut items = Vec::new();

    for (si, sh) in wb.sheets.iter().enumerate() {
        let protected = sh.protection.is_some();
        for (pi, pic) in sh.pictures.iter().enumerate() {
            let label = if pic.name.trim().is_empty() {
                format!("{} · 图片 {}", sh.name, pi + 1)
            } else {
                format!("{} · {}", sh.name, pic.name)
            };
            let ext = if pic.ext.is_empty() {
                pic.part
                    .rsplit_once('.')
                    .map(|(_, e)| e.to_ascii_lowercase())
                    .unwrap_or_else(|| "png".into())
            } else {
                pic.ext.to_ascii_lowercase()
            };
            if let Some(data) = pic.data.as_ref() {
                let digest = MediaDigest::of_arc(data);
                let dims = crate::pic_write::image_size(data);
                let compressible = is_compressible_image_ext(&ext, Some(data));
                items.push(MediaScanItem {
                    kind: MediaRefKind::Floating {
                        sheet: si,
                        pic_idx: pi,
                    },
                    sheet_name: sh.name.clone(),
                    label,
                    ext,
                    part: (!pic.part.is_empty()).then(|| pic.part.clone()),
                    is_lazy: false,
                    protected,
                    digest: Some(digest),
                    byte_len: data.len() as u64,
                    pixel_size: dims,
                    compressible_format: compressible,
                });
            } else if let Some(&(digest, dims, compressible)) = lazy_meta.get(&pic.part) {
                items.push(MediaScanItem {
                    kind: MediaRefKind::Floating {
                        sheet: si,
                        pic_idx: pi,
                    },
                    sheet_name: sh.name.clone(),
                    label,
                    ext,
                    part: Some(pic.part.clone()),
                    is_lazy: true,
                    protected,
                    digest: Some(digest),
                    byte_len: digest.byte_len,
                    pixel_size: dims,
                    compressible_format: compressible,
                });
            } else {
                items.push(MediaScanItem {
                    kind: MediaRefKind::Floating {
                        sheet: si,
                        pic_idx: pi,
                    },
                    sheet_name: sh.name.clone(),
                    label,
                    ext: ext.clone(),
                    part: (!pic.part.is_empty()).then(|| pic.part.clone()),
                    is_lazy: true,
                    protected,
                    digest: None,
                    byte_len: 0,
                    pixel_size: None,
                    compressible_format: is_compressible_image_ext(&ext, None),
                });
            }
        }
    }

    for (id, asset) in &wb.cell_images {
        let digest = asset.media_digest();
        let ext = asset.ext.to_ascii_lowercase();
        let dims = crate::pic_write::image_size(&asset.data)
            .or_else(|| (asset.width > 0 && asset.height > 0).then_some((asset.width, asset.height)));
        let label = if asset.alt.trim().is_empty() {
            format!("嵌入图片 {id}")
        } else {
            format!("嵌入图片 {} ({})", asset.alt.trim(), id)
        };
        items.push(MediaScanItem {
            kind: MediaRefKind::CellImage { id: id.clone() },
            sheet_name: String::new(),
            label,
            ext: ext.clone(),
            part: None,
            is_lazy: false,
            protected: protected_cell_imgs.contains(id),
            digest: Some(digest),
            byte_len: asset.data.len() as u64,
            pixel_size: dims,
            compressible_format: is_compressible_image_ext(&ext, Some(&asset.data)),
        });
    }

    MediaScanInput {
        disk_file_bytes,
        disk_xf_count,
        items,
        builtin_name_formulas,
    }
}

// ============================================================================
// 2. 深度诊断分析（真实内容边界 + 模板保护 + 名称/样式/媒体检测）
// ============================================================================

/// 一站式只读深度诊断（包含磁盘文件大小、样式表 XF 膨胀和延迟加载图片扫描）。
pub fn analyze_workbook_with_disk(wb: &Workbook) -> SlimAnalysis {
    let media = scan_media_metadata(wb);
    analyze_workbook(wb, Some(&media))
}

/// 纯内存只读深度诊断（可传入预先收集的 `MediaScanInput` 或传 `None` 进行纯内存快速扫描）。
pub fn analyze_workbook(wb: &Workbook, media_input: Option<&MediaScanInput>) -> SlimAnalysis {
    let owned_media;
    let media = match media_input {
        Some(m) => m,
        None => {
            owned_media = scan_media_metadata(wb);
            &owned_media
        }
    };

    let sheet_count = wb.sheets.len();
    let sheet_index_by_lower: HashMap<String, usize> = wb
        .sheets
        .iter()
        .enumerate()
        .map(|(i, s)| (s.name.to_ascii_lowercase(), i))
        .collect();

    // 1. 跨表扫描公式、条件格式、数据验证、图表、透视表、表格中的单元格目标边界与定义名称引用
    let mut formula_max_bounds: Vec<Option<(u32, u32)>> = vec![None; sheet_count];
    let mut ref_collector = NameRefCollector::new(wb, &sheet_index_by_lower);
    collect_workbook_references(wb, &sheet_index_by_lower, &mut formula_max_bounds, &mut ref_collector);
    // 内置名称只用来标记引用。工作表可能已调整顺序，逐表都查一遍，宁可多保留。
    let mut unused_bounds = vec![None; sheet_count];
    for formula in &media.builtin_name_formulas {
        for ctx in std::iter::once(None).chain((0..sheet_count).map(Some)) {
            ref_collector.scan_formula_str(formula, ctx, 0, 0, None, &mut unused_bounds);
        }
    }

    // 2. 逐表计算真实内容边界、模板保护边界与幽灵行列/尾部样式数量
    let mut sheet_reports = Vec::with_capacity(sheet_count);
    let mut protected_sheets = Vec::new();
    let mut total_ghost_style_cells = 0usize;
    let mut total_ghost_row_style_rows = 0usize;
    let mut total_ghost_col_style_cols = 0usize;
    let mut total_ghost_row_heights = 0usize;
    let mut total_ghost_col_widths = 0usize;
    let mut total_cells_est = 0usize;

    for (si, sh) in wb.sheets.iter().enumerate() {
        total_cells_est = total_cells_est.saturating_add(sh.len());
        let skipped_protected = sh.protection.is_some();
        if skipped_protected {
            protected_sheets.push(sh.name.clone());
        }
        let content_bounds = compute_sheet_content_bounds(
            wb,
            si,
            sh,
            formula_max_bounds[si],
            &sheet_index_by_lower,
        );
        let (protected_bounds, preserved_template_rows, preserved_template_cols) =
            compute_template_protected_bounds(wb, sh, content_bounds);
        let tail_extent = compute_sheet_tail_extent(sh);

        let (ghost_cells, ghost_r_styles, ghost_c_styles, ghost_r_heights, ghost_c_widths) =
            if skipped_protected {
                (0, 0, 0, 0, 0)
            } else {
                count_sheet_ghost_items(sh, protected_bounds)
            };

        total_ghost_style_cells = total_ghost_style_cells.saturating_add(ghost_cells);
        total_ghost_row_style_rows = total_ghost_row_style_rows.saturating_add(ghost_r_styles);
        total_ghost_col_style_cols = total_ghost_col_style_cols.saturating_add(ghost_c_styles);
        total_ghost_row_heights = total_ghost_row_heights.saturating_add(ghost_r_heights);
        total_ghost_col_widths = total_ghost_col_widths.saturating_add(ghost_c_widths);

        sheet_reports.push(SheetSlimReport {
            sheet_idx: si,
            sheet_identity: sh.identity,
            sheet_name: sh.name.clone(),
            skipped_protected,
            content_bounds,
            protected_bounds,
            tail_extent,
            ghost_style_cells: ghost_cells,
            ghost_row_style_rows: ghost_r_styles,
            ghost_col_style_cols: ghost_c_styles,
            ghost_row_heights: ghost_r_heights,
            ghost_col_widths: ghost_c_widths,
            preserved_template_rows,
            preserved_template_cols,
        });
    }

    // 3. 定义名称分析（#REF! 失效名称 vs 仍有活引用的局部 #REF! 名称 vs 未引用孤立名称，含传递闭包与系统名称豁免）
    let (broken_names, referenced_broken_names, unreferenced_names) =
        classify_defined_names(wb, &ref_collector);

    // 4. 样式表分析（已用数、未用数、严格等价重复组、磁盘 XF 膨胀）
    let style_stats = analyze_styles(wb, media.disk_xf_count);

    // 5. 媒体统计（浮动/嵌入、延迟加载、受保护、孤立 cell_images、SHA-256 重复、可压缩数）
    let has_dynamic_dispimg = crate::cell_images::has_dynamic_dispimg_formulas(wb);
    let live_formula_img_ids = crate::cell_images::formula_image_ids(wb);
    let protected_cell_imgs = protected_sheet_cell_image_ids(wb);
    let mut orphan_cell_image_ids = Vec::new();
    let mut orphan_cell_image_bytes = 0u64;
    for (id, asset) in &wb.cell_images {
        let protected_dynamic_catalog =
            has_dynamic_dispimg && wb.cell_image_catalog.contains(id);
        if !live_formula_img_ids.contains(id)
            && !protected_cell_imgs.contains(id)
            && !protected_dynamic_catalog
        {
            orphan_cell_image_ids.push(id.clone());
            orphan_cell_image_bytes = orphan_cell_image_bytes.saturating_add(asset.data.len() as u64);
        }
    }
    let orphan_set: HashSet<&str> = orphan_cell_image_ids.iter().map(String::as_str).collect();

    let mut floating_image_count = 0usize;
    let mut cell_image_count = 0usize;
    let mut lazy_image_count = 0usize;
    let mut protected_image_count = 0usize;
    let mut compressible_image_count = 0usize;
    // 按 (part 或 unique key) 估算磁盘/内存真实媒体体积，同时按 digest 统计可合并的重复媒体字节
    let mut digest_groups: HashMap<MediaDigest, Vec<&MediaScanItem>> = HashMap::new();
    let mut seen_parts: HashSet<(&str, u64)> = HashSet::new();
    let mut total_media_bytes = 0u64;

    for item in &media.items {
        match &item.kind {
            MediaRefKind::Floating { .. } => floating_image_count += 1,
            MediaRefKind::CellImage { .. } => cell_image_count += 1,
        }
        if item.is_lazy {
            lazy_image_count += 1;
        }
        if item.protected {
            protected_image_count += 1;
        }
        let is_orphan_ci = matches!(&item.kind, MediaRefKind::CellImage { id } if orphan_set.contains(id.as_str()));
        if !item.protected && !is_orphan_ci && item.compression_candidate() {
            compressible_image_count += 1;
        }
        if let Some(part) = item.part.as_deref() {
            if seen_parts.insert((part, item.byte_len)) {
                total_media_bytes = total_media_bytes.saturating_add(item.byte_len);
            }
        } else {
            total_media_bytes = total_media_bytes.saturating_add(item.byte_len);
        }
        if let Some(d) = item.digest {
            if !is_orphan_ci {
                digest_groups.entry(d).or_default().push(item);
            }
        }
    }

    let mut duplicate_media_groups = 0usize;
    let mut duplicate_media_items = 0usize;
    let mut duplicate_media_bytes = 0u64;
    for (digest, group) in &digest_groups {
        // The writer can share floating parts with floating parts and cell assets with
        // cell assets. A protected reference cannot be selected as the writable original.
        let mut floating_parts = HashSet::new();
        let mut cell_assets = HashSet::new();
        for item in group.iter().filter(|item| !item.protected) {
            match &item.kind {
                MediaRefKind::Floating { .. } => {
                    if let Some(p) = item.part.as_deref() {
                        floating_parts.insert(p);
                    }
                }
                MediaRefKind::CellImage { id } => {
                    if let Some(asset) = wb.cell_images.get(id) {
                        cell_assets.insert(std::sync::Arc::as_ptr(&asset.data));
                    }
                }
            }
        }
        for count in [floating_parts.len(), cell_assets.len()] {
            if count > 1 {
                let removable = count - 1;
                duplicate_media_groups += 1;
                duplicate_media_items += removable;
                duplicate_media_bytes = duplicate_media_bytes
                    .saturating_add(digest.byte_len.saturating_mul(removable as u64));
            }
        }
    }

    let estimated_logical_bytes = 4_096u64
        .saturating_add(total_media_bytes)
        .saturating_add((total_cells_est as u64).saturating_mul(24))
        .saturating_add((total_ghost_style_cells as u64).saturating_mul(16))
        .saturating_add((wb.styles.len() as u64).saturating_mul(48))
        .saturating_add((wb.names.len() as u64).saturating_mul(64));

    SlimAnalysis {
        coord_epoch: wb.coord_epoch(),
        total_sheets: sheet_count,
        protected_sheets,
        sheet_reports,
        total_ghost_style_cells,
        total_ghost_row_style_rows,
        total_ghost_col_style_cols,
        total_ghost_row_heights,
        total_ghost_col_widths,
        broken_names,
        referenced_broken_names,
        unreferenced_names,
        has_indirect_formulas: ref_collector.has_indirect,
        name_edges: std::sync::Arc::new(ref_collector.name_edges),
        total_style_entries: style_stats.total_entries,
        used_style_entries: style_stats.used_entries,
        unused_style_entries: style_stats.unused_entries,
        duplicate_style_groups: style_stats.duplicate_groups,
        duplicate_style_entries: style_stats.duplicate_entries,
        disk_xf_count: media.disk_xf_count,
        disk_xf_bloat: style_stats.disk_xf_bloat,
        floating_image_count,
        cell_image_count,
        lazy_image_count,
        protected_image_count,
        orphan_cell_image_ids,
        orphan_cell_image_bytes,
        duplicate_media_groups,
        duplicate_media_items,
        duplicate_media_bytes,
        total_media_bytes,
        compressible_image_count,
        media_items: media.items.clone(),
        disk_file_bytes: media.disk_file_bytes,
        estimated_logical_bytes,
        is_legacy_binary_source: wb.biff8_source.is_some() || wb.xlsb_source.is_some(),
        has_vba: wb.has_vba,
        load_incomplete: wb.load_incomplete,
    }
}

#[inline]
fn extend_bound(slot: &mut Option<(u32, u32)>, r: u32, c: u32) {
    let r = r.min(MAX_ROWS - 1);
    let c = c.min(MAX_COLS - 1);
    match slot {
        Some((mr, mc)) => {
            *mr = (*mr).max(r);
            *mc = (*mc).max(c);
        }
        None => *slot = Some((r, c)),
    }
}

/// 智能范围边界扩展：整列范围（`r2 >= MAX_ROWS - 1`）不拉爆行边界，整行范围（`c2 >= MAX_COLS - 1`）不拉爆列边界。
#[inline]
fn extend_smart_rect(slot: &mut Option<(u32, u32)>, (r1, c1, r2, c2): (u32, u32, u32, u32)) {
    let (r1, r2) = (r1.min(r2), r1.max(r2));
    let (c1, c2) = (c1.min(c2), c1.max(c2));
    let keep_r = if r2 >= MAX_ROWS - 1 { r1 } else { r2 };
    let keep_c = if c2 >= MAX_COLS - 1 { c1 } else { c2 };
    extend_bound(slot, keep_r, keep_c);
}

fn compute_sheet_content_bounds(
    wb: &Workbook,
    si: usize,
    sh: &Sheet,
    formula_ref_bound: Option<(u32, u32)>,
    sheet_index_by_lower: &HashMap<String, usize>,
) -> Option<(u32, u32)> {
    let mut bound: Option<(u32, u32)> = None;

    if let Some((_, _, r2, c2)) = sh.used_bounds() {
        extend_bound(&mut bound, r2, c2);
    }
    if let Some((fr, fc)) = formula_ref_bound {
        extend_bound(&mut bound, fr, fc);
    }
    for &(_, _, r2, c2) in sh.merges.iter() {
        extend_bound(&mut bound, r2, c2);
    }
    for &(_, (_, _, r2, c2)) in &sh.arrays {
        extend_bound(&mut bound, r2, c2);
    }
    for pic in &sh.pictures {
        extend_bound(&mut bound, pic.rect.0.max(pic.rect.2), pic.rect.1.max(pic.rect.3));
    }
    for ch in sh.charts.iter() {
        extend_bound(&mut bound, ch.anchor.0.max(ch.anchor.2), ch.anchor.1.max(ch.anchor.3));
        if let crate::charts::ChartPlacement::FreeSize {
            col_off,
            row_off,
            width_emu,
            height_emu,
        } = ch.placement
        {
            let x2 = (sh.cols.pos(ch.anchor.1)
                + (col_off.max(0) as f32 + width_emu.max(0) as f32)
                    / crate::charts::EMU_PER_PX as f32)
                .max(0.0);
            let y2 = (sh.rows.pos(ch.anchor.0)
                + (row_off.max(0) as f32 + height_emu.max(0) as f32)
                    / crate::charts::EMU_PER_PX as f32)
                .max(0.0);
            if x2.is_finite() && y2.is_finite() {
                extend_bound(&mut bound, sh.rows.index_at(y2), sh.cols.index_at(x2));
            }
        }
    }
    // 注意：TextBox / DisplayShape / ForeignAnchor 坐标元组为 (col, col_off, row, row_off)
    for tb in &sh.textboxes {
        extend_bound(&mut bound, tb.from.2.max(tb.to.2), tb.from.0.max(tb.to.0));
    }
    for ds in &sh.display_shapes {
        extend_bound(&mut bound, ds.from.2.max(ds.to.2), ds.from.0.max(ds.to.0));
    }
    for fa in &sh.foreign_anchors {
        let max_r = fa.to.map_or(fa.from.2, |t| fa.from.2.max(t.2));
        let max_c = fa.to.map_or(fa.from.0, |t| fa.from.0.max(t.0));
        extend_bound(&mut bound, max_r, max_c);
    }
    for t in &sh.tables {
        extend_smart_rect(&mut bound, t.range);
    }
    if let Some(f) = &sh.filter {
        extend_smart_rect(&mut bound, f.range);
    }
    for dv in &sh.dv {
        for &rect in &dv.ranges {
            extend_smart_rect(&mut bound, rect);
        }
    }
    for blk in &sh.cf.blocks {
        for &rect in &blk.ranges {
            extend_smart_rect(&mut bound, rect);
        }
    }
    for k in sh.notes.keys() {
        extend_bound(&mut bound, k.row, k.col);
    }
    for k in sh.threads.keys() {
        extend_bound(&mut bound, k.row, k.col);
    }
    for (&pos, hl) in sh.hyperlinks.iter() {
        extend_smart_rect(&mut bound, hl.rect(pos));
    }
    for &(r, c) in sh.ignored_errors.iter() {
        extend_bound(&mut bound, r, c);
    }
    for pr in &sh.protected_ranges {
        for &rect in &pr.sqref {
            extend_smart_rect(&mut bound, rect);
        }
    }
    for sc in &sh.scenarios {
        for &((r, c), _) in &sc.cells {
            extend_bound(&mut bound, r, c);
        }
    }
    for sp in &sh.sparklines {
        extend_bound(&mut bound, sp.r, sp.c);
        let src_matches = match sp.source_sheet.as_deref() {
            None => true,
            Some(name) => name.eq_ignore_ascii_case(&sh.name),
        };
        if src_matches {
            extend_smart_rect(&mut bound, sp.rect);
        }
    }
    // 跨表迷你图引用到本表的数据源
    for (other_si, other_sh) in wb.sheets.iter().enumerate() {
        if other_si == si {
            continue;
        }
        for sp in &other_sh.sparklines {
            if sp
                .source_sheet
                .as_deref()
                .is_some_and(|n| sheet_index_by_lower.get(&n.to_ascii_lowercase()) == Some(&si))
            {
                extend_smart_rect(&mut bound, sp.rect);
            }
        }
    }
    // 透视表目标区、数据源区与切片器/日程表占位区域（支持跨表独立仪表盘切片器）
    for pv in &wb.pivots {
        if pv.target_sheet == si {
            extend_bound(&mut bound, pv.anchor.0, pv.anchor.1);
            extend_smart_rect(&mut bound, pv.rect);
        }
        let is_source = pv.source_sheet_id == Some(sh.identity)
            || pv.source_sheet.eq_ignore_ascii_case(&sh.name);
        if is_source {
            extend_smart_rect(&mut bound, pv.spec.source);
        }
        for slicer in &pv.options.slicers {
            let on_this_sheet = match slicer.display_sheet {
                Some(id) => id == sh.identity,
                None => pv.target_sheet == si,
            };
            if !on_this_sheet {
                continue;
            }
            let x1 = if slicer.pos[0].is_finite() { slicer.pos[0].max(0.0) } else { 0.0 };
            let y1 = if slicer.pos[1].is_finite() { slicer.pos[1].max(0.0) } else { 0.0 };
            let w = if slicer.width.is_finite() { slicer.width.max(0.0) } else { 0.0 };
            let h = if slicer.height.is_finite() { slicer.height.max(0.0) } else { 0.0 };
            let x2 = x1 + w;
            let y2 = y1 + h;
            if x2.is_finite() && y2.is_finite() {
                let r_axis = sh.rows.index_at(y2);
                let c_axis = sh.cols.index_at(x2);
                let r_ooxml = (y2 / 20.0).floor().clamp(0.0, (MAX_ROWS - 1) as f32) as u32;
                let c_ooxml = (x2 / 64.0).floor().clamp(0.0, (MAX_COLS - 1) as f32) as u32;
                extend_bound(&mut bound, r_axis.max(r_ooxml), c_axis.max(c_ooxml));
            }
        }
    }
    for ep in &wb.external_pivots {
        if ep.sheet_id == sh.identity {
            extend_smart_rect(&mut bound, ep.rect);
        }
    }
    // 冻结窗格、分级大纲与手动分页符
    if let Some((fr, fc)) = sh.freeze {
        if fr > 0 {
            let cur_c = bound.map_or(0, |(_, c)| c);
            extend_bound(&mut bound, fr - 1, cur_c);
        }
        if fc > 0 {
            let cur_r = bound.map_or(0, |(r, _)| r);
            extend_bound(&mut bound, cur_r, fc - 1);
        }
    }
    for (&r, &lv) in sh.row_levels.iter() {
        if lv > 0 && r < MAX_ROWS {
            let cur_c = bound.map_or(0, |(_, c)| c);
            extend_bound(&mut bound, r, cur_c);
        }
    }
    for (&c, &lv) in sh.col_levels.iter() {
        if lv > 0 && c < MAX_COLS {
            let cur_r = bound.map_or(0, |(r, _)| r);
            extend_bound(&mut bound, cur_r, c);
        }
    }
    for &r in &sh.page.row_breaks {
        if r > 0 && r < MAX_ROWS {
            let cur_c = bound.map_or(0, |(_, c)| c);
            extend_bound(&mut bound, r, cur_c);
        }
    }
    for &c in &sh.page.col_breaks {
        if c > 0 && c < MAX_COLS {
            let cur_r = bound.map_or(0, |(r, _)| r);
            extend_bound(&mut bound, cur_r, c);
        }
    }
    // 页面打印区域与重复标题行列
    if let Some(pa) = sh.page.print_area {
        extend_smart_rect(&mut bound, pa);
    }
    if let Some((_, tr2)) = sh.page.title_rows {
        let cur_c = bound.map_or(0, |(_, c)| c);
        extend_bound(&mut bound, tr2, cur_c);
    }
    if let Some((_, tc2)) = sh.page.title_cols {
        let cur_r = bound.map_or(0, |(r, _)| r);
        extend_bound(&mut bound, cur_r, tc2);
    }

    bound
}

/// 判断某个样式号在空白格上是否具有可见视觉效果（边框、斜线或填充）。
/// 仅修改字体/字号/对齐/数字格式的空白格视觉不可见，不属于模板边框。
pub fn style_has_visible_empty_appearance(wb: &Workbook, sid: u16) -> bool {
    if sid == 0 {
        return false;
    }
    let st = wb.styles.get(sid);
    let has_border = st.border.iter().any(|b| !b.is_none()) || st.diagonal.is_some();
    let has_fill = st.fill.is_some()
        || st.fill_pattern.is_some_and(|p| p.kind != 0)
        || wb
            .styles
            .pattern_of(sid)
            .is_some_and(|p| !matches!(p.kind.as_str(), "" | "none"))
        || wb.styles.theme_of(sid).fill.is_some();
    has_border || has_fill
}

/// 在真实内容边界之外，保护紧邻数据的连续小块可见边框/底色模板区（如发票/报销单预留填写行），
/// 但截断失控的万行级幽灵边框或远端孤岛样式。
fn compute_template_protected_bounds(
    wb: &Workbook,
    sh: &Sheet,
    content_bounds: Option<(u32, u32)>,
) -> (Option<(u32, u32)>, u32, u32) {
    let Some((base_r, base_c)) = content_bounds else {
        // 完全空白表：检查左上角 (0..TEMPLATE_ROW_GRACE, 0..TEMPLATE_COL_GRACE) 是否是小型纯模板表
        let mut vis_max: Option<(u32, u32)> = None;
        let mut rows = [false; TEMPLATE_ROW_GRACE as usize + 1];
        let mut cols = [false; TEMPLATE_COL_GRACE as usize + 1];
        for (pos, sid) in sh.styles.iter_rect((0, 0, TEMPLATE_ROW_GRACE, TEMPLATE_COL_GRACE)) {
            if !style_has_visible_empty_appearance(wb, sid) {
                continue;
            }
            rows[pos.row as usize] = true;
            cols[pos.col as usize] = true;
            if pos.row < TEMPLATE_ROW_GRACE && pos.col < TEMPLATE_COL_GRACE {
                extend_bound(&mut vis_max, pos.row, pos.col);
            }
        }
        // An isolated cell (even on the probe boundary) or a distant row/column
        // style is not a continuous fill through the template.
        for (axis, seen) in [(&sh.row_styles, rows.as_mut_slice()), (&sh.col_styles, cols.as_mut_slice())] {
            for span in axis.spans() {
                let start = span.start as usize;
                let end = (span.end as usize + 1).min(seen.len());
                if start < end && style_has_visible_empty_appearance(wb, span.style_id) {
                    seen[start..end].fill(true);
                }
            }
        }
        if let Some((vr, vc)) = vis_max
            && !rows.iter().all(|&v| v)
            && !cols.iter().all(|&v| v)
        {
            return (Some((vr, vc)), vr + 1, vc + 1);
        }
        return (None, 0, 0);
    };

    // 探测紧邻 `base_r + 1 ..= base_r + TEMPLATE_ROW_GRACE + 1`（宽限 + 1 作为失控哨兵）的可见样式行；
    // 允许正文与签字栏/备注区之间存在最多 `TEMPLATE_MAX_GAP_ROWS` 行空白分隔。
    let row_probe_hi = base_r.saturating_add(TEMPLATE_ROW_GRACE + 1).min(MAX_ROWS - 1);
    let mut row_has_visible = vec![false; (row_probe_hi.saturating_sub(base_r)) as usize];
    if base_r < MAX_ROWS - 1 {
        let r_start = base_r + 1;
        // A signature box may start just to the right of the last column of the title.
        let probe_c = base_c.saturating_add(TEMPLATE_MAX_GAP_COLS + 1).min(MAX_COLS - 1);
        for (pos, sid) in sh.styles.iter_rect((r_start, 0, row_probe_hi, probe_c)) {
            if style_has_visible_empty_appearance(wb, sid) {
                row_has_visible[(pos.row - r_start) as usize] = true;
            }
        }
        for sp in sh.row_styles.spans_in_range(r_start, row_probe_hi) {
            if style_has_visible_empty_appearance(wb, sp.style_id) {
                let lo = sp.start.max(r_start);
                let hi = sp.end.min(row_probe_hi);
                for r in lo..=hi {
                    row_has_visible[(r - r_start) as usize] = true;
                }
            }
        }
    }
    // 失控的那一段不保护，但它前面隔着空行、紧邻正文的小块模板仍要保留。
    let mut rows_before_last_gap: u32 = 0;
    let mut last_visible_row_offset: Option<u32> = None;
    let mut blank_row_run: u32 = 0;
    let mut row_runaway = false;
    for (idx, &v) in row_has_visible.iter().enumerate() {
        if v {
            if blank_row_run > 0 {
                rows_before_last_gap = last_visible_row_offset.unwrap_or(0);
            }
            blank_row_run = 0;
            if idx as u32 >= TEMPLATE_ROW_GRACE {
                row_runaway = true;
                break;
            }
            last_visible_row_offset = Some(idx as u32 + 1);
        } else {
            blank_row_run += 1;
            if blank_row_run > TEMPLATE_MAX_GAP_ROWS {
                break;
            }
        }
    }
    // 超过 TEMPLATE_ROW_GRACE 的可见边框行视为失控整列刷格式（不保护）
    let mut kept_template_rows = if row_runaway {
        rows_before_last_gap
    } else {
        last_visible_row_offset.unwrap_or(0)
    };

    // 整列打印区域（如 `$A:$D`）在 `extend_smart_rect` 中折叠了 `keep_r`；
    // 若打印列内存在有限可见框线/底色模板（<= PRINT_AREA_VISIBLE_ROW_CAP 行且其后无失控框线），保守予以保留。
    if let Some((pa_r1, pa_c1, pa_r2, pa_c2)) = sh.page.print_area {
        let (pa_r1, pa_r2) = (pa_r1.min(pa_r2), pa_r1.max(pa_r2));
        let (pa_c1, pa_c2) = (pa_c1.min(pa_c2), pa_c1.max(pa_c2));
        if pa_r2 >= MAX_ROWS - 1 && base_r < MAX_ROWS - 1 {
            let r_start = base_r + 1;
            let cap_r = base_r
                .saturating_add(PRINT_AREA_VISIBLE_ROW_CAP)
                .min(MAX_ROWS - 1);
            let runaway_past_cap = if cap_r < MAX_ROWS - 1 {
                let cell_past = sh.styles.max_coords().is_some_and(|(sr, _)| {
                    sr > cap_r
                        && sh
                            .styles
                            .iter_rect((cap_r + 1, pa_c1, sr, pa_c2))
                            .any(|(_, sid)| style_has_visible_empty_appearance(wb, sid))
                });
                let row_past = sh
                    .row_styles
                    .spans_in_range(cap_r + 1, MAX_ROWS - 1)
                    .any(|sp| style_has_visible_empty_appearance(wb, sp.style_id));
                cell_past || row_past
            } else {
                false
            };
            if !runaway_past_cap {
                let mut max_vis_r: Option<u32> = None;
                for (pos, sid) in sh.styles.iter_rect((r_start, pa_c1, cap_r, pa_c2)) {
                    if style_has_visible_empty_appearance(wb, sid) {
                        max_vis_r = Some(max_vis_r.map_or(pos.row, |m| m.max(pos.row)));
                    }
                }
                for sp in sh.row_styles.spans_in_range(r_start, cap_r) {
                    if style_has_visible_empty_appearance(wb, sp.style_id) {
                        let hi = sp.end.min(cap_r);
                        max_vis_r = Some(max_vis_r.map_or(hi, |m| m.max(hi)));
                    }
                }
                if let Some(vr) = max_vis_r
                    && vr >= pa_r1
                {
                    kept_template_rows = kept_template_rows.max(vr.saturating_sub(base_r));
                }
            }
        }
    }

    // 对称探测紧邻 `base_c + 1 ..= base_c + TEMPLATE_COL_GRACE + 1` 的可见样式列
    let col_probe_hi = base_c.saturating_add(TEMPLATE_COL_GRACE + 1).min(MAX_COLS - 1);
    let col_probe_max_r = base_r.saturating_add(kept_template_rows).min(MAX_ROWS - 1);
    let mut col_has_visible = vec![false; (col_probe_hi.saturating_sub(base_c)) as usize];
    if base_c < MAX_COLS - 1 {
        let c_start = base_c + 1;
        for (pos, sid) in sh.styles.iter_rect((0, c_start, col_probe_max_r, col_probe_hi)) {
            if style_has_visible_empty_appearance(wb, sid) {
                col_has_visible[(pos.col - c_start) as usize] = true;
            }
        }
        for sp in sh.col_styles.spans_in_range(c_start, col_probe_hi) {
            if style_has_visible_empty_appearance(wb, sp.style_id) {
                let lo = sp.start.max(c_start);
                let hi = sp.end.min(col_probe_hi);
                for c in lo..=hi {
                    col_has_visible[(c - c_start) as usize] = true;
                }
            }
        }
    }
    let mut cols_before_last_gap: u32 = 0;
    let mut last_visible_col_offset: Option<u32> = None;
    let mut blank_col_run: u32 = 0;
    let mut col_runaway = false;
    for (idx, &v) in col_has_visible.iter().enumerate() {
        if v {
            if blank_col_run > 0 {
                cols_before_last_gap = last_visible_col_offset.unwrap_or(0);
            }
            blank_col_run = 0;
            if idx as u32 >= TEMPLATE_COL_GRACE {
                col_runaway = true;
                break;
            }
            last_visible_col_offset = Some(idx as u32 + 1);
        } else {
            blank_col_run += 1;
            if blank_col_run > TEMPLATE_MAX_GAP_COLS {
                break;
            }
        }
    }
    let mut kept_template_cols = if col_runaway {
        cols_before_last_gap
    } else {
        last_visible_col_offset.unwrap_or(0)
    };

    // 整行打印区域（如 `$1:$20`）的对称保守模板保护
    if let Some((pa_r1, pa_c1, pa_r2, pa_c2)) = sh.page.print_area {
        let (pa_r1, pa_r2) = (pa_r1.min(pa_r2), pa_r1.max(pa_r2));
        let (pa_c1, pa_c2) = (pa_c1.min(pa_c2), pa_c1.max(pa_c2));
        if pa_c2 >= MAX_COLS - 1 && base_c < MAX_COLS - 1 {
            let c_start = base_c + 1;
            let cap_c = base_c
                .saturating_add(PRINT_AREA_VISIBLE_COL_CAP)
                .min(MAX_COLS - 1);
            let runaway_past_cap = if cap_c < MAX_COLS - 1 {
                let cell_past = sh.styles.max_coords().is_some_and(|(_, sc)| {
                    sc > cap_c
                        && sh
                            .styles
                            .iter_rect((pa_r1, cap_c + 1, pa_r2, sc))
                            .any(|(_, sid)| style_has_visible_empty_appearance(wb, sid))
                });
                let col_past = sh
                    .col_styles
                    .spans_in_range(cap_c + 1, MAX_COLS - 1)
                    .any(|sp| style_has_visible_empty_appearance(wb, sp.style_id));
                cell_past || col_past
            } else {
                false
            };
            if !runaway_past_cap {
                let mut max_vis_c: Option<u32> = None;
                for (pos, sid) in sh.styles.iter_rect((pa_r1, c_start, pa_r2, cap_c)) {
                    if style_has_visible_empty_appearance(wb, sid) {
                        max_vis_c = Some(max_vis_c.map_or(pos.col, |m| m.max(pos.col)));
                    }
                }
                for sp in sh.col_styles.spans_in_range(c_start, cap_c) {
                    if style_has_visible_empty_appearance(wb, sp.style_id) {
                        let hi = sp.end.min(cap_c);
                        max_vis_c = Some(max_vis_c.map_or(hi, |m| m.max(hi)));
                    }
                }
                if let Some(vc) = max_vis_c
                    && vc >= pa_c1
                {
                    kept_template_cols = kept_template_cols.max(vc.saturating_sub(base_c));
                }
            }
        }
    }

    (
        Some((
            base_r.saturating_add(kept_template_rows).min(MAX_ROWS - 1),
            base_c.saturating_add(kept_template_cols).min(MAX_COLS - 1),
        )),
        kept_template_rows,
        kept_template_cols,
    )
}

fn compute_sheet_tail_extent(sh: &Sheet) -> Option<(u32, u32)> {
    let mut ext: Option<(u32, u32)> = None;
    if let Some((_, _, r2, c2)) = sh.used_bounds() {
        extend_bound(&mut ext, r2, c2);
    }
    if let Some((sr, sc)) = sh.styles.max_coords() {
        extend_bound(&mut ext, sr, sc);
    }
    if let Some(rr) = sh.row_styles.max_index() {
        let c = ext.map_or(0, |(_, c)| c);
        extend_bound(&mut ext, rr, c);
    }
    if let Some(cc) = sh.col_styles.max_index() {
        let r = ext.map_or(0, |(r, _)| r);
        extend_bound(&mut ext, r, cc);
    }
    for sp in sh.rows.spans() {
        if sp.size > 0.0 {
            let c = ext.map_or(0, |(_, c)| c);
            extend_bound(&mut ext, sp.end, c);
        }
    }
    for sp in sh.cols.spans() {
        if sp.size > 0.0 {
            let r = ext.map_or(0, |(r, _)| r);
            extend_bound(&mut ext, r, sp.end);
        }
    }
    ext
}

fn count_axis_custom_nonzero_after(axis: &Axis, start_incl: u32) -> usize {
    let mut count = 0usize;
    for sp in axis.spans() {
        if sp.size <= 0.0 || sp.end < start_incl {
            continue;
        }
        let lo = sp.start.max(start_incl);
        count = count.saturating_add((sp.end - lo) as usize + 1);
    }
    count
}

fn count_sheet_ghost_items(
    sh: &Sheet,
    protected_bounds: Option<(u32, u32)>,
) -> (usize, usize, usize, usize, usize) {
    match protected_bounds {
        None => {
            let ghost_cells = sh.styles.len();
            let ghost_r_styles = sh.row_styles.len();
            let ghost_c_styles = sh.col_styles.len();
            let ghost_r_heights = count_axis_custom_nonzero_after(&sh.rows, 0);
            let ghost_c_widths = count_axis_custom_nonzero_after(&sh.cols, 0);
            (
                ghost_cells,
                ghost_r_styles,
                ghost_c_styles,
                ghost_r_heights,
                ghost_c_widths,
            )
        }
        Some((keep_r, keep_c)) => {
            let mut ghost_cells = 0usize;
            if !sh.styles.is_empty() {
                if let Some((sr, sc)) = sh.styles.max_coords()
                    && (sr > keep_r || sc > keep_c)
                {
                    if keep_r < MAX_ROWS - 1 && sr > keep_r {
                        ghost_cells += sh
                            .styles
                            .iter_rect((keep_r + 1, 0, sr, MAX_COLS - 1))
                            .count();
                    }
                    if keep_c < MAX_COLS - 1 && sc > keep_c {
                        ghost_cells += sh
                            .styles
                            .iter_rect((0, keep_c + 1, keep_r, sc))
                            .count();
                    }
                }
            }
            let ghost_r_styles = if keep_r < MAX_ROWS - 1 {
                sh.row_styles.count_in_range(keep_r + 1, MAX_ROWS - 1)
            } else {
                0
            };
            let ghost_c_styles = if keep_c < MAX_COLS - 1 {
                sh.col_styles.count_in_range(keep_c + 1, MAX_COLS - 1)
            } else {
                0
            };
            let ghost_r_heights = if keep_r < MAX_ROWS - 1 {
                count_axis_custom_nonzero_after(&sh.rows, keep_r + 1)
            } else {
                0
            };
            let ghost_c_widths = if keep_c < MAX_COLS - 1 {
                count_axis_custom_nonzero_after(&sh.cols, keep_c + 1)
            } else {
                0
            };
            (
                ghost_cells,
                ghost_r_styles,
                ghost_c_styles,
                ghost_r_heights,
                ghost_c_widths,
            )
        }
    }
}

// ============================================================================
// 3. 公式与定义名称引用图分析
// ============================================================================

struct NameRefCollector<'a> {
    wb: &'a Workbook,
    sheet_index_by_lower: &'a HashMap<String, usize>,
    /// 键为 `(name_lowercase, scope)` -> 对应的 `wb.names` 下标
    name_lookup: HashMap<(String, Option<usize>), Vec<usize>>,
    /// 直接从工作表公式/验证/条件格式/图表/透视表/表格触达的定义名称下标
    root_referenced: HashSet<usize>,
    /// 定义名称内部对其他定义名称的引用边：`src_idx -> dst_idx`
    name_edges: HashMap<usize, Vec<usize>>,
    /// 工作簿中是否存在 `INDIRECT(...)` 动态引用
    has_indirect: bool,
}

impl<'a> NameRefCollector<'a> {
    fn new(wb: &'a Workbook, sheet_index_by_lower: &'a HashMap<String, usize>) -> Self {
        let mut name_lookup: HashMap<(String, Option<usize>), Vec<usize>> = HashMap::new();
        for (i, (name, scope, _)) in wb.names.iter().enumerate() {
            name_lookup
                .entry((name.to_ascii_lowercase(), *scope))
                .or_default()
                .push(i);
        }
        Self {
            wb,
            sheet_index_by_lower,
            name_lookup,
            root_referenced: HashSet::new(),
            name_edges: HashMap::new(),
            has_indirect: false,
        }
    }

    fn resolve_name_indices(&self, raw_name: &str, sheet_ctx: Option<usize>, explicit_sheet: bool) -> Vec<usize> {
        let low = raw_name.to_ascii_lowercase();
        if let Some(si) = sheet_ctx {
            if let Some(v) = self.name_lookup.get(&(low.clone(), Some(si))) {
                return v.clone();
            }
        }
        if !explicit_sheet {
            if let Some(v) = self.name_lookup.get(&(low, None)) {
                return v.clone();
            }
        }
        Vec::new()
    }

    fn mark_name_hit(&mut self, from_name_idx: Option<usize>, raw_name: &str, sheet_ctx: Option<usize>, explicit_sheet: bool) {
        let targets = self.resolve_name_indices(raw_name, sheet_ctx, explicit_sheet);
        if targets.is_empty() {
            return;
        }
        match from_name_idx {
            Some(src) => {
                self.name_edges.entry(src).or_default().extend(targets);
            }
            None => {
                self.root_referenced.extend(targets);
            }
        }
    }

    fn scan_formula_str(
        &mut self,
        formula: &str,
        sheet_ctx: Option<usize>,
        row: u32,
        col: u32,
        from_name_idx: Option<usize>,
        bounds_out: &mut [Option<(u32, u32)>],
    ) {
        let trimmed = formula.trim().trim_start_matches('=').trim();
        if trimmed.is_empty() {
            return;
        }
        if let Ok(ast) = crate::formula::compile_at(trimmed, row, col) {
            let mut bound_locals = Vec::new();
            self.walk_node(
                ast.as_ref(),
                sheet_ctx,
                from_name_idx,
                &mut bound_locals,
                bounds_out,
            );
        } else {
            // AST 解析失败时，按词法保守扫描未加引号的标识符，避免误判仍在使用的名称
            self.scan_unquoted_identifiers_fallback(trimmed, sheet_ctx, from_name_idx);
        }
    }

    fn scan_unquoted_identifiers_fallback(
        &mut self,
        text: &str,
        sheet_ctx: Option<usize>,
        from_name_idx: Option<usize>,
    ) {
        let mut in_dquote = false;
        let mut in_squote = false;
        let mut tok = String::new();
        let flush = |collector: &mut Self, t: &mut String| {
            if !t.is_empty() {
                if t.eq_ignore_ascii_case("INDIRECT") {
                    collector.has_indirect = true;
                }
                collector.mark_name_hit(from_name_idx, t, sheet_ctx, false);
                t.clear();
            }
        };
        for ch in text.chars() {
            if in_dquote {
                if ch == '"' {
                    in_dquote = false;
                }
                continue;
            }
            if in_squote {
                if ch == '\'' {
                    in_squote = false;
                }
                continue;
            }
            match ch {
                '"' => {
                    flush(self, &mut tok);
                    in_dquote = true;
                }
                '\'' => {
                    flush(self, &mut tok);
                    in_squote = true;
                }
                c if c == '_' || c == '.' || c.is_alphanumeric() => tok.push(c),
                _ => flush(self, &mut tok),
            }
        }
        flush(self, &mut tok);
    }

    fn is_current_workbook_qualifier(&self, qualifier: &str) -> bool {
        let q = qualifier.trim();
        if q.is_empty() {
            return false;
        }
        if q == "0" {
            return true;
        }
        if let Some(cur_name) = self
            .wb
            .path
            .as_deref()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            && q.eq_ignore_ascii_case(cur_name)
        {
            return true;
        }
        let lower = q.to_ascii_lowercase();
        let looks_like_workbook = [
            ".xlsx", ".xlsm", ".xlsb", ".xls", ".xltx", ".xltm", ".ods",
        ]
        .iter()
        .any(|ext| lower.ends_with(ext));
        if !looks_like_workbook {
            return false;
        }
        // 若该文件名明确登记在外部工作簿链接表中，则属于外部引用而非本工作簿自限定名称
        let is_external_link = self.wb.links.iter().any(|link| {
            let tail = link
                .target
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(link.target.as_str());
            !tail.is_empty() && tail.eq_ignore_ascii_case(q)
        });
        !is_external_link
    }

    fn resolve_ref_sheets(&self, r: &RefExpr, default_sheet: Option<usize>) -> Vec<usize> {
        if let Some(book) = r.book.as_deref()
            && !self.is_current_workbook_qualifier(book)
        {
            return Vec::new();
        }
        match (&r.sheet, &r.sheet2) {
            (None, _) => default_sheet.into_iter().collect(),
            (Some(s1), None) => self
                .sheet_index_by_lower
                .get(&s1.to_ascii_lowercase())
                .copied()
                .into_iter()
                .collect(),
            (Some(s1), Some(s2)) => {
                let i1 = self.sheet_index_by_lower.get(&s1.to_ascii_lowercase()).copied();
                let i2 = self.sheet_index_by_lower.get(&s2.to_ascii_lowercase()).copied();
                match (i1, i2) {
                    (Some(a), Some(b)) => (a.min(b)..=a.max(b)).collect(),
                    (Some(a), None) | (None, Some(a)) => vec![a],
                    (None, None) => Vec::new(),
                }
            }
        }
    }

    fn walk_node(
        &mut self,
        node: &Node,
        sheet_ctx: Option<usize>,
        from_name_idx: Option<usize>,
        bound_locals: &mut Vec<String>,
        bounds_out: &mut [Option<(u32, u32)>],
    ) {
        match node {
            Node::Ref(r) | Node::Spill(r) => {
                if r.row >= 0 && r.col >= 0 {
                    for si in self.resolve_ref_sheets(r, sheet_ctx) {
                        if let Some(slot) = bounds_out.get_mut(si) {
                            extend_bound(slot, r.row as u32, r.col as u32);
                        }
                    }
                }
            }
            Node::Range(a, b) => {
                if a.row >= 0 && a.col >= 0 && b.row >= 0 && b.col >= 0 {
                    for si in self.resolve_ref_sheets(a, sheet_ctx) {
                        if let Some(slot) = bounds_out.get_mut(si) {
                            extend_smart_rect(
                                slot,
                                (a.row as u32, a.col as u32, b.row as u32, b.col as u32),
                            );
                        }
                    }
                }
            }
            Node::Name(n) => {
                if !bound_locals.iter().rev().any(|v| v.eq_ignore_ascii_case(n)) {
                    self.mark_name_hit(from_name_idx, n, sheet_ctx, false);
                }
            }
            Node::ScopedName { book, sheet, name } => {
                if let Some(bk) = book.as_deref()
                    && !self.is_current_workbook_qualifier(bk)
                {
                    return;
                }
                if let Some(sh_name) = sheet {
                    if let Some(&target_si) = self
                        .sheet_index_by_lower
                        .get(&sh_name.to_ascii_lowercase())
                    {
                        // 优先命中工作表级名称，不存在时回退工作簿级（兼容 Excel 动态图表 `Sheet1!WorkbookName`）
                        self.mark_name_hit(from_name_idx, name, Some(target_si), false);
                    } else if book.is_none() && self.is_current_workbook_qualifier(sh_name) {
                        // 兼容 Excel 动态图表 `<c:f>Book1.xlsx!MySeries</c:f>` / `'Report.xlsx'!MySeries`
                        self.mark_name_hit(from_name_idx, name, None, false);
                    }
                } else {
                    // 兼容 `[0]!MySeries` / `[Book1.xlsx]!MySeries`
                    let ctx = if book.is_some() { None } else { sheet_ctx };
                    self.mark_name_hit(from_name_idx, name, ctx, false);
                }
            }
            Node::Func(fname, args) => {
                let raw_name = fname.as_str();
                let short = raw_name.rsplit('.').next().unwrap_or(raw_name);
                if short.eq_ignore_ascii_case("LET") && args.len() >= 3 {
                    let base = bound_locals.len();
                    for pair in args[..args.len() - 1].chunks_exact(2) {
                        if let Node::Name(v) = &pair[0] {
                            self.walk_node(&pair[1], sheet_ctx, from_name_idx, bound_locals, bounds_out);
                            bound_locals.push(v.clone());
                        }
                    }
                    self.walk_node(
                        args.last().unwrap(),
                        sheet_ctx,
                        from_name_idx,
                        bound_locals,
                        bounds_out,
                    );
                    bound_locals.truncate(base);
                    return;
                }
                if short.eq_ignore_ascii_case("LAMBDA") && !args.is_empty() {
                    let base = bound_locals.len();
                    for p in &args[..args.len() - 1] {
                        if let Node::Name(v) = p {
                            bound_locals.push(v.clone());
                        }
                    }
                    self.walk_node(
                        args.last().unwrap(),
                        sheet_ctx,
                        from_name_idx,
                        bound_locals,
                        bounds_out,
                    );
                    bound_locals.truncate(base);
                    return;
                }
                // HYPERLINK("#名称", …) 跳转到工作簿内的名称，删掉名称链接就失效。
                if short.eq_ignore_ascii_case("HYPERLINK")
                    && let Some(Node::Text(lit)) = args.first()
                    && let Some(target) = lit.trim().strip_prefix('#')
                    && !target.is_empty()
                {
                    self.mark_name_hit(from_name_idx, target, sheet_ctx, false);
                }
                if short.eq_ignore_ascii_case("INDIRECT") {
                    self.has_indirect = true;
                    // 若首参数是静态字面量（如 INDIRECT("MyList") / INDIRECT("Sheet1!A1:B20")），记录直接命中与边界
                    if let Some(Node::Text(lit)) = args.first() {
                        let target = lit.trim();
                        if !target.is_empty() {
                            self.mark_name_hit(from_name_idx, target, sheet_ctx, false);
                            if !target.contains('(')
                                && let Ok(ast) = crate::formula::compile_at(target, 0, 0)
                            {
                                match ast.as_ref() {
                                    Node::Ref(_)
                                    | Node::Spill(_)
                                    | Node::Range(_, _)
                                    | Node::Name(_)
                                    | Node::ScopedName { .. } => {
                                        self.walk_node(
                                            ast.as_ref(),
                                            sheet_ctx,
                                            from_name_idx,
                                            bound_locals,
                                            bounds_out,
                                        );
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                }
                // 支持将自定义 LAMBDA 名称作为函数调用（如 `=TaxCalc(A1)`）
                if !self.wb.names.is_empty()
                    && !bound_locals.iter().any(|v| v.eq_ignore_ascii_case(raw_name))
                {
                    self.mark_name_hit(from_name_idx, raw_name, sheet_ctx, false);
                }
                for arg in args {
                    self.walk_node(arg, sheet_ctx, from_name_idx, bound_locals, bounds_out);
                }
            }
            Node::DynRange(a, b) | Node::Intersect(a, b) | Node::Binary(_, a, b) => {
                self.walk_node(a, sheet_ctx, from_name_idx, bound_locals, bounds_out);
                self.walk_node(b, sheet_ctx, from_name_idx, bound_locals, bounds_out);
            }
            Node::Union(items) => {
                for item in items {
                    self.walk_node(item, sheet_ctx, from_name_idx, bound_locals, bounds_out);
                }
            }
            Node::Implicit(x) | Node::Unary(_, x) | Node::Percent(x) => {
                self.walk_node(x, sheet_ctx, from_name_idx, bound_locals, bounds_out);
            }
            _ => {}
        }
    }
}

fn collect_workbook_references(
    wb: &Workbook,
    sheet_index_by_lower: &HashMap<String, usize>,
    bounds_out: &mut [Option<(u32, u32)>],
    collector: &mut NameRefCollector<'_>,
) {
    // 1. 所有工作表的单元格公式、数据验证、条件格式、图表、表格计算列
    for (si, sh) in wb.sheets.iter().enumerate() {
        for (loc, cell) in sh.formula_cells() {
            if let Some(fr) = cell.formula_ref() {
                let f = fr.as_cow();
                collector.scan_formula_str(f.as_ref(), Some(si), loc.row, loc.col, None, bounds_out);
            }
        }
        for dv in &sh.dv {
            let anchor = dv.ranges.first().map_or((0, 0), |&(r, c, _, _)| (r, c));
            if !dv.f1.trim().is_empty() {
                collector.scan_formula_str(&dv.f1, Some(si), anchor.0, anchor.1, None, bounds_out);
            }
            if !dv.f2.trim().is_empty() {
                collector.scan_formula_str(&dv.f2, Some(si), anchor.0, anchor.1, None, bounds_out);
            }
        }
        for blk in &sh.cf.blocks {
            let anchor = blk.ranges.first().map_or((0, 0), |&(r, c, _, _)| (r, c));
            for rule in &blk.rules {
                match &rule.kind {
                    CfKind::Expr { formula, .. } => {
                        collector.scan_formula_str(formula, Some(si), anchor.0, anchor.1, None, bounds_out);
                    }
                    CfKind::CellIs { a, b, .. } => {
                        if !a.trim().is_empty() {
                            collector.scan_formula_str(a, Some(si), anchor.0, anchor.1, None, bounds_out);
                        }
                        if !b.trim().is_empty() {
                            collector.scan_formula_str(b, Some(si), anchor.0, anchor.1, None, bounds_out);
                        }
                    }
                    CfKind::Scale { points } => {
                        for (cfvo, _) in points {
                            if cfvo.kind == CfvoKind::Formula && !cfvo.formula.trim().is_empty() {
                                collector.scan_formula_str(
                                    &cfvo.formula,
                                    Some(si),
                                    anchor.0,
                                    anchor.1,
                                    None,
                                    bounds_out,
                                );
                            }
                        }
                    }
                    CfKind::Bar { min, max, .. } => {
                        for cfvo in [min, max] {
                            if cfvo.kind == CfvoKind::Formula && !cfvo.formula.trim().is_empty() {
                                collector.scan_formula_str(
                                    &cfvo.formula,
                                    Some(si),
                                    anchor.0,
                                    anchor.1,
                                    None,
                                    bounds_out,
                                );
                            }
                        }
                    }
                    CfKind::IconSet { thresholds, .. } => {
                        for cfvo in thresholds {
                            if cfvo.kind == CfvoKind::Formula && !cfvo.formula.trim().is_empty() {
                                collector.scan_formula_str(
                                    &cfvo.formula,
                                    Some(si),
                                    anchor.0,
                                    anchor.1,
                                    None,
                                    bounds_out,
                                );
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        for ch in sh.charts.iter() {
            for field in crate::charts::ChartFormula::fields(ch) {
                if let Some(r) = field.get(ch)
                    && !r.trim().is_empty()
                {
                    collector.scan_formula_str(r, Some(si), 0, 0, None, bounds_out);
                }
            }
        }
        for (&pos, hl) in sh.hyperlinks.iter() {
            if !hl.external && hl.target.is_empty() {
                let loc = hl.location.trim().trim_start_matches('#').trim();
                if !loc.is_empty() && !loc.starts_with('/') {
                    collector.scan_formula_str(loc, Some(si), pos.0, pos.1, None, bounds_out);
                    if !loc.contains('!') && !loc.contains(':') {
                        collector.mark_name_hit(None, loc, Some(si), false);
                    }
                }
            }
        }
        for t in &sh.tables {
            for f in t.calculated_columns.values() {
                if !f.trim().is_empty() {
                    collector.scan_formula_str(f, Some(si), t.range.0, t.range.1, None, bounds_out);
                }
            }
        }
    }

    // 2. 透视表数据源名称、计算字段/项公式与切片器/日程表缓存定义名称
    for pv in &wb.pivots {
        let src_si = pv
            .source_sheet_id
            .and_then(|id| wb.sheets.iter().position(|s| s.identity == id))
            .or_else(|| sheet_index_by_lower.get(&pv.source_sheet.to_ascii_lowercase()).copied());
        if let Some(sn) = pv.source_name.as_deref() {
            collector.mark_name_hit(None, sn.trim(), src_si, false);
        }
        for slicer in &pv.options.slicers {
            let cn = slicer.cache_name.trim();
            if !cn.is_empty() {
                collector.mark_name_hit(None, cn, None, false);
            }
        }
        for (_, expr) in &pv.options.calc_fields {
            collector.scan_formula_str(expr, src_si, 0, 0, None, bounds_out);
        }
        for (_, expr) in &pv.options.calc_items {
            collector.scan_formula_str(expr, src_si, 0, 0, None, bounds_out);
        }
    }
    for (si, _, expr) in &wb.pivot_calc_fields {
        collector.scan_formula_str(expr, Some(*si), 0, 0, None, bounds_out);
    }

    // 3. 定义名称自身的定义公式（收集名称间传递依赖边，并扩展目标单元格边界）
    for (idx, (_, scope, formula)) in wb.names.iter().enumerate() {
        collector.scan_formula_str(formula, *scope, 0, 0, Some(idx), bounds_out);
    }
}

/// 判断定义名称是否属于 Excel/CELLAN 内置或系统保留名称（绝对不清理）。
pub fn is_system_or_hidden_name(wb: &Workbook, name: &str, scope: Option<usize>) -> bool {
    if wb.is_name_hidden(name, scope) {
        return true;
    }
    let low = name.trim().to_ascii_lowercase();
    low.starts_with("_xlnm.")
        || low.starts_with("_xlfn.")
        || low.starts_with("_xlpm.")
        || low.starts_with("_sc_")
        || low.starts_with("solver_")
}

fn ast_contains_ref_error(node: &Node) -> bool {
    match node {
        Node::Err(ErrKind::Ref) => true,
        Node::Func(_, args) | Node::Union(args) => args.iter().any(ast_contains_ref_error),
        Node::DynRange(a, b) | Node::Intersect(a, b) | Node::Binary(_, a, b) => {
            ast_contains_ref_error(a) || ast_contains_ref_error(b)
        }
        Node::Implicit(x) | Node::Unary(_, x) | Node::Percent(x) => ast_contains_ref_error(x),
        _ => false,
    }
}

/// 在不误伤字符串字面量 `"#REF!"` 或单引号表名 `'#REF!'` 的前提下检测裸 `#REF!` 错误标记。
fn formula_contains_unquoted_ref_error(formula: &str) -> bool {
    let trimmed = formula.trim().trim_start_matches('=').trim();
    if trimmed.is_empty() {
        return false;
    }
    if let Ok(ast) = crate::formula::compile_at(trimmed, 0, 0) {
        return ast_contains_ref_error(ast.as_ref());
    }
    let bytes = trimmed.as_bytes();
    let mut i = 0usize;
    let mut in_dq = false;
    let mut in_sq = false;
    while i < bytes.len() {
        match bytes[i] {
            b'"' if !in_sq => {
                in_dq = !in_dq;
                i += 1;
            }
            b'\'' if !in_dq => {
                in_sq = !in_sq;
                i += 1;
            }
            b'#' if !in_dq && !in_sq => {
                if bytes[i..].len() >= 5 && bytes[i..i + 5].eq_ignore_ascii_case(b"#REF!") {
                    return true;
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    false
}

fn classify_defined_names(
    wb: &Workbook,
    collector: &NameRefCollector<'_>,
) -> (Vec<SlimNameItem>, Vec<SlimNameItem>, Vec<SlimNameItem>) {
    // 从全部根引用出发做 BFS，计算传递可达的定义名称集合
    let mut reachable: HashSet<usize> = collector.root_referenced.clone();
    let mut queue: std::collections::VecDeque<usize> =
        collector.root_referenced.iter().copied().collect();
    while let Some(cur) = queue.pop_front() {
        if let Some(nexts) = collector.name_edges.get(&cur) {
            for &nxt in nexts {
                if reachable.insert(nxt) {
                    queue.push_back(nxt);
                }
            }
        }
    }

    let mut broken = Vec::new();
    let mut referenced_broken = Vec::new();
    let mut unreferenced = Vec::new();

    for (idx, (name, scope, formula)) in wb.names.iter().enumerate() {
        // Excel 给切片器和日程表缓存登记的名称公式就是 `#N/A`，名称前缀随界面语言变化。
        if is_system_or_hidden_name(wb, name, *scope)
            || formula.trim().trim_start_matches('=').trim() == "#N/A"
        {
            continue;
        }
        let scope_label = match *scope {
            None => "工作簿".to_owned(),
            Some(si) => wb
                .sheets
                .get(si)
                .map(|s| s.name.clone())
                .unwrap_or_else(|| format!("已失效工作表 #{si}")),
        };
        let invalid_scope = scope.is_some_and(|si| si >= wb.sheets.len());
        let has_ref_err = formula_contains_unquoted_ref_error(formula);
        let is_referenced = reachable.contains(&idx);

        if invalid_scope || (has_ref_err && !is_referenced) {
            broken.push(SlimNameItem {
                index: idx,
                name: name.clone(),
                scope: *scope,
                scope_label,
                formula: formula.clone(),
                reason: if invalid_scope {
                    "作用域工作表已不存在".into()
                } else {
                    "引用已失效 (#REF!) 且未被引用".into()
                },
            });
        } else if has_ref_err && is_referenced {
            referenced_broken.push(SlimNameItem {
                index: idx,
                name: name.clone(),
                scope: *scope,
                scope_label,
                formula: formula.clone(),
                reason: "含 #REF! 但仍被活公式/对象引用（已保护跳过，删除将导致 #NAME?）".into(),
            });
        } else if !is_referenced {
            unreferenced.push(SlimNameItem {
                index: idx,
                name: name.clone(),
                scope: *scope,
                scope_label,
                formula: formula.clone(),
                reason: "未被任何公式/验证/条件格式/图表/透视表静态引用".into(),
            });
        }
    }

    (broken, referenced_broken, unreferenced)
}

// ============================================================================
// 4. 样式表分析与严格等价规范化映射（零 UndoStack 失真保证）
// ============================================================================

struct StyleAnalysisStats {
    total_entries: usize,
    used_entries: usize,
    unused_entries: usize,
    duplicate_groups: usize,
    duplicate_entries: usize,
    disk_xf_bloat: usize,
}

/// 收集全工作簿（含受保护工作表）全部活跃样式 ID，并构建严格等价规范号映射表。
fn compute_style_usage_and_canonical_map(wb: &Workbook) -> (Vec<bool>, Vec<u16>) {
    let n = wb.styles.len().max(1);
    let mut used = vec![false; n];
    used[0] = true;
    for sh in &wb.sheets {
        if !sh.styles.is_empty() {
            for (_, &sid) in sh.styles.iter() {
                if let Some(slot) = used.get_mut(usize::from(sid)) {
                    *slot = true;
                }
            }
        }
        for sid in sh.row_styles.span_style_ids() {
            if let Some(slot) = used.get_mut(usize::from(sid)) {
                *slot = true;
            }
        }
        for sid in sh.col_styles.span_style_ids() {
            if let Some(slot) = used.get_mut(usize::from(sid)) {
                *slot = true;
            }
        }
    }

    // 仅在 4 维属性 (CellStyle, XfTheme, FillPattern, quotePrefix) 完全等价时合并到最小 ID
    let mut canon: Vec<u16> = (0..n as u16).collect();
    let mut buckets: HashMap<u64, Vec<u16>> = HashMap::new();
    for id in 0..n as u16 {
        let key = wb.styles.equivalence_hash(id);
        let list = buckets.entry(key).or_default();
        if let Some(&first) = list
            .iter()
            .find(|&&prev| wb.styles.strictly_equivalent(prev, id))
        {
            canon[usize::from(id)] = first;
        } else {
            list.push(id);
        }
    }
    (used, canon)
}

fn analyze_styles(wb: &Workbook, disk_xf_count: Option<usize>) -> StyleAnalysisStats {
    let total_entries = wb.styles.len().max(1);
    let (used, canon) = compute_style_usage_and_canonical_map(wb);

    let used_entries = used.iter().filter(|&&u| u).count();
    let unused_entries = total_entries.saturating_sub(used_entries);

    let mut dup_by_canon: HashMap<u16, usize> = HashMap::new();
    for (id, &c) in canon.iter().enumerate() {
        if id != usize::from(c) && used[id] {
            *dup_by_canon.entry(c).or_insert(0) += 1;
        }
    }
    let duplicate_groups = dup_by_canon.len();
    let duplicate_entries: usize = dup_by_canon.values().sum();

    let live_unique_canonical: HashSet<u16> = used
        .iter()
        .enumerate()
        .filter_map(|(id, &u)| u.then_some(canon[id]))
        .collect();
    let disk_xf_bloat = disk_xf_count
        .map(|cnt| cnt.saturating_sub(live_unique_canonical.len().max(1)))
        .unwrap_or(0);

    StyleAnalysisStats {
        total_entries,
        used_entries,
        unused_entries,
        duplicate_groups,
        duplicate_entries,
        disk_xf_bloat,
    }
}

// ============================================================================
// 5. 构建瘦身事务意图（共用入口：App 后台工作线程 & Core 单元测试）
// ============================================================================

/// 根据只读诊断、用户选项与（可选的）图片压缩/去重结果构造 `WorkbookSlimIntent`。
pub fn build_slim_intent(
    wb: &Workbook,
    analysis: &SlimAnalysis,
    opts: &SlimOptions,
    media_results: &[CompressedMediaResult],
) -> WorkbookSlimIntent {
    let mut sheet_patches_map: BTreeMap<usize, SheetSlimPatch> = BTreeMap::new();
    let mut save_compaction = SaveCompactionFlags::default();

    fn ensure_patch<'a>(
        map: &'a mut BTreeMap<usize, SheetSlimPatch>,
        wb: &Workbook,
        si: usize,
    ) -> &'a mut SheetSlimPatch {
        map.entry(si).or_insert_with(|| SheetSlimPatch {
            sheet: si,
            sheet_identity: wb.sheets[si].identity,
            trim_ghost_bounds: None,
            style_remap: Vec::new(),
            picture_updates: Vec::new(),
        })
    }

    // 1. 幽灵行列与尾部残留样式清理
    if opts.clean_ghost_ranges {
        for rep in &analysis.sheet_reports {
            if !rep.has_ghost_bloat() {
                continue;
            }
            let trim = match rep.protected_bounds {
                Some((r, c)) => (Some(r), Some(c)),
                None => (None, None),
            };
            ensure_patch(&mut sheet_patches_map, wb, rep.sheet_idx).trim_ghost_bounds = Some(trim);
            save_compaction.sheets = true;
        }
    }

    // 2. 冗余样式去重与落盘紧缩
    if opts.clean_styles {
        let (used, canon) = compute_style_usage_and_canonical_map(wb);
        let remap_pairs: Vec<(u16, u16)> = canon
            .iter()
            .enumerate()
            .filter_map(|(id, &c)| (id != usize::from(c) && used[id]).then_some((id as u16, c)))
            .collect();
        if !remap_pairs.is_empty() {
            for (si, sh) in wb.sheets.iter().enumerate() {
                if sh.protection.is_some() {
                    continue;
                }
                ensure_patch(&mut sheet_patches_map, wb, si).style_remap = remap_pairs.clone();
            }
        }
        if analysis.total_redundant_styles() > 0 || !remap_pairs.is_empty() {
            save_compaction.styles = true;
        }
    }

    // 3. 冗余定义名称清理
    let remove_name_indices = analysis.removable_names(opts);
    let next_names = if !remove_name_indices.is_empty() {
        let filtered: Vec<(String, Option<usize>, String)> = wb
            .names
            .iter()
            .enumerate()
            .filter_map(|(idx, entry)| (!remove_name_indices.contains(&idx)).then(|| entry.clone()))
            .collect();
        (filtered != wb.names).then_some(filtered)
    } else {
        None
    };

    // 4. 图片压缩与内容哈希去重（仅纳入确实更小或实现去重的条目）
    let mut cell_image_updates = Vec::new();
    for res in media_results {
        if !res.was_compressed && !res.was_deduplicated {
            continue;
        }
        match &res.kind {
            MediaRefKind::Floating { sheet, pic_idx } => {
                let Some(sh) = wb.sheets.get(*sheet) else {
                    continue;
                };
                if sh.protection.is_some() || *pic_idx >= sh.pictures.len() {
                    continue;
                }
                let new_part = crate::pic_write::memory_part(&res.new_bytes, &res.new_ext);
                ensure_patch(&mut sheet_patches_map, wb, *sheet)
                    .picture_updates
                    .push(PictureSlimUpdate {
                        pic_idx: *pic_idx,
                        original_bytes: Some(Arc::clone(&res.original_bytes)),
                        new_part,
                        new_ext: res.new_ext.clone(),
                        new_data: Arc::clone(&res.new_bytes),
                        was_compressed: res.was_compressed,
                        was_deduplicated: res.was_deduplicated,
                    });
                save_compaction.media = true;
            }
            MediaRefKind::CellImage { id } => {
                let Some(orig) = wb.cell_images.get(id) else {
                    continue;
                };
                let (w, h) = match (res.new_width, res.new_height) {
                    (Some(nw), Some(nh)) if nw > 0 && nh > 0 => (nw, nh),
                    _ => (orig.width, orig.height),
                };
                cell_image_updates.push(CellImageSlimUpdate {
                    id: id.clone(),
                    new_asset: CellImage {
                        data: Arc::clone(&res.new_bytes),
                        ext: res.new_ext.clone(),
                        alt: orig.alt.clone(),
                        width: w,
                        height: h,
                    },
                    was_compressed: res.was_compressed,
                    was_deduplicated: res.was_deduplicated,
                });
                save_compaction.media = true;
            }
        }
    }

    // 5. 孤立无引用 `cell_images` 清理
    let remove_orphan_cell_images = if opts.clean_orphan_cell_images {
        if !analysis.orphan_cell_image_ids.is_empty() {
            save_compaction.media = true;
        }
        analysis.orphan_cell_image_ids.clone()
    } else {
        Vec::new()
    };

    WorkbookSlimIntent {
        expected_coord_epoch: analysis.coord_epoch,
        sheet_patches: sheet_patches_map.into_values().collect(),
        next_names,
        cell_image_updates,
        remove_orphan_cell_images,
        save_compaction,
        skipped_protected_sheets: analysis.protected_sheets.clone(),
    }
}

// ============================================================================
// 6. 统一事务预检、执行与单步可逆撤销/重放（M6 唯一入口）
// ============================================================================

/// 严格零副作用预检：任何权限、版本、身份、等价性或引用校验失败均整笔拒绝。
pub fn preflight_slim(wb: &Workbook, intent: &WorkbookSlimIntent) -> Result<(), TxError> {
    if wb.load_incomplete {
        return Err(TxError::WriteBlocked);
    }
    if wb.coord_epoch() != intent.expected_coord_epoch {
        return Err(TxError::InvalidSheet);
    }
    let mut seen_sheets = HashSet::new();
    for patch in &intent.sheet_patches {
        if !seen_sheets.insert(patch.sheet) {
            return Err(TxError::InvalidSheet);
        }
        let sh = wb.sheets.get(patch.sheet).ok_or(TxError::InvalidSheet)?;
        if sh.identity != patch.sheet_identity {
            return Err(TxError::InvalidSheet);
        }
        if sh.protection.is_some() {
            return Err(TxError::WriteBlocked);
        }
        for &(old_sid, new_sid) in &patch.style_remap {
            if usize::from(old_sid) >= wb.styles.len()
                || usize::from(new_sid) >= wb.styles.len()
                || !wb.styles.strictly_equivalent(old_sid, new_sid)
            {
                return Err(TxError::WriteBlocked);
            }
        }
        let mut seen_pics = HashSet::new();
        for pu in &patch.picture_updates {
            if pu.pic_idx >= sh.pictures.len() || !seen_pics.insert(pu.pic_idx) {
                return Err(TxError::InvalidSheet);
            }
            if pu.new_data.is_empty() || pu.new_part.is_empty() {
                return Err(TxError::WriteBlocked);
            }
        }
    }

    let protected_ci = protected_sheet_cell_image_ids(wb);
    let mut seen_ci = HashSet::new();
    for cu in &intent.cell_image_updates {
        if !seen_ci.insert(cu.id.as_str()) {
            return Err(TxError::WriteBlocked);
        }
        if !wb.cell_images.contains_key(&cu.id) || protected_ci.contains(&cu.id) {
            return Err(TxError::WriteBlocked);
        }
        if !crate::cell_images::valid_asset(&cu.id, &cu.new_asset) {
            return Err(TxError::WriteBlocked);
        }
    }

    if !intent.remove_orphan_cell_images.is_empty() {
        let has_dynamic_dispimg = crate::cell_images::has_dynamic_dispimg_formulas(wb);
        let live_ids = crate::cell_images::formula_image_ids(wb);
        for id in &intent.remove_orphan_cell_images {
            if !wb.cell_images.contains_key(id)
                || live_ids.contains(id)
                || protected_ci.contains(id)
                || (has_dynamic_dispimg && wb.cell_image_catalog.contains(id))
            {
                return Err(TxError::WriteBlocked);
            }
        }
    }

    // 防御性校验：严禁通过 `next_names` 静默删除任何系统/隐藏定义名称
    if let Some(next) = &intent.next_names {
        for (name, scope, formula) in &wb.names {
            if is_system_or_hidden_name(wb, name, *scope)
                && !next.iter().any(|(n, s, f)| n == name && s == scope && f == formula)
            {
                return Err(TxError::WriteBlocked);
            }
        }
    }

    Ok(())
}

/// 在 O(spans) 内清除 `Axis` 上 `>= trim_start` 的所有非零自定义尺寸，同时 100% 保留 `size <= 0.0` 的隐藏行列。
fn reset_axis_nonzero_tail(axis: &mut Axis, trim_start: u32) -> usize {
    let removed = count_axis_custom_nonzero_after(axis, trim_start);
    if removed == 0 {
        return 0;
    }
    let zero_after: Vec<(u32, u32)> = axis
        .spans()
        .iter()
        .filter(|s| s.size <= 0.0 && s.end >= trim_start)
        .map(|s| (s.start.max(trim_start), s.end))
        .collect();
    let count = u32::MAX.saturating_sub(trim_start);
    if count > 0 {
        axis.shift_axis_bounded(trim_start, count, true, u32::MAX);
    }
    if !zero_after.is_empty() {
        axis.hide_ranges(&zero_after);
    }
    removed
}

fn remap_axis_styles(axis_styles: &mut AxisStyles, map: &HashMap<u16, u16>) -> usize {
    if axis_styles.is_empty() || map.is_empty() {
        return 0;
    }
    let mut changed_count = 0usize;
    let mut next_spans = Vec::with_capacity(axis_styles.span_count());
    let mut any_changed = false;
    for sp in axis_styles.spans() {
        if let Some(&target) = map.get(&sp.style_id)
            && target != sp.style_id
        {
            any_changed = true;
            changed_count = changed_count.saturating_add((sp.end - sp.start) as usize + 1);
            if target != 0 {
                next_spans.push(crate::layout::StyleSpan {
                    start: sp.start,
                    end: sp.end,
                    style_id: target,
                });
            }
        } else {
            next_spans.push(*sp);
        }
    }
    if any_changed {
        *axis_styles = AxisStyles::from_spans(next_spans);
    }
    changed_count
}

/// 原子执行工作簿瘦身事务，返回统一 `TxCommit`（含 CoW `TxDelta::WorkbookSlim` 与 `SlimExecutionSummary`）。
pub fn execute_slim(
    wb: &mut Workbook,
    intent: WorkbookSlimIntent,
    label: String,
    focus: (usize, u32, u32),
) -> Result<TxCommit, TxError> {
    preflight_slim(wb, &intent)?;

    let mut summary = SlimExecutionSummary {
        skipped_protected_sheets: intent.skipped_protected_sheets.clone(),
        ..Default::default()
    };
    let mut sheet_undos: Vec<SheetSlimUndo> = Vec::new();
    let mut before_media_bytes = 0u64;
    let mut after_media_bytes = 0u64;
    let mut seen_before_pic_parts: HashSet<String> = HashSet::new();
    let mut seen_after_pic_parts: HashSet<String> = HashSet::new();
    let mut seen_after_ci_digests: HashSet<MediaDigest> = HashSet::new();

    // 1. 逐表应用幽灵清理、等价样式重映射与浮动图片替换
    for patch in intent.sheet_patches {
        let sh = &mut wb.sheets[patch.sheet];
        let mut su = SheetSlimUndo {
            sheet: patch.sheet,
            sheet_identity: sh.identity,
            styles: None,
            row_styles: None,
            col_styles: None,
            rows: None,
            cols: None,
            auto_row_heights: None,
            pictures: None,
        };
        let mut sheet_changed = false;

        // 1a. 幽灵行列与尾部残留样式清理
        if let Some((keep_r_opt, keep_c_opt)) = patch.trim_ghost_bounds {
            let before_styles = sh.styles.clone();
            let before_row_styles = sh.row_styles.clone();
            let before_col_styles = sh.col_styles.clone();
            let before_rows = sh.rows.clone();
            let before_cols = sh.cols.clone();
            let before_auto_h = sh.auto_row_heights.clone();

            let (r_trim_start, c_trim_start) = match (keep_r_opt, keep_c_opt) {
                (Some(kr), Some(kc)) => (kr.saturating_add(1), kc.saturating_add(1)),
                _ => (0, 0),
            };

            let mut removed_cells = 0usize;
            if keep_r_opt.is_none() && keep_c_opt.is_none() {
                if !sh.styles.is_empty() {
                    removed_cells = sh.clear_explicit_styles_in_rect(0, 0, MAX_ROWS - 1, MAX_COLS - 1);
                }
            } else {
                if let Some((sr, sc)) = sh.styles.max_coords() {
                    if let Some(kr) = keep_r_opt
                        && kr < MAX_ROWS - 1
                        && sr > kr
                    {
                        removed_cells +=
                            sh.clear_explicit_styles_in_rect(kr + 1, 0, sr, MAX_COLS - 1);
                    }
                    if let Some(kc) = keep_c_opt
                        && kc < MAX_COLS - 1
                        && sc > kc
                    {
                        let r_hi = keep_r_opt.unwrap_or(sr);
                        removed_cells += sh.clear_explicit_styles_in_rect(0, kc + 1, r_hi, sc);
                    }
                }
            }

            let removed_r_styles = if r_trim_start < MAX_ROWS {
                let cnt = sh.row_styles.count_in_range(r_trim_start, MAX_ROWS - 1);
                if cnt > 0 && sh.row_styles.clear_range(r_trim_start, MAX_ROWS - 1) {
                    sh.row_styles_dirty = true;
                    sh.edited = true;
                    cnt
                } else {
                    0
                }
            } else {
                0
            };

            let removed_c_styles = if c_trim_start < MAX_COLS {
                let cnt = sh.col_styles.count_in_range(c_trim_start, MAX_COLS - 1);
                if cnt > 0 && sh.col_styles.clear_range(c_trim_start, MAX_COLS - 1) {
                    sh.col_styles_dirty = true;
                    sh.edited = true;
                    cnt
                } else {
                    0
                }
            } else {
                0
            };

            let reset_r_heights = if r_trim_start < MAX_ROWS {
                reset_axis_nonzero_tail(&mut sh.rows, r_trim_start)
            } else {
                0
            };
            let reset_c_widths = if c_trim_start < MAX_COLS {
                reset_axis_nonzero_tail(&mut sh.cols, c_trim_start)
            } else {
                0
            };
            let auto_h_changed = if r_trim_start < MAX_ROWS
                && sh.auto_row_heights.intersects_range(r_trim_start, MAX_ROWS - 1)
            {
                sh.auto_row_heights.remove_range(r_trim_start, MAX_ROWS - 1);
                true
            } else {
                false
            };

            if removed_cells > 0 {
                su.styles = Some((before_styles, sh.styles.clone()));
                summary.ghost_style_cells_removed += removed_cells;
                sheet_changed = true;
            }
            if removed_r_styles > 0 {
                su.row_styles = Some((before_row_styles, sh.row_styles.clone()));
                summary.ghost_row_style_rows_removed += removed_r_styles;
                sheet_changed = true;
            }
            if removed_c_styles > 0 {
                su.col_styles = Some((before_col_styles, sh.col_styles.clone()));
                summary.ghost_col_style_cols_removed += removed_c_styles;
                sheet_changed = true;
            }
            if reset_r_heights > 0 {
                sh.layout_dirty = true;
                su.rows = Some((before_rows, sh.rows.clone()));
                summary.ghost_row_heights_reset += reset_r_heights;
                sheet_changed = true;
            }
            if reset_c_widths > 0 {
                sh.layout_dirty = true;
                su.cols = Some((before_cols, sh.cols.clone()));
                summary.ghost_col_widths_reset += reset_c_widths;
                sheet_changed = true;
            }
            if auto_h_changed {
                sh.layout_dirty = true;
                su.auto_row_heights = Some((before_auto_h, sh.auto_row_heights.clone()));
                sheet_changed = true;
            }
        }

        // 1b. 严格等价样式 ID 规范化重映射（永不改写 `wb.styles` 槽位）
        if !patch.style_remap.is_empty() {
            let map: HashMap<u16, u16> = patch.style_remap.into_iter().collect();
            let before_styles = su.styles.as_ref().map_or_else(|| sh.styles.clone(), |(b, _)| b.clone());
            let before_r_styles = su
                .row_styles
                .as_ref()
                .map_or_else(|| sh.row_styles.clone(), |(b, _)| b.clone());
            let before_c_styles = su
                .col_styles
                .as_ref()
                .map_or_else(|| sh.col_styles.clone(), |(b, _)| b.clone());

            let mut remapped_cells = 0usize;
            if !sh.styles.is_empty() {
                sh.styles.remap_ids(|sid| {
                    if let Some(&canon) = map.get(&sid)
                        && canon != sid
                    {
                        remapped_cells += 1;
                        canon
                    } else {
                        sid
                    }
                });
            }
            let remapped_r = remap_axis_styles(&mut sh.row_styles, &map);
            let remapped_c = remap_axis_styles(&mut sh.col_styles, &map);

            if remapped_cells > 0 {
                sh.styles_dirty = true;
                sh.edited = true;
                su.styles = Some((before_styles, sh.styles.clone()));
                summary.style_refs_remapped += remapped_cells;
                sheet_changed = true;
            }
            if remapped_r > 0 {
                sh.row_styles_dirty = true;
                sh.edited = true;
                su.row_styles = Some((before_r_styles, sh.row_styles.clone()));
                summary.style_refs_remapped += remapped_r;
                sheet_changed = true;
            }
            if remapped_c > 0 {
                sh.col_styles_dirty = true;
                sh.edited = true;
                su.col_styles = Some((before_c_styles, sh.col_styles.clone()));
                summary.style_refs_remapped += remapped_c;
                sheet_changed = true;
            }
        }

        // 1c. 浮动图片压缩与去重替换（水合延迟加载原字节进 `before_pics`，确保 Save → Undo → Save 无损）
        if !patch.picture_updates.is_empty() {
            let mut before_pics = sh.pictures.clone();
            let mut pic_changed = false;
            for pu in patch.picture_updates {
                let prev_part = sh.pictures[pu.pic_idx].part.clone();
                let before_len = if let Some(orig) = &pu.original_bytes {
                    // 若原图是延迟加载 (`data == None`)，将原字节水合进 `before_pics`，
                    // 避免保存清理旧媒体后再撤销时出现原包部件缺失。
                    if before_pics[pu.pic_idx].data.is_none() {
                        before_pics[pu.pic_idx].data = Some(Arc::clone(orig));
                    }
                    orig.len() as u64
                } else if let Some(existing) = sh.pictures[pu.pic_idx].data.as_ref() {
                    existing.len() as u64
                } else {
                    0
                };
                let before_key = if !prev_part.is_empty() {
                    prev_part
                } else {
                    format!("flt:{}:{}", patch.sheet, pu.pic_idx)
                };
                if seen_before_pic_parts.insert(before_key) {
                    before_media_bytes = before_media_bytes.saturating_add(before_len);
                }
                if seen_after_pic_parts.insert(pu.new_part.clone()) {
                    after_media_bytes = after_media_bytes.saturating_add(pu.new_data.len() as u64);
                }

                let pic = &mut sh.pictures[pu.pic_idx];
                pic.part = pu.new_part;
                pic.ext = pu.new_ext;
                pic.data = Some(pu.new_data);
                if pu.was_compressed {
                    summary.images_compressed += 1;
                }
                if pu.was_deduplicated {
                    summary.images_deduplicated += 1;
                }
                pic_changed = true;
            }
            if pic_changed {
                sh.pictures_dirty = true;
                su.pictures = Some((before_pics, sh.pictures.clone()));
                sheet_changed = true;
            }
        }

        if sheet_changed {
            sh.bump_display_style_revision();
            sheet_undos.push(su);
        }
    }

    // 2. 定义名称清理
    let names_undo = if let Some(next_names) = intent.next_names
        && next_names != wb.names
    {
        let before = std::mem::replace(&mut wb.names, next_names);
        summary.names_removed = before.len().saturating_sub(wb.names.len());
        wb.names_dirty = true;
        Some((before, wb.names.clone()))
    } else {
        None
    };

    // 3. 内嵌单元格图片压缩/去重与孤立资产清理
    let mut cell_image_undos: Vec<(String, Option<CellImage>, Option<CellImage>)> = Vec::new();
    let mut catalog_changes: Vec<(String, bool, bool)> = Vec::new();
    let mut retired_changes: Vec<(String, bool, bool)> = Vec::new();
    let before_ci_dirty = wb.cell_images_dirty;

    for cu in intent.cell_image_updates {
        if let Some(before) = wb.cell_images.get(&cu.id).cloned() {
            if before != cu.new_asset || cu.was_deduplicated {
                before_media_bytes = before_media_bytes.saturating_add(before.data.len() as u64);
                let after_digest = MediaDigest::of_arc(&cu.new_asset.data);
                if seen_after_ci_digests.insert(after_digest) {
                    after_media_bytes =
                        after_media_bytes.saturating_add(cu.new_asset.data.len() as u64);
                }
                wb.cell_images.insert(cu.id.clone(), cu.new_asset.clone());
                wb.cell_images_dirty = true;
                if cu.was_compressed {
                    summary.images_compressed += 1;
                }
                if cu.was_deduplicated {
                    summary.images_deduplicated += 1;
                }
                cell_image_undos.push((cu.id, Some(before), Some(cu.new_asset)));
            }
        }
    }

    for id in intent.remove_orphan_cell_images {
        if let Some(before) = wb.cell_images.remove(&id) {
            before_media_bytes = before_media_bytes.saturating_add(before.data.len() as u64);
            let before_cat = wb.cell_image_catalog.remove(&id);
            if before_cat {
                catalog_changes.push((id.clone(), true, false));
            }
            let before_ret = wb.retired_cell_images.contains(&id);
            if wb.retired_cell_images.insert(id.clone()) {
                retired_changes.push((id.clone(), before_ret, true));
            }
            wb.cell_images_dirty = true;
            summary.orphan_cell_images_removed += 1;
            cell_image_undos.push((id, Some(before), None));
        }
    }

    // 4. 落盘紧缩标记（样式表紧缩、孤立媒体清理、工作表重流化）
    let before_compaction = wb.save_compaction;
    let mut next_compaction = wb.save_compaction;
    next_compaction.merge(intent.save_compaction);
    if next_compaction.styles {
        summary.styles_compacted_on_save = true;
    }
    wb.save_compaction = next_compaction;

    summary.media_bytes_before = before_media_bytes;
    summary.media_bytes_after = after_media_bytes;
    summary.estimated_xml_bytes_freed = (summary.ghost_style_cells_removed as u64)
        .saturating_mul(14)
        + ((summary.ghost_row_style_rows_removed
            + summary.ghost_col_style_cols_removed
            + summary.ghost_row_heights_reset
            + summary.ghost_col_widths_reset) as u64)
            .saturating_mul(18)
        + (summary.names_removed as u64).saturating_mul(64)
        + (summary.style_refs_remapped as u64).saturating_mul(12);

    let undo_delta = WorkbookSlimUndo {
        sheets: sheet_undos,
        names: names_undo,
        cell_images: cell_image_undos,
        catalog_changes,
        retired_changes,
        save_compaction: (before_compaction, wb.save_compaction),
        cell_images_dirty: (before_ci_dirty, wb.cell_images_dirty),
        summary,
    };

    let touched_sheets: Vec<usize> = undo_delta.sheets.iter().map(|s| s.sheet).collect();
    if undo_delta.is_empty() {
        return Ok(TxCommit {
            label,
            focus,
            delta: TxDelta::WorkbookSlim(Box::new(undo_delta)),
            changes: TxChangeSet::default(),
            collab_sync: TxCollabSync::default(),
            effects: TxEffects::default(),
            delivery: crate::tx::TxDeliveryState::LocalCommitted,
            by_site: 0,
        });
    }

    let names_changed = undo_delta.names.is_some();
    let effects = TxEffects {
        recalc: if names_changed {
            RecalcScope::Full
        } else {
            RecalcScope::None
        },
        invalidate_deps: names_changed,
        invalidate_render_caches: true,
        structural: names_changed,
        touched_sheets,
        new_focus: Some(focus),
        ..TxEffects::default()
    };
    wb.dirty = true;

    Ok(TxCommit {
        label,
        focus,
        delta: TxDelta::WorkbookSlim(Box::new(undo_delta)),
        changes: TxChangeSet::default(),
        collab_sync: TxCollabSync::default(),
        effects,
        delivery: crate::tx::TxDeliveryState::LocalCommitted,
        by_site: 0,
    })
}

/// `replay_slim` 的返回摘要（供 `undo.rs` 构造 `Applied` 与重算/缓存失效标记）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlimReplayOutcome {
    pub names_changed: bool,
    pub media_changed: bool,
    pub style_only: bool,
}

/// 单步撤销或重做工作簿瘦身事务；返回 `Some(SlimReplayOutcome)`。
pub fn replay_slim(
    undo: &WorkbookSlimUndo,
    wb: &mut Workbook,
    redo: bool,
) -> Option<SlimReplayOutcome> {
    // 校验所有涉及工作表的稳定身份仍匹配
    for su in &undo.sheets {
        let sh = wb.sheets.get(su.sheet)?;
        if sh.identity != su.sheet_identity || sh.protection.is_some() {
            return None;
        }
    }
    if let Some((before, after)) = &undo.names {
        let expected = if redo { before } else { after };
        if wb.names != *expected {
            return None;
        }
    }

    let mut any_media_restored = false;
    for su in &undo.sheets {
        let sh = &mut wb.sheets[su.sheet];
        if let Some((b, a)) = &su.styles {
            sh.styles = if redo { a.clone() } else { b.clone() };
            sh.styles_dirty = true;
            sh.edited = true;
        }
        if let Some((b, a)) = &su.row_styles {
            sh.row_styles = if redo { a.clone() } else { b.clone() };
            sh.row_styles_dirty = true;
            sh.edited = true;
        }
        if let Some((b, a)) = &su.col_styles {
            sh.col_styles = if redo { a.clone() } else { b.clone() };
            sh.col_styles_dirty = true;
            sh.edited = true;
        }
        if let Some((b, a)) = &su.rows {
            sh.rows = if redo { a.clone() } else { b.clone() };
            sh.layout_dirty = true;
        }
        if let Some((b, a)) = &su.cols {
            sh.cols = if redo { a.clone() } else { b.clone() };
            sh.layout_dirty = true;
        }
        if let Some((b, a)) = &su.auto_row_heights {
            sh.auto_row_heights = if redo { a.clone() } else { b.clone() };
            sh.layout_dirty = true;
        }
        if let Some((b, a)) = &su.pictures {
            sh.pictures = if redo { a.clone() } else { b.clone() };
            sh.pictures_dirty = true;
            any_media_restored = true;
        }
        sh.bump_display_style_revision();
    }

    let mut names_changed = false;
    if let Some((before, after)) = &undo.names {
        wb.names = if redo { after.clone() } else { before.clone() };
        wb.names_dirty = true;
        names_changed = true;
    }

    if !undo.cell_images.is_empty() {
        for (id, before, after) in &undo.cell_images {
            let target = if redo { after } else { before };
            match target {
                Some(asset) => {
                    wb.cell_images.insert(id.clone(), asset.clone());
                }
                None => {
                    wb.cell_images.remove(id);
                }
            }
        }
        any_media_restored = true;
    }
    for (id, before, after) in &undo.catalog_changes {
        if if redo { *after } else { *before } {
            wb.cell_image_catalog.insert(id.clone());
        } else {
            wb.cell_image_catalog.remove(id);
        }
    }
    for (id, before, after) in &undo.retired_changes {
        if if redo { *after } else { *before } {
            wb.retired_cell_images.insert(id.clone());
        } else {
            wb.retired_cell_images.remove(id);
        }
    }

    wb.save_compaction = if redo {
        undo.save_compaction.1
    } else {
        undo.save_compaction.0
    };
    if any_media_restored {
        // 撤销或重做媒体变更后均确保保存路径重建 cell_images 并清理不再引用的旧媒体
        wb.save_compaction.media = true;
        if !undo.cell_images.is_empty() {
            wb.cell_images_dirty = true;
        }
    } else {
        wb.cell_images_dirty = if redo {
            undo.cell_images_dirty.1
        } else {
            undo.cell_images_dirty.0
        };
    }
    wb.dirty = true;

    Some(SlimReplayOutcome {
        names_changed,
        media_changed: any_media_restored,
        style_only: !names_changed && !any_media_restored,
    })
}

/// 估算 `WorkbookSlimUndo` 的去重堆内存占用（接入 `UndoStack` 256 MiB 预算管理）。
pub fn slim_undo_payload_bytes(undo: &WorkbookSlimUndo) -> usize {
    let mut bytes = std::mem::size_of::<WorkbookSlimUndo>();
    let mut seen_arcs: HashSet<usize> = HashSet::new();
    let mut count_arc = |arc: &Arc<Vec<u8>>| -> usize {
        let ptr = Arc::as_ptr(arc) as usize;
        if seen_arcs.insert(ptr) {
            arc.len()
        } else {
            0
        }
    };

    let mut layout = crate::layout::LayoutBytes::default();
    for su in &undo.sheets {
        bytes += std::mem::size_of::<SheetSlimUndo>();
        for (b, a) in su.rows.iter().chain(&su.cols) {
            bytes += layout.axis(b) + layout.axis(a);
        }
        if let Some((b, a)) = &su.auto_row_heights {
            bytes += layout.indices(b) + layout.indices(a);
        }
        if let Some((b, a)) = &su.styles {
            bytes += b.payload_bytes() + a.payload_bytes();
        }
        if let Some((b, a)) = &su.row_styles {
            bytes += b.heap_bytes() + a.heap_bytes();
        }
        if let Some((b, a)) = &su.col_styles {
            bytes += b.heap_bytes() + a.heap_bytes();
        }
        if let Some((b, a)) = &su.pictures {
            for p in b.iter().chain(a.iter()) {
                bytes += std::mem::size_of::<Picture>() + p.part.len() + p.name.len();
                if let Some(d) = p.data.as_ref() {
                    bytes += count_arc(d);
                }
            }
        }
    }
    if let Some((b, a)) = &undo.names {
        for (n, _, f) in b.iter().chain(a.iter()) {
            bytes += n.len() + f.len() + 48;
        }
    }
    for (id, b, a) in &undo.cell_images {
        bytes += id.len() + 64;
        if let Some(ci) = b {
            bytes += count_arc(&ci.data) + ci.alt.len();
        }
        if let Some(ci) = a {
            bytes += count_arc(&ci.data) + ci.alt.len();
        }
    }
    bytes
}

// ============================================================================
// 7. 核心单元测试（安全边界、样式撤销不变式、定义名称、.xlsx 真实瘦身往返）
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Cell, Value};
    use crate::style::CellStyle;
    use crate::tx::{TxIntent, WorkbookTx};
    use crate::undo::UndoStack;

    #[test]
    fn slim_keeps_transitive_children_of_every_surviving_name() {
        use crate::{formula::recalc_all_force, xlsx};
        let dir=tempfile::tempdir().unwrap();
        for rule in ["default","checked","hidden","live","cycle"] {
            let mut wb=Workbook::new_blank();
            let scope = (rule=="checked").then_some(0);
            let broken = !matches!(rule, "checked" | "cycle");
            wb.names.push(("RateBase".into(),scope, if broken {"IFERROR(#REF!,10)"} else {"10"}.into()));
            wb.names.push(("MiddleRate".into(),scope,"RateBase".into()));
            wb.names.push(("BudgetRate".into(),scope,"MiddleRate*2".into()));
            wb.names.push(("UnusedEntry".into(),None,"#REF!".into()));
            if rule=="hidden" { wb.hidden_names.insert(("budgetrate".into(),scope)); }
            if rule=="cycle" {
                wb.names.push(("PairA".into(),None,"PairB".into()));
                wb.names.push(("PairB".into(),None,"PairA".into()));
            }
            let expression = Cell{formula:Some("=BudgetRate".into()), value:Value::Empty};
            if rule=="live" { wb.sheets[0].set(0,0,expression.clone()); }
            let mut opts=SlimOptions{
                clean_unreferenced_names:rule!="default",
                ..Default::default()
            };
            if matches!(rule,"checked"|"cycle") { opts.excluded_unreferenced_names.insert(2); }
            if rule=="cycle" { opts.excluded_unreferenced_names.insert(4); }
            let scan=analyze_workbook(&wb,None);
            let intent=build_slim_intent(&wb,&scan,&opts,&[]);
            let names=intent.next_names.as_ref().unwrap();
            assert_eq!(names.len(),if rule=="cycle" {5} else {3},"{rule} {names:?}");
            assert!(!names.iter().any(|n|n.0=="UnusedEntry"));
            WorkbookTx::execute_with_label(&mut wb,TxIntent::WorkbookSlim(Box::new(intent)),None,(0,0,0)).unwrap();
            let p=dir.path().join(format!("{rule}.xlsx"));
            xlsx::save_atomic(&p,&wb).unwrap();
            let mut live=xlsx::load(&p).unwrap();
            live.sheets[0].set(0,0,expression);
            recalc_all_force(&mut live);
            assert_eq!(live.sheet(0).value(0,0),Value::Number(20.),"{rule}");
        }
    }

    #[test]
    fn slim_keeps_image_ids_reached_through_local_and_global_names() {
        use crate::{formula::recalc_all_force, xlsx};
        let dir=tempfile::tempdir().unwrap();
        for scope in [None,Some(0)] {
            let mut wb=Workbook::new_blank();
            for id in ["ID_A","ID_UNUSED"] {
                wb.cell_images.insert(id.into(), CellImage {
                    data: std::sync::Arc::new(sample_png_bytes(4,3)),
                    ext:"png".into(),alt:id.to_owned(),width:4,height:3,
                });
                wb.cell_image_catalog.insert(id.into());
            }
            wb.names.push(("Seal".into(),scope,r#"_xlfn.DISPIMG("ID_A",1)"#.into()));
            wb.sheets[0].set(0,0,Cell{value:Value::Empty,formula:Some("=Seal".into())});
            recalc_all_force(&mut wb);
            let p=dir.path().join(format!("picture-{}.xlsx",scope.is_some()));
            xlsx::save_atomic(&p,&wb).unwrap();
            let mut wb=xlsx::load(&p).unwrap();
            recalc_all_force(&mut wb);
            let old=wb.sheet(0).value(0,0);
            assert_eq!(old,Value::text("ID_A"));
            let scan=analyze_workbook(&wb,None);
            let opts=SlimOptions{clean_orphan_cell_images:true,compress_images:false,dedup_media:false,..Default::default()};
            let mut intent=build_slim_intent(&wb,&scan,&opts,&[]);
            assert_eq!(intent.remove_orphan_cell_images,vec![String::from("ID_UNUSED")]);
            intent.remove_orphan_cell_images.push("ID_A".into());
            assert!(preflight_slim(&wb,&intent).is_err());
            intent.remove_orphan_cell_images.pop();
            WorkbookTx::execute_with_label(&mut wb,TxIntent::WorkbookSlim(Box::new(intent)),None,(0,0,0)).unwrap();
            let q=dir.path().join(format!("clean-{}.xlsx",scope.is_some()));
            xlsx::save_atomic(&q,&wb).unwrap();
            let mut out=xlsx::load(&q).unwrap();
            recalc_all_force(&mut out);
            assert!(out.cell_images.contains_key("ID_A"));
            assert!(!out.cell_images.contains_key("ID_UNUSED"));
            assert_eq!(out.sheet(0).value(0,0),old);
        }
    }

    fn sample_png_bytes(width: u32, height: u32) -> Vec<u8> {
        // 生成合法的未压缩 zlib RGB PNG（供核心无 `image` crate 测试使用）
        use std::io::Write;
        let mut raw = Vec::with_capacity((width as usize * 3 + 1) * height as usize);
        for y in 0..height {
            raw.push(0); // filter = None
            for x in 0..width {
                raw.push(((x * 7 + y * 3) & 0xFF) as u8);
                raw.push(((x * 13 + y * 17) & 0xFF) as u8);
                raw.push(((x * 29 + y * 5) & 0xFF) as u8);
            }
        }
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        enc.write_all(&raw).unwrap();
        let idat = enc.finish().unwrap();

        fn push_chunk(out: &mut Vec<u8>, tag: &[u8; 4], data: &[u8]) {
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            out.extend_from_slice(tag);
            out.extend_from_slice(data);
            let mut crc = flate2::Crc::new();
            crc.update(tag);
            crc.update(data);
            out.extend_from_slice(&crc.sum().to_be_bytes());
        }

        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);

        let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
        push_chunk(&mut out, b"IHDR", &ihdr);
        push_chunk(&mut out, b"IDAT", &idat);
        push_chunk(&mut out, b"IEND", &[]);
        out
    }

    #[test]
    fn ghost_cleanup_preserves_content_objects_template_borders_and_user_hidden_rows() {
        let mut wb = Workbook::new_blank();
        let invisible_font = wb.styles.intern(CellStyle {
            bold: true,
            size: 12.0,
            ..CellStyle::default_dark()
        });
        let mut bordered_style = CellStyle::default_dark();
        bordered_style.set_all_borders(1, [0, 0, 0]);
        let bordered = wb.styles.intern(bordered_style);

        {
            let sh = wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::text("品名"), formula: None });
            sh.set(4, 2, Cell { value: Value::Number(100.0), formula: None });
            // 紧邻数据下方 10 行（第 5..=14 行）为有意保留的发票边框模板
            sh.set_style_rect(5, 0, 14, 2, bordered);
            // 远端 5000..=5200 行为幽灵空样式格与多余行高/列宽
            sh.set_style_rect(5000, 0, 5200, 3, invisible_font);
            sh.rows.set(5100, 42.0);
            sh.cols.set(50, 180.0);
            // 仪表盘常见：手动隐藏第 200..=300 行（绝对不能取消隐藏）
            sh.hidden_rows_user.insert_range(200, 300);
            sh.rows.hide_ranges(&[(200, 300)]);
        }

        let analysis = analyze_workbook(&wb, None);
        let rep = &analysis.sheet_reports[0];
        assert_eq!(rep.content_bounds, Some((4, 2)));
        // 模板 10 行被完整保护到第 14 行
        assert_eq!(rep.protected_bounds, Some((14, 2)));
        assert_eq!(rep.preserved_template_rows, 10);
        assert!(rep.ghost_style_cells > 0);
        assert_eq!(rep.ghost_row_heights, 1);
        assert_eq!(rep.ghost_col_widths, 1);

        let opts = SlimOptions {
            clean_ghost_ranges: true,
            clean_broken_names: false,
            clean_unreferenced_names: false,
            clean_styles: false,
            compress_images: false,
            dedup_media: false,
            clean_orphan_cell_images: false,
            ..Default::default()
        };
        let intent = build_slim_intent(&wb, &analysis, &opts, &[]);
        let commit = WorkbookTx::execute_with_label(
            &mut wb,
            TxIntent::WorkbookSlim(Box::new(intent)),
            Some("工作簿瘦身".into()),
            (0, 0, 0),
        )
        .unwrap();
        assert!(!commit.is_noop());

        // 模板边框仍在
        assert_eq!(wb.sheets[0].style_of(14, 2), bordered);
        // 幽灵空样式与多余行高/列宽已清除
        assert_eq!(wb.sheets[0].explicit_style_of(5100, 0), None);
        assert_eq!(wb.sheets[0].rows.custom_size_at(5100), None);
        assert_eq!(wb.sheets[0].cols.custom_size_at(50), None);
        // 手动隐藏视口行完好无损
        assert!(wb.sheets[0].hidden_rows_user.contains(&250));
        assert_eq!(wb.sheets[0].rows.size(250), 0.0);

        // 单步撤销恢复原状
        let mut undo = UndoStack::new();
        undo.push_tx(commit);
        assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert_eq!(wb.sheets[0].explicit_style_of(5100, 0), Some(invisible_font));
        assert_eq!(wb.sheets[0].rows.custom_size_at(5100), Some(42.0));
        assert_eq!(wb.sheets[0].cols.custom_size_at(50), Some(180.0));
    }

    #[test]
    fn defined_names_classifier_respects_system_transitive_and_indirect() {
        let mut wb = Workbook::new_blank();
        wb.names.push(("_xlnm.Print_Area".into(), Some(0), "Sheet1!$A$1:$B$5".into()));
        wb.names.push(("solver_opt".into(), Some(0), "#REF!".into()));
        wb.names.push(("BrokenRef".into(), None, "Sheet1!#REF!".into()));
        wb.names.push(("LiveLeaf".into(), None, "Sheet1!$A$1".into()));
        wb.names.push(("LiveParent".into(), None, "=LiveLeaf*2".into()));
        wb.names.push(("UnusedName".into(), None, "Sheet1!$C$1".into()));
        wb.sheet_mut(0).set(
            0,
            1,
            Cell {
                value: Value::Empty,
                formula: Some("=LiveParent+INDIRECT(\"A1\")".into()),
            },
        );

        let analysis = analyze_workbook(&wb, None);
        assert!(analysis.has_indirect_formulas);
        assert_eq!(analysis.broken_names.len(), 1);
        assert_eq!(analysis.broken_names[0].name, "BrokenRef");
        assert_eq!(analysis.unreferenced_names.len(), 1);
        assert_eq!(analysis.unreferenced_names[0].name, "UnusedName");
    }

    #[test]
    fn style_compaction_preserves_prior_undo_stack_style_ids_and_shrinks_saved_xlsx() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bloated_styles.xlsx");

        let mut wb = Workbook::new_blank();
        let mut undo = UndoStack::new();

        // 制造 120 个历史无用样式 + 重复使用后的当前样式
        let mut last_used = 0u16;
        for i in 0..120u8 {
            let st = wb.styles.intern(CellStyle {
                fill: Some([i, 100, 200]),
                ..CellStyle::default_dark()
            });
            last_used = st;
        }
        // 通过标准事务写入一格带样式，入撤销栈
        let c1 = WorkbookTx::execute_with_label(
            &mut wb,
            TxIntent::from_cell_batch(
                0,
                vec![crate::tx::CellWrite::cell_and_style(
                    0,
                    0,
                    Cell { value: Value::Number(42.0), formula: None },
                    last_used,
                )],
            ),
            Some("设样".into()),
            (0, 0, 0),
        )
        .unwrap();
        undo.push_tx(c1);

        // 在远离真实数据区的位置写入 40 个不同填充样式的尾部幽灵空格（不与第 0 行连续，避免命中 64 行连续模板保护）
        for i in 0..40u32 {
            let st = wb.styles.intern(CellStyle {
                fill: Some([200, i as u8, 50]),
                ..CellStyle::default_dark()
            });
            wb.sheet_mut(0).set_style(200 + i, 0, st);
        }
        crate::xlsx::save_atomic(&path, &wb).unwrap();
        let mut loaded = crate::xlsx::load(&path).unwrap();
        let before_xfs = scan_media_metadata(&loaded).disk_xf_count.unwrap_or(0);
        assert!(before_xfs >= 40, "expected >=40 xfs before slim, got {before_xfs}");

        // 在已加载工作簿上先做一次带自定义样式的常规写入入撤销栈，用于证明瘦身不破坏先前历史样式号
        let mut loaded_undo = UndoStack::new();
        let hist_style = loaded.styles.intern(CellStyle {
            fill: Some([10, 20, 30]),
            ..CellStyle::default_dark()
        });
        let prior_commit = WorkbookTx::execute_with_label(
            &mut loaded,
            TxIntent::from_cell_batch(
                0,
                vec![crate::tx::CellWrite::cell_and_style(
                    0,
                    1,
                    Cell { value: Value::Number(99.0), formula: None },
                    hist_style,
                )],
            ),
            Some("历史样式写入".into()),
            (0, 0, 1),
        )
        .unwrap();
        loaded_undo.push_tx(prior_commit);
        // 再写回默认样式使 hist_style 成为仅存在于撤销栈的“历史未用样式”
        let clear_prior = WorkbookTx::execute_with_label(
            &mut loaded,
            TxIntent::from_cell_batch(
                0,
                vec![crate::tx::CellWrite::cell_and_style(
                    0,
                    1,
                    Cell { value: Value::Empty, formula: None },
                    0,
                )],
            ),
            Some("清空历史样式格".into()),
            (0, 0, 1),
        )
        .unwrap();
        loaded_undo.push_tx(clear_prior);
        let styles_len_before_slim = loaded.styles.len();

        // 在已加载工作簿上清空尾部幽灵样式并瘦身（带样式紧缩）
        let analysis = analyze_workbook_with_disk(&loaded);
        assert!(
            analysis.total_ghost_style_cells >= 40,
            "expected >=40 ghost style cells, got {}",
            analysis.total_ghost_style_cells
        );
        let opts = SlimOptions {
            clean_ghost_ranges: true,
            clean_styles: true,
            compress_images: false,
            dedup_media: false,
            clean_orphan_cell_images: false,
            clean_broken_names: false,
            clean_unreferenced_names: false,
            ..Default::default()
        };
        let intent = build_slim_intent(&loaded, &analysis, &opts, &[]);
        let slim_commit = WorkbookTx::execute_with_label(
            &mut loaded,
            TxIntent::WorkbookSlim(Box::new(intent)),
            Some("工作簿瘦身".into()),
            (0, 0, 0),
        )
        .unwrap();

        // 铁律：内存 styles 长度永不缩小，先前撤销栈中记录的 hist_style 样式号依然准确解析
        assert_eq!(loaded.styles.len(), styles_len_before_slim);
        assert_eq!(loaded.styles.get(hist_style).fill, Some([10, 20, 30]));
        assert_eq!(wb.styles.get(last_used).fill, Some([119, 100, 200]));
        loaded_undo.push_tx(slim_commit);

        // 路径 A（真实应用保存 `adopt_document`）：Slim (compact styles) -> Save -> Undo -> Save -> Reload
        let slim_receipt = crate::xlsx::save_atomic_with_receipt(&path, &loaded).unwrap();
        slim_receipt.adopt_document(&mut loaded, &path, true);
        assert!(loaded.save_compaction.is_empty());
        let after_xfs = scan_media_metadata(&crate::xlsx::load(&path).unwrap())
            .disk_xf_count
            .unwrap_or(999);
        assert!(
            after_xfs < before_xfs && after_xfs <= 4,
            "expected compacted xl/styles.xml XFs (< {before_xfs}, <= 4), got {after_xfs}"
        );

        // 连续撤销瘦身与清空操作后，历史样式格的 RGB 底色必须 100% 完整还原
        assert!(loaded_undo.undo_workbook(&mut loaded, |_, _, _, _| true).is_some());
        assert!(loaded_undo.undo_workbook(&mut loaded, |_, _, _, _| true).is_some());
        let restored_sid = loaded.sheets[0].style_of(0, 1);
        assert_eq!(restored_sid, hist_style);
        assert_eq!(loaded.styles.get(restored_sid).fill, Some([10, 20, 30]));

        let undo_receipt = crate::xlsx::save_atomic_with_receipt(&path, &loaded).unwrap();
        undo_receipt.adopt_document(&mut loaded, &path, true);
        let reloaded_after_undo = crate::xlsx::load(&path).unwrap();
        assert_eq!(
            reloaded_after_undo
                .styles
                .get(reloaded_after_undo.sheets[0].style_of(0, 1))
                .fill,
            Some([10, 20, 30]),
            "pre-slim history style must roundtrip after Slim->Save->Undo->Save (adopted)"
        );
        assert_eq!(
            reloaded_after_undo
                .styles
                .get(reloaded_after_undo.sheets[0].style_of(200, 0))
                .fill,
            Some([200, 0, 50])
        );
        assert_eq!(
            reloaded_after_undo
                .styles
                .get(reloaded_after_undo.sheets[0].style_of(239, 0))
                .fill,
            Some([200, 39, 50])
        );

        // 路径 B（未 adopt_document / 磁盘 styles.xml 已紧缩但内存中 source_cells 仍持旧 style_map）：
        // Redo -> save_atomic(不 adopt) -> Undo -> save_atomic -> Reload 同样必须零样式串号！
        assert!(loaded_undo.redo_workbook(&mut loaded, |_, _, _, _| true).is_some());
        assert!(loaded_undo.redo_workbook(&mut loaded, |_, _, _, _| true).is_some());
        crate::xlsx::save_atomic(&path, &loaded).unwrap();
        assert!(loaded_undo.undo_workbook(&mut loaded, |_, _, _, _| true).is_some());
        assert!(loaded_undo.undo_workbook(&mut loaded, |_, _, _, _| true).is_some());
        crate::xlsx::save_atomic(&path, &loaded).unwrap();
        let reloaded_b = crate::xlsx::load(&path).unwrap();
        assert_eq!(
            reloaded_b.styles.get(reloaded_b.sheets[0].style_of(0, 1)).fill,
            Some([10, 20, 30])
        );
        assert_eq!(
            reloaded_b.styles.get(reloaded_b.sheets[0].style_of(200, 0)).fill,
            Some([200, 0, 50])
        );
        assert_eq!(
            reloaded_b.styles.get(reloaded_b.sheets[0].style_of(239, 0)).fill,
            Some([200, 39, 50])
        );
    }

    #[test]
    fn media_compression_dedup_and_orphan_prune_shrinks_xlsx_and_roundtrips_undo_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("media_slim.xlsx");

        let big_png = sample_png_bytes(160, 160);
        let small_png = sample_png_bytes(24, 24);
        assert!(small_png.len() * 4 < big_png.len());

        let mut wb = Workbook::new_blank();
        // 两张内容完全相同的浮动图片 + 两张内容相同的内嵌图片 + 一张孤立未引用内嵌图片
        let part_a = "xl/media/image1.png".to_string();
        let part_b = "xl/media/image2.png".to_string();
        wb.sheet_mut(0).pictures.push(Picture {
            rect: (0, 0, 3, 3),
            part: part_a,
            data: Some(Arc::new(big_png.clone())),
            ext: "png".into(),
            name: "图1".into(),
            ..Picture::default()
        });
        // 为制造两个不同磁盘部件，往第二张末尾附加 PNG 无关尾字节? 不，直接用不同内容或同内容均可测
        let mut big_png_2 = big_png.clone();
        big_png_2.extend_from_slice(b"PADDING_BYTES_FOR_DISTINCT_PART");
        wb.sheet_mut(0).pictures.push(Picture {
            rect: (4, 0, 7, 3),
            part: part_b,
            data: Some(Arc::new(big_png_2.clone())),
            ext: "png".into(),
            name: "图2".into(),
            ..Picture::default()
        });
        wb.sheet_mut(0).pictures_dirty = true;

        wb.cell_images.insert(
            "ID_LIVE_1".into(),
            CellImage {
                data: Arc::new(big_png.clone()),
                ext: "png".into(),
                alt: "活图1".into(),
                width: 160,
                height: 160,
            },
        );
        wb.cell_image_catalog.insert("ID_LIVE_1".into());
        wb.cell_images.insert(
            "ID_ORPHAN".into(),
            CellImage {
                data: Arc::new(big_png_2.clone()),
                ext: "png".into(),
                alt: "孤立图".into(),
                width: 160,
                height: 160,
            },
        );
        wb.cell_image_catalog.insert("ID_ORPHAN".into());
        wb.sheet_mut(0).set(
            0,
            5,
            Cell {
                value: Value::Empty,
                formula: Some("=DISPIMG(\"ID_LIVE_1\",1)".into()),
            },
        );

        crate::xlsx::save_atomic(&path, &wb).unwrap();
        let before_disk_size = std::fs::metadata(&path).unwrap().len();

        let mut loaded = crate::xlsx::load(&path).unwrap();
        // 验证浮动图以延迟加载方式读入
        assert!(loaded.sheets[0].pictures.iter().all(|p| p.data.is_none()));

        let analysis = analyze_workbook_with_disk(&loaded);
        assert_eq!(analysis.lazy_image_count, 2);
        assert_eq!(analysis.orphan_cell_image_ids, vec!["ID_ORPHAN".to_string()]);

        // 模拟后台图片压缩结果（两张浮动图和一张内嵌图均压缩到同一份 small_png 并去重）
        let shared_small = Arc::new(small_png.clone());
        let media_results = vec![
            CompressedMediaResult {
                kind: MediaRefKind::Floating { sheet: 0, pic_idx: 0 },
                original_bytes: Arc::new(big_png.clone()),
                new_bytes: Arc::clone(&shared_small),
                new_ext: "png".into(),
                new_width: Some(24),
                new_height: Some(24),
                was_compressed: true,
                was_deduplicated: false,
            },
            CompressedMediaResult {
                kind: MediaRefKind::Floating { sheet: 0, pic_idx: 1 },
                original_bytes: Arc::new(big_png_2.clone()),
                new_bytes: Arc::clone(&shared_small),
                new_ext: "png".into(),
                new_width: Some(24),
                new_height: Some(24),
                was_compressed: true,
                was_deduplicated: true,
            },
            CompressedMediaResult {
                kind: MediaRefKind::CellImage { id: "ID_LIVE_1".into() },
                original_bytes: Arc::new(big_png.clone()),
                new_bytes: Arc::clone(&shared_small),
                new_ext: "png".into(),
                new_width: Some(24),
                new_height: Some(24),
                was_compressed: true,
                was_deduplicated: false,
            },
        ];

        let opts = SlimOptions {
            clean_ghost_ranges: false,
            clean_broken_names: false,
            clean_unreferenced_names: false,
            clean_styles: false,
            compress_images: true,
            dedup_media: true,
            clean_orphan_cell_images: true,
            ..Default::default()
        };
        let intent = build_slim_intent(&loaded, &analysis, &opts, &media_results);
        let commit = WorkbookTx::execute_with_label(
            &mut loaded,
            TxIntent::WorkbookSlim(Box::new(intent)),
            Some("工作簿瘦身".into()),
            (0, 0, 0),
        )
        .unwrap();
        let mut undo = UndoStack::new();
        undo.push_tx(commit);

        crate::xlsx::save_atomic(&path, &loaded).unwrap();
        let after_disk_size = std::fs::metadata(&path).unwrap().len();
        assert!(
            after_disk_size * 2 < before_disk_size,
            "expected >50% xlsx size drop: before={before_disk_size}, after={after_disk_size}"
        );

        // 重开校验：孤立图消失，内嵌图与浮动图均为压缩后的小图
        let reopened = crate::xlsx::load(&path).unwrap();
        assert!(!reopened.cell_images.contains_key("ID_ORPHAN"));
        assert_eq!(reopened.cell_images["ID_LIVE_1"].data.as_ref(), &small_png);
        assert_eq!(
            reopened.read_picture_bytes(&reopened.sheets[0].pictures[0]).unwrap(),
            small_png
        );

        // 关键往返校验：Slim → Save → Undo → 再 Save 必须成功并无损恢复原始未压缩图片
        assert!(undo.undo_workbook(&mut loaded, |_, _, _, _| true).is_some());
        crate::xlsx::save_atomic(&path, &loaded).unwrap();
        let restored = crate::xlsx::load(&path).unwrap();
        assert!(restored.cell_images.contains_key("ID_ORPHAN"));
        assert_eq!(restored.cell_images["ID_LIVE_1"].data.as_ref(), &big_png);
        assert_eq!(
            restored.read_picture_bytes(&restored.sheets[0].pictures[0]).unwrap(),
            big_png
        );
    }

    #[test]
    fn protected_sheet_is_skipped_and_direct_patch_rejected() {
        let mut wb = Workbook::new_blank();
        let st = wb.styles.intern(CellStyle {
            bold: true,
            ..CellStyle::default_dark()
        });
        wb.sheet_mut(0).set_style(500, 0, st);
        wb.sheet_mut(0).protection = Some(crate::protection::SheetProtection::default());

        let analysis = analyze_workbook(&wb, None);
        assert_eq!(analysis.protected_sheets, vec!["Sheet1".to_string()]);
        assert!(analysis.sheet_reports[0].skipped_protected);
        assert_eq!(analysis.total_ghost_style_cells, 0);

        // 即使手工构造针对受保护表的 patch，preflight 也必须零副作用拒绝
        let bad_intent = WorkbookSlimIntent {
            expected_coord_epoch: wb.coord_epoch(),
            sheet_patches: vec![SheetSlimPatch {
                sheet: 0,
                sheet_identity: wb.sheets[0].identity,
                trim_ghost_bounds: Some((None, None)),
                style_remap: Vec::new(),
                picture_updates: Vec::new(),
            }],
            next_names: None,
            cell_image_updates: Vec::new(),
            remove_orphan_cell_images: Vec::new(),
            save_compaction: SaveCompactionFlags::default(),
            skipped_protected_sheets: Vec::new(),
        };
        assert_eq!(preflight_slim(&wb, &bad_intent), Err(TxError::WriteBlocked));
        assert_eq!(wb.sheets[0].explicit_style_of(500, 0), Some(st));
    }

    #[test]
    fn h1_referenced_ref_error_names_protected_from_default_and_unref_deletion() {
        let mut wb = Workbook::new_blank();
        wb.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Number(1.0),
                formula: None,
            },
        );
        wb.names
            .push(("TaxRate".into(), None, "IFERROR(OldSheet!#REF!, 0.06)".into()));
        wb.names
            .push(("CondBranch".into(), None, "IF(Sheet1!$A$1=1, 42, #REF!)".into()));
        wb.names
            .push(("TransitiveBroken".into(), None, "OldSheet!#REF!".into()));
        wb.names.push((
            "OuterSafe".into(),
            None,
            "IFERROR(TransitiveBroken, 7)".into(),
        ));
        wb.names
            .push(("DeadUnrefBroken".into(), None, "Sheet1!#REF!".into()));

        wb.sheet_mut(0).set(
            1,
            0,
            Cell {
                value: Value::Empty,
                formula: Some("=TaxRate*100".into()),
            },
        );
        wb.sheet_mut(0).set(
            2,
            0,
            Cell {
                value: Value::Empty,
                formula: Some("=CondBranch".into()),
            },
        );
        wb.sheet_mut(0).set(
            3,
            0,
            Cell {
                value: Value::Empty,
                formula: Some("=OuterSafe".into()),
            },
        );

        let analysis = analyze_workbook(&wb, None);
        assert_eq!(
            analysis.broken_names.iter().map(|n| n.name.as_str()).collect::<Vec<_>>(),
            vec!["DeadUnrefBroken"]
        );
        let ref_broken: BTreeSet<&str> = analysis
            .referenced_broken_names
            .iter()
            .map(|n| n.name.as_str())
            .collect();
        assert_eq!(
            ref_broken,
            BTreeSet::from(["TaxRate", "CondBranch", "TransitiveBroken"])
        );
        assert!(analysis.unreferenced_names.is_empty());

        let opts = SlimOptions {
            clean_ghost_ranges: false,
            clean_broken_names: true,
            clean_unreferenced_names: true,
            clean_styles: false,
            compress_images: false,
            dedup_media: false,
            clean_orphan_cell_images: false,
            ..Default::default()
        };
        let intent = build_slim_intent(&wb, &analysis, &opts, &[]);
        WorkbookTx::execute_with_label(
            &mut wb,
            TxIntent::WorkbookSlim(Box::new(intent)),
            Some("slim".into()),
            (0, 0, 0),
        )
        .unwrap();

        let remaining: BTreeSet<&str> = wb.names.iter().map(|(n, _, _)| n.as_str()).collect();
        assert!(!remaining.contains("DeadUnrefBroken"));
        assert!(remaining.contains("TaxRate"));
        assert!(remaining.contains("CondBranch"));
        assert!(remaining.contains("TransitiveBroken"));
        assert!(remaining.contains("OuterSafe"));

        // Recalculate and verify ZERO #NAME? errors on live formulas!
        assert_eq!(crate::formula::eval_cell(&wb, 0, 1, 0), crate::formula::FValue::number(6.0));
        assert_eq!(crate::formula::eval_cell(&wb, 0, 2, 0), crate::formula::FValue::number(42.0));
        assert_eq!(crate::formula::eval_cell(&wb, 0, 3, 0), crate::formula::FValue::number(7.0));
    }

    #[test]
    fn slim_keeps_signature_block_when_distant_borders_run_away() {
        let mut wb = Workbook::new_blank();
        let bordered = wb.styles.intern(crate::style::CellStyle {
            fill: Some([200, 220, 240]),
            ..Default::default()
        });
        let sh = &mut wb.sheets[0];
        for r in 0..10 {
            sh.set(r, 0, Cell { value: Value::Number(1.0), formula: None });
        }
        // A blank row, a small form, another gap, then thousands of filled rows.
        sh.set_style_rect(11, 0, 14, 0, bordered);
        sh.set_style_rect(17, 0, 9_000, 0, bordered);
        let report = &analyze_workbook(&wb, None).sheet_reports[0];
        let (row, _) = report.protected_bounds.unwrap();
        assert!((14..17).contains(&row), "{:?}", report.protected_bounds);
        assert!(report.ghost_style_cells > 0);
    }

    #[test]
    fn slim_keeps_names_used_by_dynamic_print_areas_and_slicer_caches() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dynamic_print_area.xlsx");
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Sheet1".into();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(3.0), formula: None });
        wb.names.push(("RowCnt".into(), None, "COUNTA(Sheet1!$A:$A)".into()));
        wb.names.push(("切片器_地区".into(), None, "#N/A".into()));
        wb.names.push(("Unused".into(), None, "Sheet1!$C$4".into()));
        wb.names_dirty = true;
        crate::xlsx::save_atomic(&path, &wb).unwrap();
        crate::patch::rewrite_zip(&path, |part, data| {
            if part != "xl/workbook.xml" {
                return data;
            }
            let xml = String::from_utf8(data).unwrap();
            assert!(xml.contains("</definedNames>"), "{xml}");
            xml.replace(
                "</definedNames>",
                "<definedName name=\"_xlnm.Print_Area\" localSheetId=\"0\">\
                 OFFSET(Sheet1!$A$1,0,0,RowCnt,5)</definedName></definedNames>",
            )
            .into_bytes()
        })
        .unwrap();
        let loaded = crate::xlsx::load(&path).unwrap();
        assert_eq!(loaded.names.len(), 3);
        let names: Vec<_> = analyze_workbook(&loaded, None)
            .unreferenced_names
            .iter()
            .map(|n| n.name.clone())
            .collect();
        assert_eq!(names, ["Unused"]);
    }

    #[test]
    fn slim_keeps_names_reached_by_hyperlink_formulas() {
        let mut wb = Workbook::new_blank();
        wb.names.push(("GoHere".into(), None, "=Sheet1!$C$3".into()));
        wb.names.push(("Unused".into(), None, "=Sheet1!$C$4".into()));
        wb.sheets[0].name = "Sheet1".into();
        wb.sheets[0].set(0, 0, Cell {
            value: Value::text("跳转"),
            formula: Some("=HYPERLINK(\"#GoHere\",\"跳转\")".into()),
        });
        let names: Vec<_> = analyze_workbook(&wb, None)
            .unreferenced_names
            .iter()
            .map(|n| n.name.clone())
            .collect();
        assert_eq!(names, ["Unused"]);
    }

    #[test]
    fn h2_chart_refs_workbook_names_slicers_breaks_levels_freeze_hyperlinks_and_template_gaps() {
        let mut wb = Workbook::new_blank();
        wb.path = Some(std::path::PathBuf::from("D:/Reports/Book1.xlsx"));
        wb.sheets.push(crate::model::Sheet::new("Dashboard"));
        wb.sheets.push(crate::model::Sheet::new("PrintTemplate"));

        let mut bordered_style = CellStyle::default_dark();
        bordered_style.set_all_borders(1, [0, 0, 0]);
        let bordered = wb.styles.intern(bordered_style);
        let fill_style = wb.styles.intern(CellStyle {
            fill: Some([240, 240, 240]),
            ..CellStyle::default_dark()
        });
        let invisible_font = wb.styles.intern(CellStyle {
            bold: true,
            ..CellStyle::default_dark()
        });

        // Defined names referenced via Chart title/axis/extra_refs, workbook-qualified chart syntax,
        // hyperlink #Bookmark, and slicer cache_name.
        wb.names
            .push(("ChartTitleName".into(), None, "Sheet1!$A$1".into()));
        wb.names
            .push(("AxisTitleName".into(), None, "Sheet1!$A$2".into()));
        wb.names
            .push(("ExtraChartName".into(), None, "Sheet1!$A$3".into()));
        wb.names
            .push(("ChartByBookFile".into(), None, "Sheet1!$B$1:$B$5".into()));
        wb.names
            .push(("ChartByZeroBook".into(), None, "Sheet1!$C$1:$C$5".into()));
        wb.names
            .push(("ChartGlobalViaSheet".into(), None, "Sheet1!$D$1:$D$5".into()));
        wb.names
            .push(("BookmarkArea".into(), None, "Sheet1!$A$1:$B$2".into()));
        wb.names
            .push(("Slicer_Region".into(), None, "#N/A".into()));
        wb.names
            .push(("TrulyUnusedName".into(), None, "Sheet1!$Z$1".into()));

        // Sheet1: data + chart + spanned hyperlink + internal hyperlink + breaks + levels + freeze
        //         + 1-row blank gap followed by bordered signature box + distant ghost styles.
        {
            let sh = wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::text("标题"), formula: None });
            sh.set(5, 3, Cell { value: Value::Number(10.0), formula: None });

            // Chart referencing title_ref, x/y/y2 axis title_ref, extra_refs, and Excel workbook-qualified names
            let mut chart = crate::charts::Chart {
                title_ref: "ChartTitleName".into(),
                extra_refs: vec!["ExtraChartName".into(), "[0]Sheet1!$A$1:$A$18".into()],
                anchor: (0, 0, 4, 3),
                ..Default::default()
            };
            chart.x_axis.title_ref = "AxisTitleName".into();
            chart.y_axis.title_ref = "Sheet1!$E$15".into();
            chart.y2_axis.title_ref = "Sheet1!$F$16".into();
            chart.series.push(crate::charts::Series {
                name_ref: "Book1.xlsx!ChartByBookFile".into(),
                cat_ref: "[0]!ChartByZeroBook".into(),
                val_ref: "Sheet1!ChartGlobalViaSheet".into(),
                ..Default::default()
            });
            sh.charts.push(chart);

            // Spanned hyperlink covering rows 2..=6, cols 1..=3 & internal jump to #Dashboard!C45 and #BookmarkArea
            sh.hyperlinks.insert(
                (2, 1),
                crate::hyperlinks::Hyperlink {
                    target: String::new(),
                    location: "#Dashboard!C45".into(),
                    span: (4, 2),
                    ..Default::default()
                },
            );
            sh.hyperlinks.insert(
                (1, 0),
                crate::hyperlinks::Hyperlink {
                    target: String::new(),
                    location: "#BookmarkArea".into(),
                    ..Default::default()
                },
            );

            // Freeze panes, outline levels, manual page breaks
            sh.freeze = Some((2, 1));
            sh.row_levels.insert(20, 1);
            sh.col_levels.insert(7, 1);
            sh.page.row_breaks = vec![22];
            sh.page.col_breaks = vec![8];

            // Content bound on Sheet1 reaches row 22, col 8.
            // Leave 1 blank gap row (row 23), then bordered signature block at rows 24..=27 with custom height!
            sh.set_style_rect(24, 0, 27, 4, bordered);
            sh.rows.set(25, 34.0);
            // Distant ghost invisible styles at row 5000 must still be cleaned!
            sh.set_style_rect(5000, 0, 5010, 2, invisible_font);
            sh.rows.set(5005, 40.0);
        }

        // Dashboard (sheet 1): holds a cross-sheet PivotSlicer (`display_sheet`) + receives #Dashboard!C45
        let dash_id = wb.sheets[1].identity;
        {
            let sh1 = wb.sheet_mut(1);
            // Put background fill under slicer area & under #Dashboard!C45 (row 44, col 2)
            sh1.set_style(18, 10, fill_style);
            sh1.set_style(44, 2, fill_style);
            sh1.set_style(5000, 0, invisible_font);
        }
        let mut pv = crate::pivot_engine::PivotTableModel::new(
            "PV1".into(),
            "Sheet1".into(),
            Some(wb.sheets[0].identity),
            0,
            (0, 0),
            crate::pivot_multi::PivotSpec2 {
                source: (0, 0, 5, 3),
                rows: vec![],
                cols: vec![],
                values: vec![],
                filters: vec![],
                layout: crate::pivot_multi::PivotLayout::default(),
            },
        );
        pv.options.slicers.push(crate::pivot_engine::PivotSlicerSpec {
            id: 101,
            col: 0,
            title: "地区".into(),
            pos: [520.0, 210.0],
            width: 224.0,
            height: 196.0,
            cache_name: "Slicer_Region".into(),
            display_sheet: Some(dash_id),
            ..Default::default()
        });
        wb.pivots.push(pv);

        // PrintTemplate (sheet 2): whole-column print area `$A:$D` with finite bordered form in rows 0..=80
        // plus distant invisible ghost styles at row 5000.
        {
            let sh2 = wb.sheet_mut(2);
            sh2.page.print_area = Some((0, 0, MAX_ROWS - 1, 3));
            sh2.set_style_rect(2, 0, 80, 3, bordered);
            sh2.set_style_rect(5000, 0, 5020, 3, invisible_font);
        }

        let analysis = analyze_workbook(&wb, None);

        // 1. All chart/hyperlink/slicer names must be recognized as referenced (only TrulyUnusedName is unreferenced!)
        assert!(
            analysis.broken_names.is_empty(),
            "unexpected broken names: {:?}",
            analysis.broken_names
        );
        assert_eq!(
            analysis
                .unreferenced_names
                .iter()
                .map(|n| n.name.as_str())
                .collect::<Vec<_>>(),
            vec!["TrulyUnusedName"],
            "all chart/workbook-qualified/hyperlink/slicer names must stay referenced"
        );

        // 2. Sheet1 bounds include breaks(22,8) + 1-row gap signature box(24..=27) -> protected_bounds >= (27, 8)
        let rep0 = &analysis.sheet_reports[0];
        assert!(
            rep0.content_bounds.unwrap().0 >= 22 && rep0.content_bounds.unwrap().1 >= 8,
            "Sheet1 content_bounds must include breaks/levels/chart/hyperlink refs: {:?}",
            rep0.content_bounds
        );
        assert!(
            rep0.protected_bounds.unwrap().0 >= 27,
            "Sheet1 signature box after 1-row blank gap must be protected: {:?}",
            rep0.protected_bounds
        );
        assert!(rep0.ghost_style_cells > 0);

        // 3. Dashboard bounds include both slicer area (col >= 10, row >= 18) and #Dashboard!C45 (row >= 44)
        let rep1 = &analysis.sheet_reports[1];
        assert!(
            rep1.content_bounds.unwrap().0 >= 44 && rep1.content_bounds.unwrap().1 >= 10,
            "Dashboard content_bounds must protect slicer area and #Dashboard!C45: {:?}",
            rep1.content_bounds
        );

        // 4. PrintTemplate whole-column print area `$A:$D` protects finite bordered form rows 2..=80,
        //    while cleaning distant invisible ghost styles at row 5000.
        let rep2 = &analysis.sheet_reports[2];
        assert!(
            rep2.protected_bounds.unwrap().0 >= 80 && rep2.protected_bounds.unwrap().1 >= 3,
            "whole-column print area must protect finite visible bordered block: {:?}",
            rep2.protected_bounds
        );
        assert!(rep2.ghost_style_cells > 0);

        // Execute ghost cleanup + unreferenced names cleanup and verify everything protected survives!
        let opts = SlimOptions {
            clean_ghost_ranges: true,
            clean_broken_names: true,
            clean_unreferenced_names: true,
            clean_styles: false,
            compress_images: false,
            dedup_media: false,
            clean_orphan_cell_images: false,
            ..Default::default()
        };
        let intent = build_slim_intent(&wb, &analysis, &opts, &[]);
        WorkbookTx::execute_with_label(
            &mut wb,
            TxIntent::WorkbookSlim(Box::new(intent)),
            Some("slim".into()),
            (0, 0, 0),
        )
        .unwrap();

        // Protected items intact
        assert_eq!(wb.sheets[0].style_of(27, 4), bordered);
        assert_eq!(wb.sheets[0].rows.custom_size_at(25), Some(34.0));
        assert_eq!(wb.sheets[1].style_of(18, 10), fill_style);
        assert_eq!(wb.sheets[1].style_of(44, 2), fill_style);
        assert_eq!(wb.sheets[2].style_of(80, 3), bordered);
        // Distant ghost items removed
        assert_eq!(wb.sheets[0].explicit_style_of(5000, 0), None);
        assert_eq!(wb.sheets[0].rows.custom_size_at(5005), None);
        assert_eq!(wb.sheets[1].explicit_style_of(5000, 0), None);
        assert_eq!(wb.sheets[2].explicit_style_of(5000, 0), None);
        // Referenced names intact, truly unused removed
        assert!(wb.names.iter().all(|(n, _, _)| n != "TrulyUnusedName"));
        for keep in [
            "ChartTitleName",
            "AxisTitleName",
            "ExtraChartName",
            "ChartByBookFile",
            "ChartByZeroBook",
            "ChartGlobalViaSheet",
            "BookmarkArea",
            "Slicer_Region",
        ] {
            assert!(
                wb.names.iter().any(|(n, _, _)| n == keep),
                "referenced name {keep} must not be deleted"
            );
        }
    }
}
