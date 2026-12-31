//! 合并多表核心引擎（WPS 级）：支持四种合并模式、多源（当前工作簿 + 外部多格式文件 +
//! 整文件夹扫描）、智能表头识别与表尾/小计过滤、1900/1904 日期换算、单元格图片冻结、
//! 后台预览与取消。
//!
//! 四种模式：
//! 1. [`MergeMode::ByHeaderName`]：按表头名称纵向合并（自动识别每张表表头，跳过大标题/信息行/多级表头上层，按归一化列名对齐）；
//! 2. [`MergeMode::ByColumnPosition`]：按列位置纵向合并（支持自动表头、指定表头行或无表头全量堆叠）；
//! 3. [`MergeMode::AggregateByKey`]：按表头合并并汇总（1..=3 列分组键 + 数值列 求和/计数/平均值/最大值/最小值，键匹配规则与 `lookup_fill` 一致，可选末尾总计行）；
//! 4. [`MergeMode::CombineAsSheets`]：多工作簿合为多工作表（完整保留结构、样式、合并、列宽、行高、图片，可选 `{文件名}-{表名}` 前缀与 31 字符安全去重）。

use crate::cell_images::{Assets, is_frozen_image_formula as is_image_formula, view_is_blank};
use crate::formula::{Node, RefExpr, date_to_serial_in, serial_to_date_in};
use crate::lookup_fill::{anchor, is_blank, title_key};
use crate::model::{Cell, DateSystem, Sheet, Value, Workbook, col_label};
use crate::other_book;
use crate::sheet_split::{
    self, SplitColumn, SplitControl, SplitLayout, columns as split_columns, detect_footer,
    detect_layout,
};
use crate::sort_filter::FxHashMap;
use crate::store::CellView;
use crate::xlsx::NativeProjection;
use crate::style::{CellStyle, StyleTable, format_cell_display, is_calendar_format};
use crate::wps_data::{image_live_sheet, image_value_sheet, remap_sheet_styles_into, text_cell, unique_sheet_name};
use anyhow::{Result, bail, ensure};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// 单张工作表最大行数。
pub const MAX_ROWS: u32 = crate::sync::MAX_ROWS;
/// 单张工作表最大列数。
pub const MAX_COLS: u32 = crate::sync::MAX_COLS;
/// 合并为多工作表时的本地工作表数上限。
pub const MAX_SHEETS: usize = sheet_split::MAX_SHEETS;
/// 文件夹扫描一次最多纳入的文件数。
pub const MAX_FOLDER_FILES: usize = 500;
/// 汇总模式最多同时选择的分组列数。
pub const MAX_AGG_KEYS: usize = 3;
/// 汇总模式最多允许的不同分组数。
pub const MAX_AGG_GROUPS: usize = 500_000;
/// 每处理这么多行检查一次取消信号。
const CHECK_ROWS: usize = 2048;
/// CELLAN 列宽单位为 96 DPI 像素（`layout::DEFAULT_COL_W = 72.0`）。
const SOURCE_BOOK_COL_W_PX: f32 = 150.0;
const SOURCE_SHEET_COL_W_PX: f32 = 120.0;
const AGG_KEY_COL_W_PX: f32 = 140.0;
const AGG_VAL_COL_W_PX: f32 = 120.0;
const MIN_MERGED_COL_W_PX: f32 = 48.0;
const MAX_MERGED_COL_W_PX: f32 = 480.0;

/// 后台进度计数器，供界面绘制进度条。
#[derive(Debug, Default)]
pub struct MergeProgress {
    done: AtomicUsize,
    total: AtomicUsize,
}

impl MergeProgress {
    pub fn new() -> Self {
        Self::default()
    }

    /// 返回 `(已完成, 总数)`；总数为 0 表示还在准备阶段。
    pub fn get(&self) -> (usize, usize) {
        (
            self.done.load(Ordering::Relaxed),
            self.total.load(Ordering::Relaxed),
        )
    }

    pub fn begin(&self, total: usize) {
        self.done.store(0, Ordering::Relaxed);
        self.total.store(total, Ordering::Relaxed);
    }

    pub fn step(&self) {
        self.done.fetch_add(1, Ordering::Relaxed);
    }
}

/// 合并模式。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum MergeMode {
    /// 按表头名称纵向合并
    #[default]
    ByHeaderName,
    /// 按列位置纵向合并
    ByColumnPosition,
    /// 按表头合并并汇总（同类项汇总）
    AggregateByKey,
    /// 多工作簿合为多工作表
    CombineAsSheets,
}

/// 表头识别方式。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum HeaderMode {
    /// 每张表自动识别真实表头行
    #[default]
    Auto,
    /// 所有表统一使用第 N 行（1 基，>= 1）作为表头
    ManualRow(u32),
    /// 无表头（仅按列位置合并有效，所有行均作为数据行）
    NoHeader,
}

/// 汇总模式的聚合函数。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum AggregateFunc {
    #[default]
    Sum,
    Count,
    Average,
    Max,
    Min,
}

impl AggregateFunc {
    pub const ALL: [Self; 5] = [Self::Sum, Self::Count, Self::Average, Self::Max, Self::Min];

    pub fn label_zh(self) -> &'static str {
        match self {
            Self::Sum => "求和",
            Self::Count => "计数",
            Self::Average => "平均值",
            Self::Max => "最大值",
            Self::Min => "最小值",
        }
    }

    pub fn label_en(self) -> &'static str {
        match self {
            Self::Sum => "Sum",
            Self::Count => "Count",
            Self::Average => "Average",
            Self::Max => "Max",
            Self::Min => "Min",
        }
    }

    fn excel_func(self) -> &'static str {
        match self {
            Self::Sum | Self::Count => "SUM",
            Self::Average => "AVERAGE",
            Self::Max => "MAX",
            Self::Min => "MIN",
        }
    }
}

/// 汇总模式中某个数值列的汇总配置。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AggregateColumnSpec {
    /// 归一化表头键（[`title_key`]）
    pub header_key: String,
    /// 原始显示列名
    pub title: String,
    pub func: AggregateFunc,
}

/// 合并结果的输出位置。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum MergeTarget {
    /// 追加到当前工作簿（单步撤销，协作安全）
    #[default]
    CurrentWorkbook,
    /// 输出到独立的新工作簿标签页
    NewWorkbook,
}

/// 合并多表完整配置。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct MergeOptions {
    pub mode: MergeMode,
    pub header_mode: HeaderMode,
    /// 跳过合计、小计与表尾落款行
    pub skip_totals: bool,
    /// 仅包含可见行（跳过筛选隐藏行与手动隐藏行）
    pub visible_only: bool,
    /// 添加「来源工作簿」「来源工作表」追踪列（纵向合并模式默认开启）
    pub include_source_cols: bool,
    /// 去除完全重复的数据行（纵向合并模式，不比较来源追踪列）
    pub deduplicate_rows: bool,
    /// 汇总模式分组列（1..=3 个归一化表头键；为空时自动推荐）
    pub agg_key_columns: Vec<String>,
    /// 汇总模式默认聚合函数
    pub agg_default_func: AggregateFunc,
    /// 汇总模式数值列配置（为空时自动选择所有检测到的数值列）
    pub agg_value_columns: Vec<AggregateColumnSpec>,
    /// 汇总模式末尾附带「总计」行
    pub include_grand_total: bool,
    /// 合为多工作表模式：是否给表名加上来源工作簿前缀 `{文件名}-{表名}`
    pub sheet_name_prefix: bool,
    /// 工作表名称关键词过滤（空字符串表示不过滤，不区分大小写）
    pub sheet_name_filter: String,
    /// 单表输出模式（纵向合并 / 汇总）的目标工作表名（为空时使用模式默认名）
    pub output_sheet_name: String,
    /// 输出位置（本工作簿 / 新工作簿）
    pub target: MergeTarget,
}

impl Default for MergeOptions {
    fn default() -> Self {
        Self {
            mode: MergeMode::ByHeaderName,
            header_mode: HeaderMode::Auto,
            skip_totals: true,
            visible_only: false,
            include_source_cols: true,
            deduplicate_rows: false,
            agg_key_columns: Vec::new(),
            agg_default_func: AggregateFunc::Sum,
            agg_value_columns: Vec::new(),
            include_grand_total: true,
            sheet_name_prefix: true,
            sheet_name_filter: String::new(),
            output_sheet_name: String::new(),
            target: MergeTarget::CurrentWorkbook,
        }
    }
}

impl MergeOptions {
    pub fn effective_output_sheet_name(&self) -> &str {
        let trimmed = self.output_sheet_name.trim();
        if !trimmed.is_empty() {
            return trimmed;
        }
        match self.mode {
            MergeMode::AggregateByKey => "合并汇总",
            _ => "合并总表",
        }
    }
}

/// 扫描文件夹结果。
#[derive(Clone, Debug, Default)]
pub struct FolderScanResult {
    pub files: Vec<PathBuf>,
    pub truncated: bool,
    pub skipped_temp: usize,
    pub warnings: Vec<String>,
}

/// 一个外部工作簿的只读快照，供后台预览和执行共享。
#[derive(Clone)]
pub struct ExternalBookSnapshot {
    pub path: PathBuf,
    pub file_name: String,
    pub file_stem: String,
    pub book: Arc<Workbook>,
    /// 已选中的工作表 `identity` 列表（按原表顺序过滤）
    pub selected_sheet_ids: Vec<u64>,
}

/// 传给后台预览 / 合并线程的完整只读快照（内容按页 CoW 共享，不复制单元格）。
pub struct MergeSnapshot {
    pub current_book: Workbook,
    pub current_title: String,
    pub current_stem: String,
    pub current_recalc: bool,
    pub current_sheet_ids: Vec<u64>,
    pub external_books: Vec<ExternalBookSnapshot>,
}

/// 检测到的列元数据（用于预览展示和汇总模式选列）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetectedColumn {
    pub header_key: String,
    pub title: String,
    pub sheet_count: usize,
    pub mostly_numeric: bool,
    pub mostly_date: bool,
    pub key_rank: u8,
}

/// 单个源表的预览摘要。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableSummary {
    pub book_label: String,
    pub sheet_name: String,
    /// 检测到的表头行（1 基）；无表头时为 `None`
    pub header_row_1based: Option<u32>,
    pub data_rows: usize,
}

/// 后台预览结果。
#[derive(Clone, Debug, Default)]
pub struct MergePreview {
    pub snapshot_example: Option<crate::formula::SnapshotExample>,
    pub source_tables: usize,
    pub skipped_empty_sheets: usize,
    pub output_sheets: usize,
    pub estimated_rows: usize,
    pub estimated_cols: usize,
    pub estimated_cells: usize,
    pub columns: Vec<DetectedColumn>,
    pub suggested_agg_keys: Vec<String>,
    pub skipped_totals: usize,
    pub skipped_hidden: usize,
    pub skipped_duplicates: usize,
    pub skipped_blank_keys: usize,
    pub warnings: Vec<String>,
    pub table_summaries: Vec<TableSummary>,
}

/// 后台合并执行结果。
pub struct MergeResult {
    pub sheets: Vec<Sheet>,
    pub styles: StyleTable,
    pub images: Assets,
    pub source_tables: usize,
    pub total_rows: usize,
    pub skipped_totals: usize,
    pub skipped_hidden: usize,
    pub skipped_duplicates: usize,
    pub warnings: Vec<String>,
    /// 所有参与合并的受密来源共享同一打开密码时自动继承；多密码冲突或来源为协作受邀副本时留空并置位 `host_has_open_password`。
    pub inherited_encryption: Option<crate::crypto::EncryptionSettings>,
    /// 任一参与合并的来源设了打开密码但无法统一继承（如主持人协作加密副本或多种不同打开密码），新建工作簿保存前须提示设密。
    pub host_has_open_password: bool,
}

/// 一张参与合并的源工作表引用（供同步核心 API 与测试直接调用）。
pub struct MergeSource<'a> {
    pub book_label: String,
    pub book_stem: String,
    pub book: &'a Workbook,
    pub sheet_index: usize,
    pub is_current_book: bool,
}

// ---------------------------------------------------------------------------
// 文件夹扫描与外部文件加载
// ---------------------------------------------------------------------------

fn is_temp_or_ignored_entry(name: &str) -> bool {
    name.starts_with("~$")
        || name.starts_with(".~")
        || name.contains(".~CELLAN")
        || name.eq_ignore_ascii_case("desktop.ini")
        || name.eq_ignore_ascii_case(".DS_Store")
}

fn is_ignored_dir(name: &str) -> bool {
    is_temp_or_ignored_entry(name)
        || matches!(name, ".git" | ".worktrees" | "__MACOSX" | "node_modules")
}

/// 判断路径是否是支持的表格文件扩展名（复用 `other_book::EXTENSIONS`）。
pub fn is_supported_spreadsheet(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| other_book::EXTENSIONS.iter().any(|s| ext.eq_ignore_ascii_case(s)))
}

/// 文件夹递归扫描最大目录深度，防止深层嵌套或符号链接/联接点环导致无限递归。
const MAX_SCAN_DEPTH: usize = 64;

/// 扫描文件夹中所有可合并的表格文件，自动跳过临时锁文件（`~$*` / `.~CELLAN`），受 [`MAX_FOLDER_FILES`]、深度上限与目录/文件环检测保护。
pub fn scan_folder_files(
    dir: &Path,
    recursive: bool,
    ctl: &SplitControl,
) -> Result<FolderScanResult> {
    ensure!(dir.exists(), "文件夹不存在：{}", dir.display());
    ensure!(dir.is_dir(), "所选路径不是文件夹：{}", dir.display());

    let mut out = FolderScanResult::default();
    let mut seen_dirs: HashSet<String> = HashSet::new();
    let mut seen_files: HashSet<String> = HashSet::new();
    seen_dirs.insert(crate::batch_convert::path_dedup_key(dir));
    let mut stack: Vec<(PathBuf, usize)> = vec![(dir.to_path_buf(), 0)];

    while let Some((cur, depth)) = stack.pop() {
        ensure!(!ctl.is_cancelled(), "已取消扫描");
        let rd = match std::fs::read_dir(&cur) {
            Ok(rd) => rd,
            Err(e) => {
                out.warnings
                    .push(format!("无法读取文件夹 {}：{}", cur.display(), e));
                continue;
            }
        };
        let mut entries: Vec<PathBuf> = Vec::new();
        for entry in rd {
            match entry {
                Ok(e) => entries.push(e.path()),
                Err(e) => out
                    .warnings
                    .push(format!("读取 {} 中的项目失败：{}", cur.display(), e)),
            }
        }
        entries.sort_by(|a, b| {
            let ka = a.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
            let kb = b.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
            ka.cmp(&kb)
        });

        let mut subdirs = Vec::new();
        for path in entries {
            ensure!(!ctl.is_cancelled(), "已取消扫描");
            let name = path
                .file_name()
                .map(|s| s.to_string_lossy())
                .unwrap_or_default();
            if path.is_dir() {
                if is_ignored_dir(&name) {
                    if is_temp_or_ignored_entry(&name) {
                        out.skipped_temp += 1;
                    }
                    continue;
                }
                if recursive {
                    if depth >= MAX_SCAN_DEPTH {
                        out.warnings.push(format!(
                            "文件夹层级超过 {MAX_SCAN_DEPTH} 层上限，已跳过 {}",
                            path.display()
                        ));
                        continue;
                    }
                    let dir_key = crate::batch_convert::path_dedup_key(&path);
                    if seen_dirs.insert(dir_key) {
                        subdirs.push((path, depth + 1));
                    }
                }
                continue;
            }
            if is_temp_or_ignored_entry(&name) {
                out.skipped_temp += 1;
                continue;
            }
            if !is_supported_spreadsheet(&path) {
                continue;
            }
            let file_key = crate::batch_convert::path_dedup_key(&path);
            if !seen_files.insert(file_key) {
                continue;
            }
            if out.files.len() >= MAX_FOLDER_FILES {
                out.truncated = true;
                break;
            }
            out.files.push(path);
        }
        if out.truncated {
            out.warnings.push(format!(
                "文件夹内表格超过 {MAX_FOLDER_FILES} 个上限，仅纳入前 {MAX_FOLDER_FILES} 个文件"
            ));
            break;
        }
        // 逆序压栈以保持按名称正序深度优先遍历
        for sub in subdirs.into_iter().rev() {
            stack.push(sub);
        }
    }
    Ok(out)
}

/// 读取一个外部表格文件（支持 `.xlsx/.xlsm/.xls/.xlsb/.csv/.tsv`），自动处理 CSV/TSV 表名与公式重算。
pub fn load_external_workbook(path: &Path, ctl: &SplitControl) -> Result<Workbook> {
    load_external_workbook_with_password(path, ctl, &|_, _| None)
}

/// 读取一个外部表格文件并在遇到打开密码时经 `ask` 询问密码。
pub fn load_external_workbook_with_password(
    path: &Path,
    ctl: &SplitControl,
    ask: other_book::AskPassword<'_>,
) -> Result<Workbook> {
    let mut book = other_book::load(path, &|| ctl.is_cancelled(), ask)?;
    book.path = Some(path.to_path_buf());
    // CSV/TSV 单表默认名为 "Sheet1"，改为文件名主干以便来源追踪与合为多表辨识
    let is_text = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("csv") || e.eq_ignore_ascii_case("tsv"));
    if is_text && book.sheets.len() == 1 {
        let stem = path_stem(path);
        if !stem.is_empty() {
            let mut taken = HashSet::new();
            book.sheets[0].name = unique_sheet_name(&stem, &mut taken);
        }
    }
    Ok(book)
}

pub fn path_file_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

pub fn path_stem(path: &Path) -> String {
    path.file_stem()
        .and_then(|s| s.to_str())
        .map(str::to_owned)
        .unwrap_or_else(|| path_file_name(path))
}

// ---------------------------------------------------------------------------
// 快照整理与源表解析
// ---------------------------------------------------------------------------

impl MergeSnapshot {
    /// 在后台线程完成当前工作簿的待处理重算，并按顺序收集全部符合过滤条件的源表。
    fn settle(mut self, ctl: &SplitControl) -> Result<(Workbook, String, String, Vec<u64>, Vec<ExternalBookSnapshot>)> {
        ensure!(!ctl.is_cancelled(), "已取消合并");
        if self.current_recalc {
            crate::formula::recalc_all(&mut self.current_book);
        }
        ensure!(!ctl.is_cancelled(), "已取消合并");
        Ok((
            self.current_book,
            self.current_title,
            self.current_stem,
            self.current_sheet_ids,
            self.external_books,
        ))
    }
}

fn matches_sheet_filter(sheet_name: &str, filter: &str) -> bool {
    let q = filter.trim();
    if q.is_empty() {
        return true;
    }
    sheet_name.to_lowercase().contains(&q.to_lowercase())
}

fn collect_snapshot_sources<'a>(
    current_book: &'a Workbook,
    current_title: &str,
    current_stem: &str,
    current_sheet_ids: &[u64],
    external_books: &'a [ExternalBookSnapshot],
    filter: &str,
) -> Vec<MergeSource<'a>> {
    let mut sources = Vec::new();
    let cur_set: HashSet<u64> = current_sheet_ids.iter().copied().collect();
    for (si, sh) in current_book.sheets.iter().enumerate() {
        if !sh.hidden && cur_set.contains(&sh.identity) && matches_sheet_filter(&sh.name, filter) {
            sources.push(MergeSource {
                book_label: current_title.to_owned(),
                book_stem: current_stem.to_owned(),
                book: current_book,
                sheet_index: si,
                is_current_book: true,
            });
        }
    }
    for ext in external_books {
        let ext_set: HashSet<u64> = ext.selected_sheet_ids.iter().copied().collect();
        for (si, sh) in ext.book.sheets.iter().enumerate() {
            if !sh.hidden
                && ext_set.contains(&sh.identity)
                && matches_sheet_filter(&sh.name, filter)
            {
                sources.push(MergeSource {
                    book_label: ext.file_name.clone(),
                    book_stem: ext.file_stem.clone(),
                    book: &ext.book,
                    sheet_index: si,
                    is_current_book: false,
                });
            }
        }
    }
    sources
}

// ---------------------------------------------------------------------------
// 单元格、表头、合计行与键归一化辅助
// ---------------------------------------------------------------------------

/// 合计、小计、总计、汇总标签（口径与 `sheet_split` 一致）。
fn is_total_label(text: &str) -> bool {
    let text = text.trim().trim_end_matches(['：', ':']).trim_end();
    if text.len() > 96 || !text.ends_with(['计', '总', 'l', 'L']) {
        return false;
    }
    let compact: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    let lower = compact.to_ascii_lowercase();
    ["合计", "总计", "小计", "共计", "累计", "汇总"]
        .iter()
        .any(|s| compact.ends_with(s))
        || matches!(
            lower.as_str(),
            "total" | "subtotal" | "grandtotal" | "sub-total"
        )
        || text.to_ascii_lowercase().ends_with(" total")
}

fn fits_total_row(view: &CellView<'_>) -> bool {
    view.as_str().is_none_or(|s| {
        let s = s.trim();
        s.is_empty() || matches!(s, "-" | "—" | "--" | "/" | "——") || s.parse::<f64>().is_ok()
    })
}

fn is_column_total_formula(view: &CellView<'_>, row: u32, col: u32) -> bool {
    let Some(f) = view.formula_cow() else {
        return false;
    };
    let Ok(Node::Func(name, args)) = crate::formula::parse(f.trim_start_matches('=')) else {
        return false;
    };
    matches!(
        name.as_str(),
        "SUM" | "SUBTOTAL" | "AGGREGATE" | "AVERAGE" | "COUNT" | "COUNTA" | "MAX" | "MIN"
    ) && args.iter().any(|a| {
        matches!(a, Node::Range(top, end)
            if top.book.is_none() && top.sheet.is_none() && top.col == end.col
                && top.col == i64::from(col)
                && end.row > top.row && end.row < i64::from(row))
    })
}

/// 判断给定行是否为合计/小计行（除首个标签/汇总公式格之外，其余格只能是数值、空白或占位符）。
fn is_total_row_in_range(sh: &Sheet, row: u32, cols: (u32, u32)) -> bool {
    let mut first = true;
    let mut looks_total = false;
    let mut formula_only = false;
    for (pos, view) in sh.iter_rect_views((row, cols.0, row, cols.1)) {
        if view_is_blank(&view) {
            continue;
        }
        if first {
            first = false;
            let label = view.as_str().is_some_and(is_total_label);
            formula_only = !label && is_column_total_formula(&view, row, pos.col);
            looks_total = label || formula_only;
            if !looks_total {
                return false;
            }
        } else if !fits_total_row(&view) {
            return false;
        } else if formula_only && view.formula_cow().is_none()
            && view.as_str().is_none_or(|s| s.trim().parse::<f64>().is_ok())
        {
            // A rolling calculation can precede authored identifiers and amounts.
            // Without a total label, require a row of aggregates or placeholders.
            return false;
        }
    }
    looks_total
}

/// 解析一张源表的有效布局（自动识别表头 / 手动指定表头行 / 无表头）。
fn resolve_layout(sh: &Sheet, mode: MergeMode, header_mode: HeaderMode) -> Option<SplitLayout> {
    let auto = detect_layout(sh, (0, 0))?;
    let effective_header = match (mode, header_mode) {
        (MergeMode::ByColumnPosition, HeaderMode::NoHeader) => None,
        (_, HeaderMode::ManualRow(row_1based)) => Some(row_1based.max(1) - 1),
        _ => auto.header,
    };
    if let Some(h) = effective_header
        && h > auto.rows.1
    {
        return None;
    }
    Some(auto.with_header(effective_header))
}

struct ScannedRows {
    rows: Vec<u32>,
    skipped_totals: usize,
    skipped_hidden: usize,
}

/// 扫描单张工作表的数据行，应用 `visible_only` 与 `skip_totals` 过滤。
fn scan_data_rows(
    sh: &Sheet,
    layout: &SplitLayout,
    skip_totals: bool,
    visible_only: bool,
    ctl: &SplitControl,
) -> Result<ScannedRows> {
    let first = layout.first_data_row();
    let last = layout.rows.1;
    if first > last {
        return Ok(ScannedRows {
            rows: Vec::new(),
            skipped_totals: 0,
            skipped_hidden: 0,
        });
    }
    let footer = skip_totals.then(|| detect_footer(sh, layout)).flatten();
    let (c1, c2) = layout.cols;
    let mut skipped_totals = 0usize;
    let mut skipped_hidden = 0usize;

    // 统计被表尾跳过的非空行
    let data_end = if let Some((f0, f1)) = footer {
        let mut f_rows: Vec<u32> = sh
            .iter_rect_views((f0, c1, f1, c2))
            .filter(|(_, v)| !view_is_blank(v))
            .map(|(p, _)| p.row)
            .collect();
        f_rows.dedup();
        skipped_totals += f_rows.len();
        if f0 <= first {
            return Ok(ScannedRows {
                rows: Vec::new(),
                skipped_totals,
                skipped_hidden,
            });
        }
        f0 - 1
    } else {
        last
    };

    // 稀疏收集所有非空行号
    let mut non_empty: Vec<u32> = Vec::new();
    let mut last_seen = u32::MAX;
    for (idx, (p, view)) in sh.iter_rect_views((first, c1, data_end, c2)).enumerate() {
        if idx % CHECK_ROWS == 0 {
            ensure!(!ctl.is_cancelled(), "已取消合并");
        }
        if p.row == last_seen || view_is_blank(&view) {
            continue;
        }
        last_seen = p.row;
        non_empty.push(p.row);
    }

    let mut rows = Vec::with_capacity(non_empty.len());
    for (idx, row) in non_empty.into_iter().enumerate() {
        if idx % CHECK_ROWS == 0 {
            ensure!(!ctl.is_cancelled(), "已取消合并");
        }
        if visible_only && (sh.hidden_rows.contains(&row) || sh.hidden_rows_user.contains(&row)) {
            skipped_hidden += 1;
            continue;
        }
        if skip_totals && is_total_row_in_range(sh, row, (c1, c2)) {
            skipped_totals += 1;
            continue;
        }
        rows.push(row);
    }
    Ok(ScannedRows {
        rows,
        skipped_totals,
        skipped_hidden,
    })
}

/// 跨日期体系（1900 / 1904）将日历格式数值换算为目标日期体系下的序列值。
fn normalize_date_value(
    value: Value,
    style_id: u16,
    src_styles: &StyleTable,
    src_epoch: DateSystem,
    dst_epoch: DateSystem,
) -> Value {
    if src_epoch != dst_epoch
        && let Value::Number(n) = value
        && is_calendar_format(&src_styles.get(style_id).format)
        && let Some(v) = rebased_calendar_number(n, src_epoch, dst_epoch)
    {
        return Value::Number(v);
    }
    value
}

fn rebased_calendar_number(n: f64, from: DateSystem, to: DateSystem) -> Option<f64> {
    let (y, m, d) = serial_to_date_in(from, n)?;
    Some(date_to_serial_in(to, y, m, d)? + n.rem_euclid(1.0))
}

struct CalendarValues<'a> {
    from: DateSystem,
    to: DateSystem,
    styles: &'a StyleTable,
    formats: Vec<Option<bool>>,
}

impl<'a> CalendarValues<'a> {
    fn new(from: DateSystem, to: DateSystem, styles: &'a StyleTable) -> Self {
        Self {
            from,
            to,
            styles,
            formats: Vec::new(),
        }
    }

    fn rebase(&mut self, n: f64, style: u16) -> Option<f64> {
        if self.from == self.to {
            return None;
        }
        let i = usize::from(style);
        if self.formats.len() <= i {
            self.formats.resize(i + 1, None);
        }
        let fmt = &self.styles.get(style).format;
        if !*self.formats[i].get_or_insert_with(|| is_calendar_format(fmt)) {
            return None;
        }
        rebased_calendar_number(n, self.from, self.to)
    }

    // Only for a detached sheet that has not been inserted. Editing a live
    // sheet here would bypass the transaction, validation and history gates.
    fn rebase_detached(&mut self, sheet: &mut Sheet, cancelled: impl Fn() -> bool) -> bool {
        if self.from == self.to {
            return true;
        }
        let mut changes = None;
        for (i, (p, cell)) in sheet.stored_cells().enumerate() {
            if i % CHECK_ROWS == 0 && cancelled() {
                return false;
            }
            let value = cell.value();
            let Value::Number(n) = value.as_ref() else {
                continue;
            };
            let Some(n) = self.rebase(*n, sheet.style_of(p.row, p.col)) else {
                continue;
            };
            // A cache adjustment is not an authored constant. Update detached
            // store pages without clearing formulas or changing spill owners.
            let cells = changes.get_or_insert_with(|| sheet.cells().clone());
            if cell.has_formula() {
                cells.set_formula_cache(p.row, p.col, Value::Number(n));
            } else {
                cells.set(
                    p.row,
                    p.col,
                    Cell {
                        value: Value::Number(n),
                        formula: None,
                    },
                );
            }
        }
        if let Some(changes) = changes {
            sheet.replace_cell_store(changes);
        }
        true
    }
}

/// Convert the private import result before the app remaps source style IDs
/// or encodes inserted sheets. The caller still owns admission and publication.
pub fn prepare_sheet_import(mut incoming: Workbook, target: DateSystem) -> Workbook {
    if incoming.date_system != target {
        let mut dates = CalendarValues::new(incoming.date_system, target, &incoming.styles);
        for sh in &mut incoming.sheets {
            let _ = dates.rebase_detached(sh, || false);
        }
        incoming.date_system = target;
    }
    incoming
}

/// 纵向合并时处理单列纵向合并块：若 `(row, col)` 属于某单列纵向合并块（`mr2 > mr1 && mc1 == mc2`）
/// 且起始行在数据区，返回左上角坐标以保留分组标签；横向合并块不横向复制，避免数值重复。
fn vertical_merge_anchor(sh: &Sheet, row: u32, col: u32, first_data_row: u32) -> (u32, u32) {
    if sh.merges.is_empty() {
        return (row, col);
    }
    if let Some((mr1, mc1, mr2, mc2)) = sh.merges.at(row, col)
        && mr2 > mr1
        && mc1 == mc2
        && mr1 >= first_data_row
    {
        return (mr1, mc1);
    }
    (row, col)
}

/// 与 `lookup_fill` 完全一致的编号/键值排序权重（用于自动推荐汇总分组列）。
fn key_rank(title: &str, mostly_numeric: bool, mostly_date: bool) -> u8 {
    const IDS: [&str; 12] = [
        "身份证", "工号", "编号", "编码", "代码", "学号", "账号", "帐号", "卡号", "单号", "条码",
        "订单",
    ];
    const NAMES: [&str; 8] = ["姓名", "名称", "部门", "客户", "品类", "类别", "地区", "商品"];
    let t = title_key(title);
    if IDS.iter().any(|w| t.contains(w)) || t == "sku" || t.ends_with("id") || t.ends_with("code") {
        0
    } else if NAMES.iter().any(|w| t.contains(w)) || t.ends_with("name") {
        1
    } else if !mostly_numeric && !mostly_date {
        2
    } else {
        3
    }
}

/// 单个单元格的 `lookup_fill` 兼容键编码：
/// - 文本去首尾空白、不区分大小写；
/// - 文本 `"1001"` 与数字 `1001` 互认；
/// - `"001"` 保持文本，不与数字 `1` 混淆；
/// - 16 位以上长数字不与文本互认，避免浮点精度丢失导致误配。
fn encode_agg_key_part(out: &mut String, value: &Value) -> Result<bool, ()> {
    use std::fmt::Write;
    match value {
        Value::Text(t) => {
            let trimmed = t.trim();
            if trimmed.is_empty() {
                out.push('E');
                out.push('\u{1}');
                return Ok(false);
            }
            out.push('T');
            out.extend(trimmed.chars().flat_map(char::to_lowercase));
            out.push('\u{1}');
            Ok(true)
        }
        Value::Number(n) if *n == 0.0 => {
            out.push_str("T0\u{1}");
            Ok(true)
        }
        Value::Number(n) if n.is_finite() && n.abs() < 1e15 => {
            let _ = write!(out, "T{n}\u{1}");
            Ok(true)
        }
        Value::Number(n) => {
            let _ = write!(out, "N{:x}\u{1}", n.to_bits());
            Ok(true)
        }
        Value::Bool(b) => {
            out.push_str(if *b { "B1\u{1}" } else { "B0\u{1}" });
            Ok(true)
        }
        Value::Empty => {
            out.push('E');
            out.push('\u{1}');
            Ok(false)
        }
        Value::Error(_) => Err(()),
    }
}

/// 把一张表的列信息归一化为 `(src_col, header_key, display_title, is_date, is_mostly_numeric)`。
/// 同表内若出现重名表头，按出现序号追加 ` (2)` / ` (3)` 与对应重名键，避免误覆盖或报错。
fn extract_named_columns(
    sh: &Sheet,
    styles: &StyleTable,
    sys: DateSystem,
    layout: &SplitLayout,
) -> Vec<(u32, String, String, bool, bool)> {
    let cols: Vec<SplitColumn> = split_columns(sh, styles, sys, layout);
    let first = layout.first_data_row();
    let mut occ: HashMap<String, usize> = HashMap::new();
    let mut out = Vec::with_capacity(cols.len());
    for c in cols {
        let base_title = if c.title.trim().is_empty() {
            format!("{}列", col_label(c.col))
        } else {
            c.title.trim().to_owned()
        };
        let base_key = {
            let k = title_key(&base_title);
            if k.is_empty() {
                format!("__col_{}", c.col)
            } else {
                k
            }
        };
        let n = occ.entry(base_key.clone()).or_insert(0);
        *n += 1;
        let (header_key, title) = if *n == 1 {
            (base_key, base_title)
        } else {
            (format!("{base_key}\u{2}{n}"), format!("{base_title} ({n})"))
        };

        // 采样前 20 个非空单元格判断是否为数值列（排除日历日期格式）
        let (mut seen, mut numeric) = (0usize, 0usize);
        if first <= layout.rows.1 {
            for (p, view) in sh.iter_rect_views((first, c.col, layout.rows.1, c.col)) {
                if view_is_blank(&view) {
                    continue;
                }
                seen += 1;
                let style = sh.style_of(p.row, c.col);
                let is_num = if view.as_f64().is_some() {
                    !is_calendar_format(&styles.get(style).format)
                } else {
                    view.as_str().is_some_and(|s| parse_numeric_text(s).is_some())
                };
                if is_num {
                    numeric += 1;
                }
                if seen >= 20 {
                    break;
                }
            }
        }
        let mostly_numeric = !c.date && numeric > 0 && numeric * 2 >= seen;
        out.push((c.col, header_key, title, c.date, mostly_numeric));
    }
    out
}

/// 尝试将纯数字文本解析为有限 `f64`（排除带前导零的编码如 `"001"`，避免误将编号当金额；
/// 千分位位置不对的 `"12,34"` 也不算数字）。
fn parse_numeric_text(raw: &str) -> Option<f64> {
    let s = raw.trim();
    if s.is_empty() || s.len() > 32 {
        return None;
    }
    let unsigned = s.strip_prefix(['+', '-']).unwrap_or(s);
    if unsigned.len() >= 2 && unsigned.starts_with('0') && !unsigned.starts_with("0.") {
        return None;
    }
    let n = crate::input_parse::strip_digit_groups(s)?.parse::<f64>().ok()?;
    n.is_finite().then_some(n)
}

/// 除了逗号位置不对，其余都像数字的文本。这类内容猜不准原意，汇总时跳过并提示用户核对。
fn has_misplaced_commas(raw: &str) -> bool {
    let s = raw.trim();
    let core = s.strip_suffix('%').unwrap_or(s);
    s.len() <= 32
        && crate::input_parse::strip_digit_groups(core).is_none()
        && core.replace(',', "").parse::<f64>().is_ok_and(f64::is_finite)
}

/// 计算单行数据指纹（128 位双种子哈希，排除来源列），用于高效去重预览和快速初筛。
fn row_fingerprint_128<S: AsRef<str>>(values: &[(u32, Value, Option<S>, Option<u32>)]) -> [u64; 2] {
    struct Hasher128(u64, u64);
    impl Hasher128 {
        fn mix(&mut self, v: u64) {
            const K1: u64 = 0x517c_c1b7_2722_0a95;
            const K2: u64 = 0x9e37_79b9_7f4a_7c15;
            self.0 = (self.0.rotate_left(7) ^ v).wrapping_mul(K1);
            self.1 = (self.1.rotate_right(11) ^ v.wrapping_add(K2)).wrapping_mul(K2);
        }
        fn mix_bytes(&mut self, bytes: &[u8]) {
            self.mix(bytes.len() as u64);
            let mut chunks = bytes.chunks_exact(8);
            for c in &mut chunks {
                self.mix(u64::from_ne_bytes(c.try_into().unwrap()));
            }
            let rem = chunks.remainder();
            if !rem.is_empty() {
                let mut tail = 0u64;
                for &b in rem {
                    tail = (tail << 8) | u64::from(b);
                }
                self.mix(tail);
            }
        }
    }
    let mut h = Hasher128(0xcbf2_9ce4_8422_2325, 0x8422_2325_cbf2_9ce4);
    for (col, val, img_formula, native_id) in values {
        if matches!(val, Value::Empty) && img_formula.is_none() {
            continue;
        }
        h.mix(u64::from(*col));
        match val {
            Value::Empty => h.mix(0),
            Value::Text(s) => {
                h.mix(1);
                h.mix_bytes(s.as_bytes());
            }
            Value::Number(n) => {
                h.mix(2);
                let bits = if *n == 0.0 { 0.0f64.to_bits() } else { n.to_bits() };
                h.mix(bits);
            }
            Value::Bool(b) => {
                h.mix(3);
                h.mix(u64::from(*b));
            }
            Value::Error(e) => {
                h.mix(4);
                h.mix_bytes(e.text().as_bytes());
            }
        }
        if let Some(f) = img_formula {
            h.mix(5);
            h.mix_bytes(f.as_ref().as_bytes());
        }
        if let Some(id) = native_id {
            h.mix(6);
            h.mix(u64::from(*id));
        }
    }
    h.0 ^= h.0 >> 33;
    h.1 ^= h.1 >> 33;
    [h.0, h.1]
}

fn cell_equals_for_dedup(a: Option<Cow<'_, Cell>>, b_val: &Value, b_img: Option<&str>) -> bool {
    match a {
        None => matches!(b_val, Value::Empty) && b_img.is_none(),
        Some(ca) => {
            let val_eq = match (&ca.value, b_val) {
                (Value::Number(x), Value::Number(y)) => {
                    (*x == 0.0 && *y == 0.0) || x.to_bits() == y.to_bits()
                }
                (x, y) => x == y,
            };
            let fa = ca.formula.as_deref().filter(|f| is_image_formula(f));
            val_eq && fa == b_img
        }
    }
}

/// 跨工作簿复制单个单元格的内容（转换日期、仅保留冻结图片公式）、样式与富文本。
#[allow(clippy::too_many_arguments)]
fn copy_snapshot_cell(
    src: &Sheet,
    from: (u32, u32),
    target: &mut Sheet,
    to: (u32, u32),
    style_cache: &mut HashMap<u16, u16>,
    src_styles: &StyleTable,
    dst_styles: &mut StyleTable,
    epochs: (DateSystem, DateSystem),
) {
    let (r, c) = from;
    let sid = src.style_of(r, c);
    if let Some(cell) = src.get(r, c) {
        let value = normalize_date_value(cell.value.clone(), sid, src_styles, epochs.0, epochs.1);
        let formula = cell.formula.clone().filter(|f| is_image_formula(f));
        if !matches!(value, Value::Empty) || formula.is_some() {
            target.set(to.0, to.1, Cell { value, formula });
        }
        if let Some(runs) = src.rich.get(&from) {
            target.rich.insert(to, runs.clone());
            target.rich_dirty = true;
        }
    }
    if sid != 0 {
        let new_id = *style_cache
            .entry(sid)
            .or_insert_with(|| dst_styles.copy_from(src_styles, sid));
        target.set_style(to.0, to.1, new_id);
    }
}

fn header_banner_style(styles: &mut StyleTable) -> u16 {
    styles.intern(CellStyle {
        bold: true,
        fill: Some([241, 245, 249]),
        ..Default::default()
    })
}

fn bold_total_style(styles: &mut StyleTable, base_fmt: &str) -> u16 {
    styles.intern(CellStyle {
        bold: true,
        format: base_fmt.to_owned(),
        fill: Some([248, 250, 252]),
        ..Default::default()
    })
}

fn first_header_row_text(sh: &Sheet, styles: &StyleTable, sys: DateSystem, row: u32, col: u32) -> String {
    let (r, c) = anchor(sh, row, col);
    format_cell_display(sh, styles, sys, r, c)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

// ---------------------------------------------------------------------------
// 公共预览入口
// ---------------------------------------------------------------------------

/// 在后台快照上计算合并预览（不生成最终大表，快速给出行列估算、列名、跳过统计与告警）。
pub fn preview_on_snapshot(
    snapshot: MergeSnapshot,
    opts: &MergeOptions,
    ctl: &SplitControl,
) -> Result<MergePreview> {
    let (cur_book, cur_title, cur_stem, cur_ids, ext_books) = snapshot.settle(ctl)?;
    let sources = collect_snapshot_sources(
        &cur_book,
        &cur_title,
        &cur_stem,
        &cur_ids,
        &ext_books,
        &opts.sheet_name_filter,
    );
    preview_sources(&sources, cur_book.date_system, opts, ctl)
}

/// 直接基于源表切片计算合并预览（便于核心单测）。
pub fn preview_sources(
    sources: &[MergeSource<'_>],
    dest_epoch: DateSystem,
    opts: &MergeOptions,
    ctl: &SplitControl,
) -> Result<MergePreview> {
    ensure!(!sources.is_empty(), "请至少选择一张源工作表");
    ensure!(!ctl.is_cancelled(), "已取消合并");

    match opts.mode {
        MergeMode::CombineAsSheets => preview_combine_as_sheets(sources, opts, ctl),
        MergeMode::ByColumnPosition => preview_by_position(sources, dest_epoch, opts, ctl),
        MergeMode::ByHeaderName => preview_by_header(sources, dest_epoch, opts, ctl),
        MergeMode::AggregateByKey => preview_aggregate(sources, dest_epoch, opts, ctl),
    }
}

fn check_sheet_projection(src: &MergeSource<'_>, ctl: &SplitControl) -> Result<()> {
    let sh = &src.book.sheets[src.sheet_index];
    ensure!(!sh.charts.iter().any(|c| matches!(c.kind,crate::charts::ChartKind::Unknown)),
        "「{} / {}」含不能跨簿重建的图表，请先处理原图表。未合并", src.book_label,sh.name);
    let mut literals = HashSet::new();
    for (i,(at,v)) in sh.formula_cells().enumerate() {
        if i % 4096 == 0 { ensure!(!ctl.is_cancelled(),"已取消合并"); }
        let Some(f) = v.formula_cow() else { continue; };
        literals.clear();
        crate::cell_images::referenced_ids(&f,at.row,at.col,&mut literals);
        if let Some(id) = literals.iter().find(|id| !src.book.cell_images.contains_key(*id)) {
            anyhow::bail!("「{} / {}」格内图片 {id} 缺少来源，未合并",src.book_label,sh.name);
        }
    }
    Ok(())
}

fn preview_combine_as_sheets(
    sources: &[MergeSource<'_>],
    opts: &MergeOptions,
    ctl: &SplitControl,
) -> Result<MergePreview> {
    let mut preview = MergePreview::default();
    for src in sources {
        ensure!(!ctl.is_cancelled(), "已取消合并");
        check_sheet_projection(src,ctl)?;
        let sh = &src.book.sheets[src.sheet_index];
        let (rows, cols) = match sh.used_bounds() {
            Some((r1, c1, r2, c2)) => ((r2 - r1 + 1) as usize, (c2 - c1 + 1) as usize),
            None => (0, 0),
        };
        if preview.snapshot_example.is_none() && sh.has_formulas() {
            // As in execution, examine the original name scope, not the destination book.
            for (i, (at, view)) in sh.formula_cells().enumerate() {
                if i % 4096 == 0 {
                    ensure!(!ctl.is_cancelled(), "已取消合并");
                }
                let Some(f) = view.formula_cow() else { continue };
                if is_image_formula(&f) { continue; }
                if let Some(missing) = foreign_input(
                    &f, src.book, src.sheet_index, Some((at.row, at.col)), str::to_owned,
                ) {
                    let mut value = crate::formula::SnapshotExample::row(sh, at, &f, None);
                    value.address = format!("{} / {}", src.book_label, value.address);
                    value.missing = (!missing.is_empty()).then_some(missing);
                    preview.snapshot_example = Some(value);
                    break;
                }
            }
        }
        let cell_count = sh.cells.len().max(sh.styles.len());
        preview.source_tables += 1;
        preview.output_sheets += 1;
        preview.estimated_rows = preview.estimated_rows.saturating_add(rows);
        preview.estimated_cols = preview.estimated_cols.max(cols);
        preview.estimated_cells = preview.estimated_cells.saturating_add(cell_count);
        preview.table_summaries.push(TableSummary {
            book_label: src.book_label.clone(),
            sheet_name: sh.name.clone(),
            header_row_1based: None,
            data_rows: rows,
        });
    }
    if preview.output_sheets > MAX_SHEETS {
        preview.warnings.push(format!(
            "共选了 {} 张工作表，超过单次 {MAX_SHEETS} 张上限",
            preview.output_sheets
        ));
    }
    if opts.sheet_name_prefix && sources.iter().any(|s| s.book_stem.chars().count() > 20) {
        preview.warnings.push("部分工作簿文件名较长，带前缀的表名将按 31 字符安全截断去重".into());
    }
    Ok(preview)
}

fn preview_by_position(
    sources: &[MergeSource<'_>],
    dest_epoch: DateSystem,
    opts: &MergeOptions,
    ctl: &SplitControl,
) -> Result<MergePreview> {
    let mut preview = MergePreview::default();
    let mut layouts = Vec::with_capacity(sources.len());
    let mut min_c1 = u32::MAX;
    let mut max_c2 = 0u32;

    for src in sources {
        ensure!(!ctl.is_cancelled(), "已取消合并");
        let sh = &src.book.sheets[src.sheet_index];
        let Some(layout) = resolve_layout(sh, opts.mode, opts.header_mode) else {
            preview.skipped_empty_sheets += 1;
            continue;
        };
        min_c1 = min_c1.min(layout.cols.0);
        max_c2 = max_c2.max(layout.cols.1);
        layouts.push((src, layout));
    }
    if layouts.is_empty() {
        bail!("所选工作表均为空表");
    }

    let data_cols = (max_c2 - min_c1 + 1) as usize;
    let src_offset = if opts.include_source_cols { 2 } else { 0 };
    let total_cols = data_cols + src_offset;
    ensure!(total_cols <= MAX_COLS as usize, "合并后的列数超过 {MAX_COLS} 上限");

    // 列预览标题取第一张带表头源表的对应列
    let first_header_src = layouts.iter().find(|(_, l)| l.header.is_some());
    for rel in 0..data_cols {
        let abs_col = min_c1 + rel as u32;
        let title = first_header_src
            .and_then(|(s, l)| {
                let h = l.header?;
                let sh = &s.book.sheets[s.sheet_index];
                let t = first_header_row_text(sh, &s.book.styles, s.book.date_system, h, abs_col);
                (!t.is_empty()).then_some(t)
            })
            .unwrap_or_else(|| format!("{}列", col_label(abs_col)));
        preview.columns.push(DetectedColumn {
            header_key: format!("pos_{rel}"),
            title,
            sheet_count: layouts.len(),
            mostly_numeric: false,
            mostly_date: false,
            key_rank: 2,
        });
    }

    let mut seen_hashes: HashSet<[u64; 2]> = HashSet::new();
    let mut native = NativeProjection::default();
    let mut photos = Assets::new();
    let mut non_empty_cells = 0usize;
    for (src, layout) in layouts {
        let sh = image_value_sheet(src.book, src.sheet_index, &mut photos);
        let mut row_buf: Vec<(u32, Value, Option<&str>, Option<u32>)> = Vec::new();
        let scanned = scan_data_rows(&sh, &layout, opts.skip_totals, opts.visible_only, ctl)?;
        preview.skipped_totals += scanned.skipped_totals;
        preview.skipped_hidden += scanned.skipped_hidden;
        if scanned.rows.is_empty() {
            preview.skipped_empty_sheets += 1;
            continue;
        }
        let first_data = layout.first_data_row();
        let mut kept = 0usize;
        for (idx, &row) in scanned.rows.iter().enumerate() {
            if idx % CHECK_ROWS == 0 {
                ensure!(!ctl.is_cancelled(), "已取消合并");
            }
            if opts.deduplicate_rows {
                row_buf.clear();
                for col in layout.cols.0..=layout.cols.1 {
                    if (col - layout.cols.0) % 1024 == 1023 {
                        ensure!(!ctl.is_cancelled(), "已取消合并");
                    }
                    #[cfg(test)]
                    crate::capacity::expansion_cost::add("merge.signature", 1);
                    let (ar, ac) = vertical_merge_anchor(&sh, row, col, first_data);
                    let sid = sh.style_of(ar, ac);
                    let val = normalize_date_value(
                        sh.value(ar, ac),
                        sid,
                        &src.book.styles,
                        src.book.date_system,
                        dest_epoch,
                    );
                    let img = sh.formula_of(ar, ac).filter(|f| is_image_formula(f));
                    if !matches!(val, Value::Empty) || img.is_some() {
                        row_buf.push((col - min_c1, val, img, native.at(src.book, &sh, ar, ac)?));
                    }
                }
                if !seen_hashes.insert(row_fingerprint_128(&row_buf)) {
                    preview.skipped_duplicates += 1;
                    continue;
                }
            }
            kept += 1;
        }
        preview.source_tables += 1;
        preview.estimated_rows += kept;
        non_empty_cells = non_empty_cells.saturating_add(kept.saturating_mul(total_cols));
        preview.table_summaries.push(TableSummary {
            book_label: src.book_label.clone(),
            sheet_name: sh.name.clone(),
            header_row_1based: layout.header.map(|h| h + 1),
            data_rows: kept,
        });
    }
    ensure!(preview.estimated_rows > 0, "所选工作表没有可合并的数据行");
    let has_header = opts.header_mode != HeaderMode::NoHeader;
    let total_out_rows = preview.estimated_rows + usize::from(has_header);
    ensure!(total_out_rows <= MAX_ROWS as usize, "合并后的行数超过 {MAX_ROWS} 上限");
    preview.output_sheets = 1;
    preview.estimated_cols = total_cols;
    preview.estimated_cells = non_empty_cells + if has_header { total_cols } else { 0 };
    Ok(preview)
}

fn preview_by_header(
    sources: &[MergeSource<'_>],
    dest_epoch: DateSystem,
    opts: &MergeOptions,
    ctl: &SplitControl,
) -> Result<MergePreview> {
    let mut preview = MergePreview::default();
    let mut col_map: HashMap<String, usize> = HashMap::new();
    let mut seen_hashes: HashSet<[u64; 2]> = HashSet::new();
    let mut native = NativeProjection::default();
    let mut photos = Assets::new();

    for src in sources {
        ensure!(!ctl.is_cancelled(), "已取消合并");
        let sh = &src.book.sheets[src.sheet_index];
        let Some(layout) = resolve_layout(sh, opts.mode, opts.header_mode) else {
            preview.skipped_empty_sheets += 1;
            continue;
        };
        let cols = extract_named_columns(sh, &src.book.styles, src.book.date_system, &layout);
        if cols.is_empty() {
            preview.skipped_empty_sheets += 1;
            continue;
        }
        let sh = image_value_sheet(src.book, src.sheet_index, &mut photos);
        let mut row_buf: Vec<(u32, Value, Option<&str>, Option<u32>)> = Vec::new();
        let scanned = scan_data_rows(&sh, &layout, opts.skip_totals, opts.visible_only, ctl)?;
        preview.skipped_totals += scanned.skipped_totals;
        preview.skipped_hidden += scanned.skipped_hidden;
        if scanned.rows.is_empty() {
            preview.skipped_empty_sheets += 1;
            continue;
        }

        let mut projected: Vec<(u32, u32)> = Vec::with_capacity(cols.len());
        for (src_col, key, title, is_date, is_num) in cols {
            let idx = *col_map.entry(key.clone()).or_insert_with(|| {
                let idx = preview.columns.len();
                preview.columns.push(DetectedColumn {
                    header_key: key,
                    title: title.clone(),
                    sheet_count: 0,
                    mostly_numeric: is_num,
                    mostly_date: is_date,
                    key_rank: key_rank(&title, is_num, is_date),
                });
                idx
            });
            preview.columns[idx].sheet_count += 1;
            preview.columns[idx].mostly_numeric |= is_num;
            preview.columns[idx].mostly_date |= is_date;
            projected.push((src_col, idx as u32));
        }

        let first_data = layout.first_data_row();
        let mut kept = 0usize;
        for (idx, &row) in scanned.rows.iter().enumerate() {
            if idx % CHECK_ROWS == 0 {
                ensure!(!ctl.is_cancelled(), "已取消合并");
            }
            if opts.deduplicate_rows {
                row_buf.clear();
                for &(sc, dc) in &projected {
                    let (ar, ac) = vertical_merge_anchor(&sh, row, sc, first_data);
                    let sid = sh.style_of(ar, ac);
                    let val = normalize_date_value(
                        sh.value(ar, ac),
                        sid,
                        &src.book.styles,
                        src.book.date_system,
                        dest_epoch,
                    );
                    let img = sh.formula_of(ar, ac).filter(|f| is_image_formula(f));
                    if !matches!(val, Value::Empty) || img.is_some() {
                        row_buf.push((dc, val, img, native.at(src.book, &sh, ar, ac)?));
                    }
                }
                row_buf.sort_unstable_by_key(|item| item.0);
                if !seen_hashes.insert(row_fingerprint_128(&row_buf)) {
                    preview.skipped_duplicates += 1;
                    continue;
                }
            }
            kept += 1;
        }
        preview.source_tables += 1;
        preview.estimated_rows += kept;
        preview.table_summaries.push(TableSummary {
            book_label: src.book_label.clone(),
            sheet_name: sh.name.clone(),
            header_row_1based: layout.header.map(|h| h + 1),
            data_rows: kept,
        });
    }
    ensure!(preview.estimated_rows > 0, "所选工作表没有可合并的数据行");
    let src_offset = if opts.include_source_cols { 2 } else { 0 };
    let total_cols = preview.columns.len() + src_offset;
    ensure!(total_cols <= MAX_COLS as usize, "合并后的字段数超过 {MAX_COLS} 上限");
    ensure!(
        preview.estimated_rows + 1 <= MAX_ROWS as usize,
        "合并后的记录数超过 {MAX_ROWS} 行上限"
    );
    preview.output_sheets = 1;
    preview.estimated_cols = total_cols;
    preview.estimated_cells = (preview.estimated_rows + 1).saturating_mul(total_cols);
    Ok(preview)
}

fn resolve_agg_plan_columns(
    detected: &[DetectedColumn],
    opts: &MergeOptions,
) -> (Vec<String>, Vec<AggregateColumnSpec>) {
    let known: HashSet<&str> = detected.iter().map(|c| c.header_key.as_str()).collect();
    let match_key = |raw: &str| -> Option<String> {
        if known.contains(raw) {
            return Some(raw.to_owned());
        }
        let norm = title_key(raw);
        known.contains(norm.as_str()).then_some(norm)
    };
    let mut keys: Vec<String> = Vec::new();
    for raw in &opts.agg_key_columns {
        if keys.len() >= MAX_AGG_KEYS {
            break;
        }
        if let Some(k) = match_key(raw)
            && !keys.contains(&k)
        {
            keys.push(k);
        }
    }
    if keys.is_empty()
        && let Some(best) = detected
            .iter()
            .enumerate()
            .min_by_key(|(i, c)| (c.key_rank, *i))
            .map(|(_, c)| c.header_key.clone())
    {
        keys.push(best);
    }
    let key_set: HashSet<&str> = keys.iter().map(String::as_str).collect();
    let mut vals: Vec<AggregateColumnSpec> = opts
        .agg_value_columns
        .iter()
        .filter_map(|v| {
            let k = match_key(&v.header_key)?;
            (!key_set.contains(k.as_str())).then(|| AggregateColumnSpec {
                header_key: k,
                title: v.title.clone(),
                func: v.func,
            })
        })
        .collect();
    if vals.is_empty() {
        for c in detected {
            if c.mostly_numeric && !key_set.contains(c.header_key.as_str()) {
                vals.push(AggregateColumnSpec {
                    header_key: c.header_key.clone(),
                    title: c.title.clone(),
                    func: opts.agg_default_func,
                });
            }
        }
        // 若所有列都不是纯数值且用户选了计数，退回到所有非关键列
        if vals.is_empty() && opts.agg_default_func == AggregateFunc::Count {
            for c in detected {
                if !key_set.contains(c.header_key.as_str()) {
                    vals.push(AggregateColumnSpec {
                        header_key: c.header_key.clone(),
                        title: c.title.clone(),
                        func: AggregateFunc::Count,
                    });
                }
            }
        }
    }
    (keys, vals)
}

fn preview_aggregate(
    sources: &[MergeSource<'_>],
    dest_epoch: DateSystem,
    opts: &MergeOptions,
    ctl: &SplitControl,
) -> Result<MergePreview> {
    let mut preview = MergePreview::default();
    let mut col_map: HashMap<String, usize> = HashMap::new();
    let mut prepared = Vec::new();

    for src in sources {
        ensure!(!ctl.is_cancelled(), "已取消合并");
        let sh = &src.book.sheets[src.sheet_index];
        let Some(layout) = resolve_layout(sh, opts.mode, opts.header_mode) else {
            preview.skipped_empty_sheets += 1;
            continue;
        };
        let cols = extract_named_columns(sh, &src.book.styles, src.book.date_system, &layout);
        if cols.is_empty() {
            preview.skipped_empty_sheets += 1;
            continue;
        }
        let scanned = scan_data_rows(sh, &layout, opts.skip_totals, opts.visible_only, ctl)?;
        preview.skipped_totals += scanned.skipped_totals;
        preview.skipped_hidden += scanned.skipped_hidden;
        if scanned.rows.is_empty() {
            preview.skipped_empty_sheets += 1;
            continue;
        }
        let mut sheet_cols: HashMap<String, u32> = HashMap::new();
        for (src_col, key, title, is_date, is_num) in cols {
            sheet_cols.insert(key.clone(), src_col);
            let idx = *col_map.entry(key.clone()).or_insert_with(|| {
                let idx = preview.columns.len();
                preview.columns.push(DetectedColumn {
                    header_key: key,
                    title: title.clone(),
                    sheet_count: 0,
                    mostly_numeric: is_num,
                    mostly_date: is_date,
                    key_rank: key_rank(&title, is_num, is_date),
                });
                idx
            });
            preview.columns[idx].sheet_count += 1;
            preview.columns[idx].mostly_numeric |= is_num;
            preview.columns[idx].mostly_date |= is_date;
        }
        preview.source_tables += 1;
        preview.table_summaries.push(TableSummary {
            book_label: src.book_label.clone(),
            sheet_name: sh.name.clone(),
            header_row_1based: layout.header.map(|h| h + 1),
            data_rows: scanned.rows.len(),
        });
        prepared.push((src, scanned.rows, sheet_cols));
    }
    ensure!(!prepared.is_empty(), "所选工作表没有可汇总的数据行");

    let (key_cols, val_cols) = resolve_agg_plan_columns(&preview.columns, opts);
    preview.suggested_agg_keys = key_cols.clone();
    ensure!(!key_cols.is_empty(), "请至少选择一个分组关键列");
    ensure!(!val_cols.is_empty(), "请至少选择一个数值汇总列");

    let mut groups: HashSet<String> = HashSet::new();
    let mut key_buf = String::new();
    for (src, rows, sheet_cols) in prepared {
        let sh = &src.book.sheets[src.sheet_index];
        let key_indices: Vec<Option<u32>> =
            key_cols.iter().map(|k| sheet_cols.get(k).copied()).collect();
        if key_indices.iter().all(Option::is_none) {
            preview.warnings.push(format!(
                "「{} / {}」不含所选分组列，已跳过",
                src.book_label, sh.name
            ));
            continue;
        }
        for (idx, &row) in rows.iter().enumerate() {
            if idx % CHECK_ROWS == 0 {
                ensure!(!ctl.is_cancelled(), "已取消合并");
            }
            key_buf.clear();
            let mut any_non_blank = false;
            let mut bad = false;
            for &opt_col in &key_indices {
                let val = match opt_col {
                    Some(c) => {
                        let (ar, ac) = anchor(sh, row, c);
                        let sid = sh.style_of(ar, ac);
                        normalize_date_value(
                            sh.value(ar, ac),
                            sid,
                            &src.book.styles,
                            src.book.date_system,
                            dest_epoch,
                        )
                    }
                    None => Value::Empty,
                };
                match encode_agg_key_part(&mut key_buf, &val) {
                    Ok(non_blank) => any_non_blank |= non_blank,
                    Err(()) => {
                        bad = true;
                        break;
                    }
                }
            }
            if bad || !any_non_blank {
                preview.skipped_blank_keys += 1;
                continue;
            }
            if !groups.contains(&key_buf) {
                ensure!(
                    groups.len() < MAX_AGG_GROUPS,
                    "分组数超过 {MAX_AGG_GROUPS} 上限，请检查分组列是否选错"
                );
                check_aggregate_layout(groups.len() + 1, key_cols.len(), val_cols.len(), opts.include_grand_total)?;
                groups.insert(key_buf.clone());
            }
        }
    }
    ensure!(!groups.is_empty(), "所选分组列全为空，没有可汇总的记录");
    let out_cols = key_cols.len() + val_cols.len();
    let out_rows = groups.len() + 1 + usize::from(opts.include_grand_total);
    ensure!(out_cols <= MAX_COLS as usize, "汇总列数超过 {MAX_COLS} 上限");
    ensure!(out_rows <= MAX_ROWS as usize, "汇总行数超过 {MAX_ROWS} 上限");
    preview.output_sheets = 1;
    preview.estimated_rows = groups.len();
    preview.estimated_cols = out_cols;
    preview.estimated_cells = out_rows.saturating_mul(out_cols);
    Ok(preview)
}

// ---------------------------------------------------------------------------
// 公共执行入口
// ---------------------------------------------------------------------------

/// 在后台快照上执行合并，返回可落盘到当前工作簿或独立新工作簿的 [`MergeResult`]。
pub fn execute_on_snapshot(
    snapshot: MergeSnapshot,
    opts: &MergeOptions,
    ctl: &SplitControl,
    progress: Option<&MergeProgress>,
) -> Result<MergeResult> {
    let (cur_book, cur_title, cur_stem, cur_ids, ext_books) = snapshot.settle(ctl)?;
    let sources = collect_snapshot_sources(
        &cur_book,
        &cur_title,
        &cur_stem,
        &cur_ids,
        &ext_books,
        &opts.sheet_name_filter,
    );
    let initial_styles = match opts.target {
        MergeTarget::CurrentWorkbook => cur_book.styles.clone(),
        MergeTarget::NewWorkbook => StyleTable::new(),
    };
    let initial_assets = match opts.target {
        MergeTarget::CurrentWorkbook => cur_book.cell_images.clone(),
        MergeTarget::NewWorkbook => Assets::new(),
    };
    let existing_names: HashSet<String> = match opts.target {
        MergeTarget::CurrentWorkbook => cur_book
            .sheets
            .iter()
            .map(|s| s.name.to_lowercase())
            .collect(),
        MergeTarget::NewWorkbook => HashSet::new(),
    };
    let existing_tables: HashSet<String> = match opts.target {
        MergeTarget::CurrentWorkbook => crate::sheet_ops::used_table_names(&cur_book),
        MergeTarget::NewWorkbook => HashSet::new(),
    };
    execute_sources_with_base(
        &sources,
        initial_styles,
        initial_assets,
        cur_book.date_system,
        existing_names,
        existing_tables,
        opts,
        ctl,
        progress,
    )
}

/// 直接基于源表切片执行合并（便于核心单测）。
pub fn execute_sources(
    sources: &[MergeSource<'_>],
    dest_epoch: DateSystem,
    opts: &MergeOptions,
    ctl: &SplitControl,
) -> Result<MergeResult> {
    execute_sources_with_base(
        sources,
        StyleTable::new(),
        Assets::new(),
        dest_epoch,
        HashSet::new(),
        HashSet::new(),
        opts,
        ctl,
        None,
    )
}

fn compute_merge_security(
    sources: &[MergeSource<'_>],
) -> (Option<crate::crypto::EncryptionSettings>, bool) {
    let mut single_enc: Option<crate::crypto::EncryptionSettings> = None;
    let mut multiple_or_unknown = false;
    for src in sources {
        if let Some(enc) = src.book.encryption.as_ref().filter(|e| !e.is_default()) {
            match &single_enc {
                None => single_enc = Some(enc.clone()),
                Some(prev) if prev.password != enc.password => {
                    multiple_or_unknown = true;
                }
                Some(_) => {}
            }
        } else if src.book.host_has_open_password {
            multiple_or_unknown = true;
        }
    }
    if multiple_or_unknown {
        (None, true)
    } else {
        (single_enc, false)
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_sources_with_base(
    sources: &[MergeSource<'_>],
    mut dest_styles: StyleTable,
    mut dest_assets: Assets,
    dest_epoch: DateSystem,
    existing_names: HashSet<String>,
    existing_tables: HashSet<String>,
    opts: &MergeOptions,
    ctl: &SplitControl,
    progress: Option<&MergeProgress>,
) -> Result<MergeResult> {
    ensure!(!sources.is_empty(), "请至少选择一张源工作表");
    ensure!(!ctl.is_cancelled(), "已取消合并");

    let (inherited_encryption, host_has_open_password) = compute_merge_security(sources);

    let mut result = match opts.mode {
        MergeMode::ByHeaderName => execute_by_header(
            sources,
            &mut dest_styles,
            &mut dest_assets,
            dest_epoch,
            existing_names,
            opts,
            ctl,
            progress,
        )
        .map(|mut r| {
            r.styles = dest_styles;
            r.images = dest_assets;
            r
        }),
        MergeMode::ByColumnPosition => execute_by_position(
            sources,
            &mut dest_styles,
            &mut dest_assets,
            dest_epoch,
            existing_names,
            opts,
            ctl,
            progress,
        )
        .map(|mut r| {
            r.styles = dest_styles;
            r.images = dest_assets;
            r
        }),
        MergeMode::AggregateByKey => execute_aggregate(
            sources,
            &mut dest_styles,
            dest_epoch,
            existing_names,
            opts,
            ctl,
            progress,
        )
        .map(|mut r| {
            r.styles = dest_styles;
            r.images = Assets::new();
            r
        }),
        MergeMode::CombineAsSheets => execute_combine_as_sheets(
            sources,
            &mut dest_styles,
            &mut dest_assets,
            dest_epoch,
            existing_names,
            existing_tables,
            opts,
            ctl,
            progress,
        )
        .map(|mut r| {
            r.styles = dest_styles;
            r.images = dest_assets;
            r
        }),
    }?;
    result.inherited_encryption = inherited_encryption;
    result.host_has_open_password = host_has_open_password;
    Ok(result)
}

/// 将 [`MergeResult`] 封装为独立的新工作簿（主题色转为实色、仅保留引用到的图片资产，并传播打开密码策略）。
pub fn build_detached_workbook(
    result: MergeResult,
    date_system: DateSystem,
    draft_title: String,
) -> Workbook {
    let mut carrier = Workbook::new_blank();
    carrier.date_system = date_system;
    carrier.encryption = result.inherited_encryption;
    carrier.host_has_open_password = result.host_has_open_password;
    carrier.styles = result.styles;
    carrier.cell_images = result.images;
    let mut out = sheet_split::detached_workbook(&carrier, result.sheets);
    out.draft_title = Some(draft_title);
    out
}

// ---------------------------------------------------------------------------
// 模式 1：按表头名称纵向合并
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn execute_by_header(
    sources: &[MergeSource<'_>],
    dest_styles: &mut StyleTable,
    dest_assets: &mut Assets,
    dest_epoch: DateSystem,
    mut taken_names: HashSet<String>,
    opts: &MergeOptions,
    ctl: &SplitControl,
    progress: Option<&MergeProgress>,
) -> Result<MergeResult> {
    if let Some(p) = progress {
        p.begin(sources.len());
    }
    let sheet_name = unique_sheet_name(opts.effective_output_sheet_name(), &mut taken_names);
    let mut out = Sheet::new_blank(sheet_name);
    let hdr_style = header_banner_style(dest_styles);
    let src_offset: u32 = if opts.include_source_cols {
        out.set(0, 0, text_cell("来源工作簿"));
        out.set(0, 1, text_cell("来源工作表"));
        out.set_style(0, 0, hdr_style);
        out.set_style(0, 1, hdr_style);
        out.cols.set(0, SOURCE_BOOK_COL_W_PX);
        out.cols.set(1, SOURCE_SHEET_COL_W_PX);
        2
    } else {
        0
    };

    let mut col_map: HashMap<String, u32> = HashMap::new();
    let mut col_widths: HashMap<u32, f32> = HashMap::new();
    let mut dedup_index: FxHashMap<u64, Vec<u32>> = Default::default();
    let mut native = NativeProjection::default();
    let mut row_sig_buf: Vec<(u32, Value, Option<String>, Option<u32>)> = Vec::new();
    let mut out_row = 1u32;
    let mut source_tables = 0usize;
    let mut skipped_totals = 0usize;
    let mut skipped_hidden = 0usize;
    let mut skipped_duplicates = 0usize;
    let mut warnings = Vec::new();

    for src in sources {
        ensure!(!ctl.is_cancelled(), "已取消合并");
        let raw_sh = &src.book.sheets[src.sheet_index];
        let Some(layout) = resolve_layout(raw_sh, opts.mode, opts.header_mode) else {
            if let Some(p) = progress {
                p.step();
            }
            continue;
        };
        let cols = extract_named_columns(raw_sh, &src.book.styles, src.book.date_system, &layout);
        // 先冻结图片再筛行：只有图片、缓存文字为空的行也算数据。
        let sh = image_value_sheet(src.book, src.sheet_index, dest_assets);
        let scanned = scan_data_rows(&sh, &layout, opts.skip_totals, opts.visible_only, ctl)?;
        skipped_totals += scanned.skipped_totals;
        skipped_hidden += scanned.skipped_hidden;
        if cols.is_empty() || scanned.rows.is_empty() {
            if let Some(p) = progress {
                p.step();
            }
            continue;
        }

        let mut style_cache: HashMap<u16, u16> = HashMap::new();
        let mut projected: Vec<(u32, u32)> = Vec::with_capacity(cols.len());

        for (src_col, key, title, _, _) in cols {
            let dc = match col_map.get(&key) {
                Some(&c) => c,
                None => {
                    let next = col_map.len() as u32 + src_offset;
                    ensure!(next < MAX_COLS, "合并后的字段数超过 {MAX_COLS} 上限");
                    col_map.insert(key, next);
                    out.set(0, next, text_cell(title));
                    // 优先沿用首个引入该列的表头样式，若无则使用默认加粗表头样式
                    let h_sid = layout
                        .header
                        .map(|h| sh.style_of(h, src_col))
                        .unwrap_or(0);
                    let mapped_h = if h_sid != 0 {
                        *style_cache
                            .entry(h_sid)
                            .or_insert_with(|| dest_styles.copy_from(&src.book.styles, h_sid))
                    } else {
                        hdr_style
                    };
                    out.set_style(0, next, mapped_h);
                    next
                }
            };
            let w = sh.cols.size(src_col);
            if w > 0.0 {
                col_widths
                    .entry(dc)
                    .and_modify(|cur| *cur = cur.max(w))
                    .or_insert(w);
            }
            projected.push((src_col, dc));
        }

        let first_data = layout.first_data_row();
        let mut wrote_any = false;
        for (idx, &r) in scanned.rows.iter().enumerate() {
            if idx % CHECK_ROWS == 0 {
                ensure!(!ctl.is_cancelled(), "已取消合并");
            }
            if opts.deduplicate_rows {
                row_sig_buf.clear();
                for &(sc, dc) in &projected {
                    let (ar, ac) = vertical_merge_anchor(&sh, r, sc, first_data);
                    let sid = sh.style_of(ar, ac);
                    if let Some(cell) = sh.get(ar, ac) {
                        let val = normalize_date_value(
                            cell.value.clone(),
                            sid,
                            &src.book.styles,
                            src.book.date_system,
                            dest_epoch,
                        );
                        let img = cell
                            .formula
                            .as_deref()
                            .filter(|f| is_image_formula(f))
                            .map(str::to_owned);
                        if !matches!(val, Value::Empty) || img.is_some() {
                            row_sig_buf.push((dc, val, img, native.at(src.book, &sh, ar, ac)?));
                        }
                    }
                }
                row_sig_buf.sort_unstable_by_key(|item| item.0);
                let hash = row_fingerprint_128(&row_sig_buf)[0];
                let mut dup = false;
                if let Some(bucket) = dedup_index.get(&hash) {
                    let max_data_col = col_map.len() as u32 + src_offset;
                    for &prev_row in bucket {
                        let mut same = true;
                        let mut sig_i = 0usize;
                        for dc in src_offset..max_data_col {
                            let (bv, bf, photo) = if sig_i < row_sig_buf.len() && row_sig_buf[sig_i].0 == dc {
                                let item = &row_sig_buf[sig_i];
                                sig_i += 1;
                                (&item.1, item.2.as_deref(), item.3)
                            } else {
                                (&Value::Empty, None, None)
                            };
                            if photo != out.rich_vm.get(&crate::CellRef::new(prev_row, dc)).copied()
                                || !cell_equals_for_dedup(out.get(prev_row, dc), bv, bf)
                            {
                                same = false;
                                break;
                            }
                        }
                        if same {
                            dup = true;
                            break;
                        }
                    }
                }
                if dup {
                    skipped_duplicates += 1;
                    continue;
                }
                dedup_index.entry(hash).or_default().push(out_row);
            }

            ensure!(out_row < MAX_ROWS, "合并后的记录超过工作表 {MAX_ROWS} 行上限");
            if opts.include_source_cols {
                out.set(out_row, 0, text_cell(&src.book_label));
                out.set(out_row, 1, text_cell(&sh.name));
            }
            for &(sc, dc) in &projected {
                let from = vertical_merge_anchor(&sh, r, sc, first_data);
                copy_snapshot_cell(
                    &sh,
                    from,
                    &mut out,
                    (out_row, dc),
                    &mut style_cache,
                    &src.book.styles,
                    dest_styles,
                    (src.book.date_system, dest_epoch),
                );
                if let Some(handle) = native.at(src.book, &sh, from.0, from.1)? {
                    native.put(&mut out, crate::CellRef::new(out_row, dc), handle);
                }
            }
            out_row += 1;
            wrote_any = true;
        }
        if wrote_any {
            source_tables += 1;
        }
        if let Some(p) = progress {
            p.step();
        }
    }
    ensure!(out_row > 1, "所选工作表没有可合并的数据行");

    for (col, w) in col_widths {
        out.cols
            .set(col, w.clamp(MIN_MERGED_COL_W_PX, MAX_MERGED_COL_W_PX));
    }
    out.freeze = Some((1, 0));
    out.freeze_dirty = true;
    out.edited = true;
    out.styles_dirty = true;
    out.layout_dirty = true;

    if skipped_duplicates > 0 {
        warnings.push(format!("已去除 {skipped_duplicates} 行完全重复记录"));
    }
    Ok(MergeResult {
        sheets: vec![out],
        styles: StyleTable::new(),
        images: Assets::new(),
        source_tables,
        total_rows: (out_row - 1) as usize,
        skipped_totals,
        skipped_hidden,
        skipped_duplicates,
        warnings,
        inherited_encryption: None,
        host_has_open_password: false,
    })
}

// ---------------------------------------------------------------------------
// 模式 2：按列位置纵向合并
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn execute_by_position(
    sources: &[MergeSource<'_>],
    dest_styles: &mut StyleTable,
    dest_assets: &mut Assets,
    dest_epoch: DateSystem,
    mut taken_names: HashSet<String>,
    opts: &MergeOptions,
    ctl: &SplitControl,
    progress: Option<&MergeProgress>,
) -> Result<MergeResult> {
    let mut layouts = Vec::with_capacity(sources.len());
    let mut min_c1 = u32::MAX;
    let mut max_c2 = 0u32;
    for src in sources {
        ensure!(!ctl.is_cancelled(), "已取消合并");
        let sh = &src.book.sheets[src.sheet_index];
        if let Some(layout) = resolve_layout(sh, opts.mode, opts.header_mode) {
            min_c1 = min_c1.min(layout.cols.0);
            max_c2 = max_c2.max(layout.cols.1);
            layouts.push((src, layout));
        }
    }
    ensure!(!layouts.is_empty(), "所选工作表均为空表");
    if let Some(p) = progress {
        p.begin(layouts.len());
    }

    let src_offset: u32 = if opts.include_source_cols { 2 } else { 0 };
    let data_col_count = max_c2 - min_c1 + 1;
    let total_cols = data_col_count + src_offset;
    ensure!(total_cols <= MAX_COLS, "合并后的列数超过 {MAX_COLS} 上限");

    let sheet_name = unique_sheet_name(opts.effective_output_sheet_name(), &mut taken_names);
    let mut out = Sheet::new_blank(sheet_name);
    let has_header = opts.header_mode != HeaderMode::NoHeader;
    let hdr_style = header_banner_style(dest_styles);
    let mut out_row = 0u32;

    if has_header {
        if opts.include_source_cols {
            out.set(0, 0, text_cell("来源工作簿"));
            out.set(0, 1, text_cell("来源工作表"));
            out.set_style(0, 0, hdr_style);
            out.set_style(0, 1, hdr_style);
            out.cols.set(0, SOURCE_BOOK_COL_W_PX);
            out.cols.set(1, SOURCE_SHEET_COL_W_PX);
        }
        // 取第一张有表头行的源表作为表头行
        if let Some((first_src, first_layout)) = layouts.iter().find(|(_, l)| l.header.is_some())
            && let Some(h) = first_layout.header
        {
            let fsh = &first_src.book.sheets[first_src.sheet_index];
            let mut style_cache = HashMap::new();
            for abs_c in min_c1..=max_c2 {
                let dc = (abs_c - min_c1) + src_offset;
                let text = first_header_row_text(
                    fsh,
                    &first_src.book.styles,
                    first_src.book.date_system,
                    h,
                    abs_c,
                );
                if !text.is_empty() {
                    out.set(0, dc, text_cell(text));
                }
                let sid = fsh.style_of(h, abs_c);
                let mapped = if sid != 0 {
                    *style_cache
                        .entry(sid)
                        .or_insert_with(|| dest_styles.copy_from(&first_src.book.styles, sid))
                } else {
                    hdr_style
                };
                out.set_style(0, dc, mapped);
            }
        }
        out_row = 1;
        out.freeze = Some((1, 0));
        out.freeze_dirty = true;
    } else if opts.include_source_cols {
        out.cols.set(0, SOURCE_BOOK_COL_W_PX);
        out.cols.set(1, SOURCE_SHEET_COL_W_PX);
    }

    let mut col_widths: HashMap<u32, f32> = HashMap::new();
    let mut dedup_index: FxHashMap<u64, Vec<(u32, u32, u32)>> = Default::default();
    let mut native = NativeProjection::default();
    let mut row_sig_buf: Vec<(u32, Value, Option<String>, Option<u32>)> = Vec::new();
    let mut source_tables = 0usize;
    let mut skipped_totals = 0usize;
    let mut skipped_hidden = 0usize;
    let mut skipped_duplicates = 0usize;
    let mut data_rows_written = 0usize;

    for (src, layout) in layouts {
        ensure!(!ctl.is_cancelled(), "已取消合并");
        let sh = image_value_sheet(src.book, src.sheet_index, dest_assets);
        let scanned = scan_data_rows(&sh, &layout, opts.skip_totals, opts.visible_only, ctl)?;
        skipped_totals += scanned.skipped_totals;
        skipped_hidden += scanned.skipped_hidden;
        if scanned.rows.is_empty() {
            if let Some(p) = progress {
                p.step();
            }
            continue;
        }
        let mut style_cache = HashMap::new();
        for abs_c in layout.cols.0..=layout.cols.1 {
            let dc = (abs_c - min_c1) + src_offset;
            let w = sh.cols.size(abs_c);
            if w > 0.0 {
                col_widths
                    .entry(dc)
                    .and_modify(|cur| *cur = cur.max(w))
                    .or_insert(w);
            }
        }
        let first_data = layout.first_data_row();
        let mut wrote_any = false;
        for (idx, &r) in scanned.rows.iter().enumerate() {
            if idx % CHECK_ROWS == 0 {
                ensure!(!ctl.is_cancelled(), "已取消合并");
            }
            if opts.deduplicate_rows {
                row_sig_buf.clear();
                for abs_c in layout.cols.0..=layout.cols.1 {
                    if (abs_c - layout.cols.0) % 1024 == 1023 {
                        ensure!(!ctl.is_cancelled(), "已取消合并");
                    }
                    #[cfg(test)]
                    crate::capacity::expansion_cost::add("merge.signature", 1);
                    let dc = (abs_c - min_c1) + src_offset;
                    let (ar, ac) = vertical_merge_anchor(&sh, r, abs_c, first_data);
                    let sid = sh.style_of(ar, ac);
                    if let Some(cell) = sh.get(ar, ac) {
                        let val = normalize_date_value(
                            cell.value.clone(),
                            sid,
                            &src.book.styles,
                            src.book.date_system,
                            dest_epoch,
                        );
                        let img = cell
                            .formula
                            .as_deref()
                            .filter(|f| is_image_formula(f))
                            .map(str::to_owned);
                        if !matches!(val, Value::Empty) || img.is_some() {
                            row_sig_buf.push((dc, val, img, native.at(src.book, &sh, ar, ac)?));
                        }
                    }
                }
                let hash = row_fingerprint_128(&row_sig_buf)[0];
                let mut dup = false;
                let first_col = layout.cols.0 - min_c1 + src_offset;
                let last_col = layout.cols.1 - min_c1 + src_offset;
                if let Some(bucket) = dedup_index.get(&hash) {
                    for &(prev_row, prev_first, prev_last) in bucket {
                        let mut same = true;
                        let mut sig_i = 0usize;
                        // Compare the union of the two original column ranges even on a
                        // hash collision. Neither row can have data in an intervening gap.
                        let current = first_col..=last_col;
                        let previous_only = (prev_first..=prev_last).filter(|c| !current.contains(c));
                        for dc in current.clone().chain(previous_only) {
                            #[cfg(test)]
                            crate::capacity::expansion_cost::add("merge.signature", 1);
                            let (bv, bf, photo) = if sig_i < row_sig_buf.len() && row_sig_buf[sig_i].0 == dc {
                                let item = &row_sig_buf[sig_i];
                                sig_i += 1;
                                (&item.1, item.2.as_deref(), item.3)
                            } else {
                                (&Value::Empty, None, None)
                            };
                            if photo != out.rich_vm.get(&crate::CellRef::new(prev_row, dc)).copied()
                                || !cell_equals_for_dedup(out.get(prev_row, dc), bv, bf)
                            {
                                same = false;
                                break;
                            }
                        }
                        if same {
                            dup = true;
                            break;
                        }
                    }
                }
                if dup {
                    skipped_duplicates += 1;
                    continue;
                }
                dedup_index.entry(hash).or_default().push((out_row, first_col, last_col));
            }

            ensure!(out_row < MAX_ROWS, "合并后的记录超过工作表 {MAX_ROWS} 行上限");
            if opts.include_source_cols {
                out.set(out_row, 0, text_cell(&src.book_label));
                out.set(out_row, 1, text_cell(&sh.name));
            }
            for abs_c in layout.cols.0..=layout.cols.1 {
                let dc = (abs_c - min_c1) + src_offset;
                let from = vertical_merge_anchor(&sh, r, abs_c, first_data);
                copy_snapshot_cell(
                    &sh,
                    from,
                    &mut out,
                    (out_row, dc),
                    &mut style_cache,
                    &src.book.styles,
                    dest_styles,
                    (src.book.date_system, dest_epoch),
                );
                if let Some(handle) = native.at(src.book, &sh, from.0, from.1)? {
                    native.put(&mut out, crate::CellRef::new(out_row, dc), handle);
                }
            }
            out_row += 1;
            data_rows_written += 1;
            wrote_any = true;
        }
        if wrote_any {
            source_tables += 1;
        }
        if let Some(p) = progress {
            p.step();
        }
    }
    ensure!(data_rows_written > 0, "所选工作表没有可合并的数据行");
    for (col, w) in col_widths {
        out.cols
            .set(col, w.clamp(MIN_MERGED_COL_W_PX, MAX_MERGED_COL_W_PX));
    }
    out.edited = true;
    out.styles_dirty = true;
    out.layout_dirty = true;

    let mut warnings = Vec::new();
    if skipped_duplicates > 0 {
        warnings.push(format!("已去除 {skipped_duplicates} 行完全重复记录"));
    }
    Ok(MergeResult {
        sheets: vec![out],
        styles: StyleTable::new(),
        images: Assets::new(),
        source_tables,
        total_rows: data_rows_written,
        skipped_totals,
        skipped_hidden,
        skipped_duplicates,
        warnings,
        inherited_encryption: None,
        host_has_open_password: false,
    })
}

// ---------------------------------------------------------------------------
// 模式 3：按表头合并并汇总（同类项汇总）
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
struct AggBucket {
    non_blank: u64,
    num_count: u64,
    total: crate::numeric_total::NumericTotal,
    min: f64,
    max: f64,
}

impl Default for AggBucket {
    fn default() -> Self {
        Self {
            non_blank: 0,
            num_count: 0,
            total: Default::default(),
            min: f64::INFINITY,
            max: f64::NEG_INFINITY,
        }
    }
}

impl AggBucket {
    fn push_value(&mut self, value: &Value) {
        if is_blank(value) {
            return;
        }
        self.non_blank += 1;
        let num = match value {
            Value::Number(n) if n.is_finite() => Some(*n),
            Value::Text(s) => parse_numeric_text(s),
            _ => None,
        };
        if let Some(n) = num {
            self.push_number(n);
        }
    }

    fn push_number(&mut self, n: f64) {
        self.num_count += 1;
        self.total.push(n);
        self.min = self.min.min(n);
        self.max = self.max.max(n);
    }

    fn finish(&self, func: AggregateFunc) -> Option<f64> {
        match func {
            AggregateFunc::Count => Some(self.non_blank as f64),
            AggregateFunc::Sum => Some(if self.num_count == 0 { 0.0 } else { self.total.sum() }),
            AggregateFunc::Average => (self.num_count > 0).then(|| self.total.mean(self.num_count)),
            AggregateFunc::Max => (self.num_count > 0).then_some(self.max),
            AggregateFunc::Min => (self.num_count > 0).then_some(self.min),
        }
    }
}

struct AggGroupEntry {
    key_values: Vec<(Value, u16)>,
    buckets: Vec<AggBucket>,
}

/// 预览和执行在接纳每个新分组前采用同一预算。空桶的求和/计数也会输出零。
fn check_aggregate_layout(groups: usize, keys: usize, values: usize, grand: bool) -> Result<()> {
    use crate::capacity::report_add;
    let cols = crate::capacity::checked_total(keys, values, 1, MAX_COLS as usize)
        .ok_or_else(|| anyhow::anyhow!("汇总列数超过 {MAX_COLS} 上限"))?;
    let rows = crate::capacity::checked_total(groups, 1 + usize::from(grand), 1, MAX_ROWS as usize)
        .ok_or_else(|| anyhow::anyhow!("汇总行数超过 {MAX_ROWS} 上限"))?;
    let mut bytes = report_add::<AggGroupEntry>(0, groups, 1)?;
    bytes = report_add::<(Value, u16)>(bytes, groups, keys)?;
    bytes = report_add::<AggBucket>(bytes, rows - 1, values)?;
    report_add::<(Cell, u16)>(bytes, rows, cols)?;
    Ok(())
}

fn execute_aggregate(
    sources: &[MergeSource<'_>],
    dest_styles: &mut StyleTable,
    dest_epoch: DateSystem,
    mut taken_names: HashSet<String>,
    opts: &MergeOptions,
    ctl: &SplitControl,
    progress: Option<&MergeProgress>,
) -> Result<MergeResult> {
    if let Some(p) = progress {
        p.begin(sources.len());
    }
    let mut detected = Vec::new();
    let mut col_map: HashMap<String, usize> = HashMap::new();
    let mut prepared = Vec::new();
    let mut skipped_totals = 0usize;
    let mut skipped_hidden = 0usize;

    for src in sources {
        ensure!(!ctl.is_cancelled(), "已取消合并");
        let sh = &src.book.sheets[src.sheet_index];
        let Some(layout) = resolve_layout(sh, opts.mode, opts.header_mode) else {
            continue;
        };
        let cols = extract_named_columns(sh, &src.book.styles, src.book.date_system, &layout);
        if cols.is_empty() {
            continue;
        }
        let scanned = scan_data_rows(sh, &layout, opts.skip_totals, opts.visible_only, ctl)?;
        skipped_totals += scanned.skipped_totals;
        skipped_hidden += scanned.skipped_hidden;
        if scanned.rows.is_empty() {
            continue;
        }
        let mut sheet_cols: HashMap<String, u32> = HashMap::new();
        for (src_col, key, title, is_date, is_num) in cols {
            sheet_cols.insert(key.clone(), src_col);
            let idx = *col_map.entry(key.clone()).or_insert_with(|| {
                let idx = detected.len();
                detected.push(DetectedColumn {
                    header_key: key,
                    title: title.clone(),
                    sheet_count: 0,
                    mostly_numeric: is_num,
                    mostly_date: is_date,
                    key_rank: key_rank(&title, is_num, is_date),
                });
                idx
            });
            detected[idx].sheet_count += 1;
            detected[idx].mostly_numeric |= is_num;
            detected[idx].mostly_date |= is_date;
        }
        prepared.push((src, scanned.rows, sheet_cols));
    }
    ensure!(!prepared.is_empty(), "所选工作表没有可汇总的数据行");

    let (key_cols, val_cols) = resolve_agg_plan_columns(&detected, opts);
    ensure!(!key_cols.is_empty(), "请至少选择一个分组关键列");
    ensure!(key_cols.len() <= MAX_AGG_KEYS, "最多同时按 {MAX_AGG_KEYS} 列分组");
    ensure!(!val_cols.is_empty(), "请至少选择一个数值汇总列");

    let mut group_index: FxHashMap<String, usize> = Default::default();
    let mut groups: Vec<AggGroupEntry> = Vec::new();
    let mut val_formats: Vec<Option<String>> = vec![None; val_cols.len()];
    let mut key_buf = String::new();
    let mut source_tables = 0usize;
    let mut warnings = Vec::new();
    // 逗号位置不对而没有计入的数字：个数和第一处的位置、内容。
    let mut misplaced: (usize, String) = Default::default();

    for (src, rows, sheet_cols) in prepared {
        let sh = &src.book.sheets[src.sheet_index];
        let key_src_cols: Vec<Option<u32>> =
            key_cols.iter().map(|k| sheet_cols.get(k).copied()).collect();
        if key_src_cols.iter().all(Option::is_none) {
            warnings.push(format!(
                "「{} / {}」不含所选分组列，已跳过",
                src.book_label, sh.name
            ));
            if let Some(p) = progress {
                p.step();
            }
            continue;
        }
        let val_src_cols: Vec<Option<u32>> = val_cols
            .iter()
            .map(|v| sheet_cols.get(&v.header_key).copied())
            .collect();
        let mut style_cache: HashMap<u16, u16> = HashMap::new();
        let mut used_sheet = false;
        let mut dates = CalendarValues::new(src.book.date_system, dest_epoch, &src.book.styles);

        for (idx, &row) in rows.iter().enumerate() {
            if idx % CHECK_ROWS == 0 {
                ensure!(!ctl.is_cancelled(), "已取消合并");
            }
            key_buf.clear();
            let mut key_vals: Vec<(Value, u16)> = Vec::with_capacity(key_src_cols.len());
            let mut any_non_blank = false;
            let mut bad = false;
            for &opt_c in &key_src_cols {
                let (val, sid) = match opt_c {
                    Some(c) => {
                        let (ar, ac) = anchor(sh, row, c);
                        let raw_sid = sh.style_of(ar, ac);
                        let val = normalize_date_value(
                            sh.value(ar, ac),
                            raw_sid,
                            &src.book.styles,
                            src.book.date_system,
                            dest_epoch,
                        );
                        let mapped_sid = if raw_sid != 0
                            && is_calendar_format(&src.book.styles.get(raw_sid).format)
                        {
                            *style_cache
                                .entry(raw_sid)
                                .or_insert_with(|| dest_styles.copy_from(&src.book.styles, raw_sid))
                        } else {
                            0
                        };
                        (val, mapped_sid)
                    }
                    None => (Value::Empty, 0),
                };
                match encode_agg_key_part(&mut key_buf, &val) {
                    Ok(non_blank) => {
                        any_non_blank |= non_blank;
                        key_vals.push((val, sid));
                    }
                    Err(()) => {
                        bad = true;
                        break;
                    }
                }
            }
            if bad || !any_non_blank {
                continue;
            }
            let gi = match group_index.get(&key_buf) {
                Some(&gi) => gi,
                None => {
                    ensure!(
                        groups.len() < MAX_AGG_GROUPS,
                        "分组数超过 {MAX_AGG_GROUPS} 上限，请检查分组列"
                    );
                    let gi = groups.len();
                    check_aggregate_layout(gi + 1, key_cols.len(), val_cols.len(), opts.include_grand_total)?;
                    group_index.insert(key_buf.clone(), gi);
                    #[cfg(test)]
                    crate::capacity::expansion_cost::add("merge.buckets", val_cols.len());
                    groups.push(AggGroupEntry {
                        key_values: key_vals,
                        buckets: vec![AggBucket::default(); val_cols.len()],
                    });
                    gi
                }
            };
            let entry = &mut groups[gi];
            for (vi, &opt_vc) in val_src_cols.iter().enumerate() {
                if vi % CHECK_ROWS == 0 { ensure!(!ctl.is_cancelled(), "已取消合并"); }
                let Some(vc) = opt_vc else { continue };
                let mut val = sh.value(row, vc);
                if src.book.date_system != dest_epoch
                    && val_cols[vi].func != AggregateFunc::Count
                    && let Value::Number(n) = &mut val
                    && let Some(dst) = dates.rebase(*n, sh.style_of(row, vc))
                {
                    *n = dst;
                }
                entry.buckets[vi].push_value(&val);
                if val_cols[vi].func != AggregateFunc::Count
                    && let Value::Text(s) = &val
                    && has_misplaced_commas(s)
                {
                    if misplaced.0 == 0 {
                        misplaced.1 = format!(
                            "「{} / {}」{}{} 的 {}",
                            src.book_label,
                            sh.name,
                            col_label(vc),
                            row + 1,
                            s.trim()
                        );
                    }
                    misplaced.0 += 1;
                }
                if val_formats[vi].is_none()
                    && val_cols[vi].func != AggregateFunc::Count
                    && matches!(val, Value::Number(_))
                {
                    let fmt = &src.book.styles.get(sh.style_of(row, vc)).format;
                    if !fmt.is_empty() && !fmt.eq_ignore_ascii_case("General") && !is_calendar_format(fmt) {
                        val_formats[vi] = Some(fmt.clone());
                    }
                }
            }
            used_sheet = true;
        }
        if used_sheet {
            source_tables += 1;
        }
        if let Some(p) = progress {
            p.step();
        }
    }
    ensure!(!groups.is_empty(), "所选分组列全为空，没有可汇总的记录");
    if misplaced.0 > 0 {
        warnings.push(format!(
            "有 {} 个数字的千位逗号位置不对，没有计入汇总，如{}。请在原表改正后重新合并",
            misplaced.0, misplaced.1
        ));
    }

    let out_cols = key_cols.len() + val_cols.len();
    let total_out_rows = groups.len() + 1 + usize::from(opts.include_grand_total);
    ensure!(out_cols <= MAX_COLS as usize, "汇总列数超过 {MAX_COLS} 上限");
    ensure!(total_out_rows <= MAX_ROWS as usize, "汇总行数超过 {MAX_ROWS} 上限");

    let sheet_name = unique_sheet_name(opts.effective_output_sheet_name(), &mut taken_names);
    let mut out = Sheet::new_blank(sheet_name);
    let hdr_style = header_banner_style(dest_styles);

    // 写表头
    let title_by_key: HashMap<&str, &str> = detected
        .iter()
        .map(|c| (c.header_key.as_str(), c.title.as_str()))
        .collect();
    for (ki, key) in key_cols.iter().enumerate() {
        let title = title_by_key.get(key.as_str()).copied().unwrap_or(key.as_str());
        out.set(0, ki as u32, text_cell(title));
        out.set_style(0, ki as u32, hdr_style);
        out.cols.set(ki as u32, AGG_KEY_COL_W_PX);
    }
    let mut val_title_counts: HashMap<&str, usize> = HashMap::new();
    for spec in &val_cols {
        *val_title_counts.entry(spec.title.as_str()).or_insert(0) += 1;
    }
    let mut val_styles: Vec<u16> = Vec::with_capacity(val_cols.len());
    for (vi, spec) in val_cols.iter().enumerate() {
        let dc = (key_cols.len() + vi) as u32;
        let header_text = if val_title_counts.get(spec.title.as_str()).copied().unwrap_or(0) > 1 {
            format!("{}（{}）", spec.title, spec.func.label_zh())
        } else {
            spec.title.clone()
        };
        out.set(0, dc, text_cell(header_text));
        out.set_style(0, dc, hdr_style);
        out.cols.set(dc, AGG_VAL_COL_W_PX);
        let sid = val_formats[vi].as_deref().map_or(0, |fmt| {
            dest_styles.intern(CellStyle {
                format: fmt.to_owned(),
                ..Default::default()
            })
        });
        val_styles.push(sid);
    }

    // 总计只需每列一个累计桶，不留存整张结果的数值副本。
    let mut grand = opts.include_grand_total.then(|| vec![AggBucket::default(); val_cols.len()]);
    #[cfg(test)]
    crate::capacity::expansion_cost::peak("merge.reserved", grand.as_ref().map_or(0, Vec::capacity));
    for (gi, entry) in groups.iter().enumerate() {
        if gi % CHECK_ROWS == 0 { ensure!(!ctl.is_cancelled(), "已取消合并"); }
        let r = gi as u32 + 1;
        for (ki, (kv, ksid)) in entry.key_values.iter().enumerate() {
            if !matches!(kv, Value::Empty) {
                out.set(r, ki as u32, Cell { value: kv.clone(), formula: None });
            }
            if *ksid != 0 {
                out.set_style(r, ki as u32, *ksid);
            }
        }
        for (vi, spec) in val_cols.iter().enumerate() {
            if vi % CHECK_ROWS == 0 { ensure!(!ctl.is_cancelled(), "已取消合并"); }
            let dc = (key_cols.len() + vi) as u32;
            if let Some(v) = entry.buckets[vi].finish(spec.func) {
                ensure!(v.is_finite(), "「{}」分组结果超出数值范围，请检查来源金额", spec.title);
                out.set(r, dc, Cell { value: Value::Number(v), formula: None });
                if let Some(grand) = &mut grand {
                    #[cfg(test)]
                    crate::capacity::expansion_cost::add("merge.totals", 1);
                    grand[vi].push_number(v);
                }
            }
            if val_styles[vi] != 0 {
                out.set_style(r, dc, val_styles[vi]);
            }
        }
    }

    if let Some(grand) = grand {
        let total_row = groups.len() as u32 + 1;
        let last_data_1based = groups.len() as u32 + 1;
        let total_lbl_style = bold_total_style(dest_styles, "");
        out.set(total_row, 0, text_cell("总计"));
        for ki in 0..key_cols.len() {
            out.set_style(total_row, ki as u32, total_lbl_style);
        }
        for (vi, spec) in val_cols.iter().enumerate() {
            let dc = (key_cols.len() + vi) as u32;
            let col_s = col_label(dc);
            let formula = format!("={}({col_s}2:{col_s}{last_data_1based})", spec.func.excel_func());
            // 计数汇总行沿用公式 SUM，不能再对计数结果做一次 COUNT。
            let func = if spec.func == AggregateFunc::Count { AggregateFunc::Sum } else { spec.func };
            let total = grand[vi].finish(func);
            ensure!(total.is_none_or(f64::is_finite), "「{}」总计超出数值范围，请检查来源金额", spec.title);
            let cached = total.map_or(Value::Empty, Value::Number);
            out.set(
                total_row,
                dc,
                Cell {
                    value: cached,
                    formula: Some(formula.into()),
                },
            );
            let t_sid = bold_total_style(dest_styles, val_formats[vi].as_deref().unwrap_or(""));
            out.set_style(total_row, dc, t_sid);
        }
    }

    out.freeze = Some((1, 0));
    out.freeze_dirty = true;
    out.edited = true;
    out.styles_dirty = true;
    out.layout_dirty = true;

    Ok(MergeResult {
        sheets: vec![out],
        styles: StyleTable::new(),
        images: Assets::new(),
        source_tables,
        total_rows: groups.len(),
        skipped_totals,
        skipped_hidden,
        skipped_duplicates: 0,
        warnings,
        inherited_encryption: None,
        host_has_open_password: false,
    })
}

// ---------------------------------------------------------------------------
// 模式 4：多工作簿合为多工作表
// ---------------------------------------------------------------------------

/// 本表外的实际依赖和无法确定归属的动态引用，均需交给预览说明和用户确认。
fn has_foreign_formula_ref(
    src: &str,
    book: &Workbook,
    si: usize,
    cell: Option<(u32, u32)>,
) -> bool {
    foreign_input(src, book, si, cell, |_| ()).is_some()
}

// Analysis needs an example to display, export only needs the decision.
// Don't allocate a diagnostic string for each row converted during export.
fn foreign_input<T>(
    src: &str,
    book: &Workbook,
    si: usize,
    cell: Option<(u32, u32)>,
    describe: impl FnOnce(&str) -> T,
) -> Option<T> {
    fn outside<'a>(r: &'a RefExpr, own: &str) -> Option<&'a str> {
        r.book.as_deref()
            .or(r.sheet2.as_deref())
            .or_else(|| r.sheet.as_deref().filter(|n| !n.eq_ignore_ascii_case(own)))
    }
    fn walk<'a>(node: &'a Node, book: &Workbook, si: usize) -> Option<&'a str> {
        let own = &book.sheets[si];
        let bad = |arg: &'a Node| walk(arg, book, si);
        match node {
            Node::Ref(r) | Node::Spill(r) => outside(r, &own.name),
            Node::Range(a, b) => outside(a, &own.name).or_else(|| outside(b, &own.name)),
            Node::Func(name, _) if name.as_str() == "INDIRECT" => Some("INDIRECT"),
            Node::Func(_, args) | Node::Union(args) => args.iter().find_map(bad),
            Node::Unary(_, x) | Node::Percent(x) | Node::Implicit(x) => bad(x),
            Node::Binary(_, l, r) | Node::Intersect(l, r) | Node::DynRange(l, r) => {
                bad(l).or_else(|| bad(r))
            }
            Node::Name(name) => {
                let is_table = own.tables.iter().any(|t| {
                    t.name.eq_ignore_ascii_case(name) || t.display.eq_ignore_ascii_case(name)
                });
                (!is_table || crate::formula::NameScope::Cell.resolve(
                    book, None, name, si, false,
                ).is_some()).then_some(name.as_str())
            }
            Node::ScopedName { name, .. } => Some(name),
            Node::Number(_) | Node::Empty | Node::Err(_) | Node::Bool(_) | Node::Text(_)
            | Node::Array(..) => None,
        }
    }
    let body = src.trim_start_matches('=');
    let expanded = if body.contains('[') {
        let (row, col) = (cell.map(|(r, _)| r), cell.map(|(_, c)| c));
        crate::table::expand_structured_at(book, si, row, col, body)
    } else {
        None
    };
    match crate::formula::parse(expanded.as_deref().unwrap_or(body)) {
        Ok(ast) => walk(&ast, book, si).map(describe),
        Err(_) => Some(describe("")),
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_combine_as_sheets(
    sources: &[MergeSource<'_>],
    dest_styles: &mut StyleTable,
    dest_assets: &mut Assets,
    dest_epoch: DateSystem,
    mut taken_names: HashSet<String>,
    mut taken_tables: HashSet<String>,
    opts: &MergeOptions,
    ctl: &SplitControl,
    progress: Option<&MergeProgress>,
) -> Result<MergeResult> {
    ensure!(
        sources.len() <= MAX_SHEETS,
        "一次最多合并 {MAX_SHEETS} 张工作表，当前选中 {} 张",
        sources.len()
    );
    if let Some(p) = progress {
        p.begin(sources.len());
    }

    let mut out_sheets = Vec::with_capacity(sources.len());
    let mut total_rows = 0usize;
    let mut warnings = Vec::new();
    let mut media_sources: HashMap<usize, Option<crate::pic::MediaZipSource>> = HashMap::new();

    let mut native = NativeProjection::default();
    for src in sources {
        ensure!(!ctl.is_cancelled(), "已取消合并");
        check_sheet_projection(src,ctl)?;
        let orig_name = src.book.sheets[src.sheet_index].name.clone();
        // 冻结单元格图片公式，并在跨工作簿合并时对冲突的图片资产 ID 去重
        // 图片套在 IF 等函数里且只引用本表的公式继续保留，它用到的图片一起带走。
        let keep = |f: &str| !has_foreign_formula_ref(f, src.book, src.sheet_index, None);
        let mut sheet = image_live_sheet(src.book, src.sheet_index, dest_assets, &keep).into_owned();
        // 显式清空全部原包/旧工作簿溯源字段，确保合入已保存 .xlsx 后增量保存绝不引用外来 ZIP 部件
        native.detach(src.book, &src.book.sheets[src.sheet_index], &mut sheet)?;
        sheet.renew_identity();
        sheet.source_part = None;
        sheet.source_cells = None;
        sheet.saved_cells = None;
        sheet.source_needs_dom_repair = false;
        sheet.biff8_origin = None;
        sheet.biff8_imports = None;
        sheet.audit_sheet_idx = None;
        sheet.deleted_charts.clear();
        sheet.hidden = false;
        sheet.very_hidden = false;
        sheet.protection = None;
        sheet.protected_ranges.clear();
        sheet.cleared.clear();
        sheet.style_edits.clear();
        sheet.foreign_anchors.clear();
        sheet.foreign_anchors_dirty = false;

        // 计算目标工作表名（31 字符安全去重）
        let raw_name = if opts.sheet_name_prefix
            && !src.book_stem.is_empty()
            && !orig_name.eq_ignore_ascii_case(&src.book_stem)
        {
            format!("{}-{}", src.book_stem, orig_name)
        } else {
            orig_name.clone()
        };
        let new_name = unique_sheet_name(&raw_name, &mut taken_names);
        sheet.name = new_name.clone();

        // Before remapping style IDs or freezing foreign expressions. Keep
        // portable, local date formulas live, including their first cached value.
        let mut dates = CalendarValues::new(src.book.date_system, dest_epoch, &src.book.styles);
        ensure!(
            dates.rebase_detached(&mut sheet, || ctl.is_cancelled()),
            "已取消合并"
        );

        // 跨表/外部公式转为计算结果快照，避免合入目标工作簿后出现悬空 #REF!；同表公式与图片公式保留
        let foreign_cells: Vec<(u32, u32, Value)> = sheet
            .formula_cells()
            .filter_map(|(loc, view)| {
                let f = view.formula_ref()?.as_cow();
                if is_image_formula(&f) || !has_foreign_formula_ref(
                    &f, src.book, src.sheet_index, Some((loc.row, loc.col)),
                ) {
                    return None;
                }
                Some((loc.row, loc.col, view.value().into_owned()))
            })
            .collect();
        for (r, c, value) in foreign_cells {
            sheet.set(r, c, Cell { value, formula: None });
        }
        // 独立来源的同名表不能共用映射。先冻结未带入的来源，再改写本页可保留的引用。
        let mut bindings = crate::sheet_ops::TransferBindings::default();
        bindings.add(&orig_name, &mut sheet, &mut taken_tables);
        bindings.apply(&mut sheet);

        // 样式表重映射到目标工作簿
        remap_sheet_styles_into(&mut sheet, &src.book.styles, dest_styles);

        // 延迟加载的外部浮动图片通过统一 `open_media_zip_source()` 物化到内存
        // （支持明文 `.xlsx`、解密缓存、`office_source` 归一化包、基准包与加密 OLE 容器），避免静默丢图。
        if !sheet.pictures.is_empty() {
            const LOCAL_MEDIA_LIMIT: usize = 256 * 1024 * 1024;
            let needs_hydrate = sheet
                .pictures
                .iter()
                .any(|p| p.data.is_none() && !p.part.is_empty());
            if needs_hydrate {
                let book_key = src.book as *const Workbook as usize;
                let media_src = media_sources
                    .entry(book_key)
                    .or_insert_with(|| src.book.open_media_zip_source());
                if let Some(zip_src) = media_src.as_mut() {
                    for pic in &mut sheet.pictures {
                        if pic.data.is_none() && !pic.part.is_empty() {
                            if let Some(bytes) = zip_src.read_part(&pic.part, LOCAL_MEDIA_LIMIT) {
                                pic.data = Some(Arc::new(bytes));
                            }
                        }
                    }
                }
            }
            let before_pics = sheet.pictures.len();
            sheet.pictures.retain(|p| p.data.is_some());
            let dropped_pics = before_pics.saturating_sub(sheet.pictures.len());
            if dropped_pics > 0 {
                warnings.push(format!(
                    "工作表「{} / {}」有 {dropped_pics} 张延迟浮动图片未能读取",
                    src.book_label, orig_name
                ));
            }
            sheet.pictures_dirty = !sheet.pictures.is_empty();
        }

        // 新图表将拥有独立部件。
        if !sheet.charts.is_empty() {
            for ch in sheet.charts.iter_mut() {
                ch.uid = crate::charts::ChartUid::next();
                ch.part.clear();
                ch.drawing.clear();
                ch.ref_fixes.clear();
            }
            sheet.charts_dirty = true;
        }

        // 标记落盘脏位，确保保存时完整写出新工作表内容
        sheet.edited = true;
        sheet.styles_dirty = true;
        sheet.col_styles_dirty = !sheet.col_styles.is_empty();
        sheet.row_styles_dirty = !sheet.row_styles.is_empty();
        sheet.layout_dirty = true;
        sheet.merges_dirty = !sheet.merges.is_empty();
        sheet.rich_dirty = !sheet.rich.is_empty();
        // 本页会脱离原包，保存到已有工作簿也须为独立形状创建新绘图关系。
        sheet.textboxes_dirty = !sheet.textboxes.is_empty();
        sheet.hyperlinks_dirty = !sheet.hyperlinks.is_empty();
        sheet.notes_dirty = !sheet.notes.is_empty();
        sheet.threads_dirty = !sheet.threads.is_empty();
        sheet.freeze_dirty = sheet.freeze.is_some();
        sheet.filter_dirty |= sheet.filter.is_some();
        sheet.cf_dirty = !sheet.cf.blocks.is_empty();
        sheet.dv_dirty = !sheet.dv.is_empty();
        sheet.page_dirty = sheet.page != crate::page::PageSetup::default();
        sheet.tab_color_dirty = sheet.tab_color.is_some();
        sheet.view_dirty = true;

        if let Some((r1, _, r2, _)) = sheet.used_bounds() {
            total_rows = total_rows.saturating_add((r2 - r1 + 1) as usize);
        }
        out_sheets.push(sheet);
        if let Some(p) = progress {
            p.step();
        }
    }

    Ok(MergeResult {
        sheets: out_sheets,
        styles: StyleTable::new(),
        images: Assets::new(),
        source_tables: sources.len(),
        total_rows,
        skipped_totals: 0,
        skipped_hidden: 0,
        skipped_duplicates: 0,
        warnings,
        inherited_encryption: None,
        host_has_open_password: false,
    })
}

// ---------------------------------------------------------------------------
// 单元测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn combine_books_for_binding(prefix: bool) -> Workbook {
        use crate::{formula::recalc_all_force, table::Table, textbox::TextBox, xlsx};
        let dir = tempfile::tempdir().unwrap();
        let make = |amount: u32| {
            let mut book = make_book(vec![make_sheet("Data", 0, &[&["Amount"]])]);
            let sheet = &mut book.sheets[0];
            sheet.set(1, 0, num(amount as f64));
            sheet.textboxes.push(TextBox {
                text: amount.to_string(), textlink: "Data!$A$2".into(), ..Default::default()
            });
            sheet.textboxes_dirty = true;
            sheet.tables.push(Table {
                name:"Table1".into(), display:"Table1".into(), range:(0,0,1,0),
                columns:vec!["Amount".into()], column_ids:vec![1], header_row:true,
                ..Default::default()
            });
            sheet.tables_dirty = true;
            for (c, f) in [(3, "=SUM(Table1[Amount])"), (4, "=Data!A2")] {
                sheet.set(0, c, Cell { value: Value::Empty, formula: Some(f.into()) });
            }
            recalc_all_force(&mut book);
            let file = dir.path().join(format!("source-{amount}.xlsx"));
            xlsx::save_atomic(&file, &book).unwrap();
            let mut original = xlsx::load(&file).unwrap();
            recalc_all_force(&mut original);
            assert_eq!(original.sheet(0).value(0,3),Value::Number(amount as f64));
            assert_eq!(original.sheet(0).textboxes.len(),1);
            original
        };
        let (a, b) = (make(100), make(200));
        let sources = [src("first.xlsx", "first", &a, 0),src("second.xlsx", "second", &b, 0)];
        let opts = MergeOptions {
            mode: MergeMode::CombineAsSheets, sheet_name_prefix: prefix,
            target: MergeTarget::NewWorkbook, ..Default::default()
        };
        let result = execute_sources(&sources, DateSystem::D1900, &opts, &SplitControl::default()).unwrap();
        let mut out = build_detached_workbook(result, DateSystem::D1900, "Combined".into());
        recalc_all_force(&mut out);
        assert_eq!(out.sheets.len(),2);
        assert_ne!(out.sheet(0).name, out.sheet(1).name);
        assert_ne!(out.sheet(0).tables[0].name, out.sheet(1).tables[0].name);
        out
    }

    #[test]
    fn combined_structured_totals_follow_the_table_from_each_original_book() {
        for prefix in [false, true] {
            let live = combine_books_for_binding(prefix);
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("combine.xlsx");
            crate::xlsx::save_atomic(&path, &live).unwrap();
            let mut disk = crate::xlsx::load(&path).unwrap();
            let check = |w:&Workbook, second:f64| {
                for (i, n) in [(0,100.), (1,second)] {
                    let s = w.sheet(i);
                    for (r,c) in [(1,0),(0,3),(0,4)] {
                        assert_eq!(s.value(r,c), Value::Number(n), "{i}/{r}/{c} {:?}", s.formula_of(r,c));
                        if r == 0 { assert!(s.formula_of(r,c).is_some()); }
                    }
                }
            };
            check(&live,200.);
            check(&disk,200.);
            crate::formula::recalc_all_force(&mut disk);
            check(&disk,200.);
            disk.sheet_mut(1).set(1,0,num(240.));
            crate::formula::recalc_all_force(&mut disk);
            check(&disk,240.);
        }
    }

    #[test]
    fn combined_text_links_resolve_the_placed_sheet_not_just_matching_display_text() {
        for prefix in [false, true] {
            let live = combine_books_for_binding(prefix);
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("textlinks.xlsx");
            crate::xlsx::save_atomic(&path,&live).unwrap();
            let disk = crate::xlsx::load(&path).unwrap();
            for w in [&live,&disk] {
                for (i, text) in [(0,"100"),(1,"200")] {
                    let s = w.sheet(i);
                    assert_eq!(s.textboxes.len(),1);
                    let tb = &s.textboxes[0];
                    assert_eq!(tb.text,text);
                    let link = tb.textlink.trim().trim_start_matches('=');
                    let Ok(crate::formula::Node::Ref(address)) = crate::formula::parse(link) else {
                        panic!("unresolved link {link:?}");
                    };
                    assert!(address.book.is_none() && address.sheet2.is_none());
                    assert_eq!(address.sheet.as_deref(),Some(s.name.as_str()));
                    assert_eq!((address.row,address.col), (1,0));
                    assert!(address.row_abs && address.col_abs);
                }
            }
        }
    }

    use crate::cell_images::CellImage;

    fn num(n: f64) -> Cell {
        Cell { value: Value::Number(n), formula: None }
    }

    fn make_sheet(name: &str, top: u32, rows: &[&[&str]]) -> Sheet {
        let mut sh = Sheet::new(name);
        for (r, row) in rows.iter().enumerate() {
            for (c, text) in row.iter().enumerate() {
                if text.is_empty() {
                    continue;
                }
                let cell = if let Some(raw) = text.strip_prefix('\'') {
                    text_cell(raw)
                } else if let Ok(n) = text.parse::<f64>() {
                    num(n)
                } else {
                    text_cell(*text)
                };
                sh.set(top + r as u32, c as u32, cell);
            }
        }
        sh
    }

    #[test]
    fn combine_rejects_unknown_chart_and_missing_image_owner_in_preview_and_execution() {
        let opts = MergeOptions { mode:MergeMode::CombineAsSheets,..Default::default() };
        let ctl = SplitControl::default();
        for input in [None,Some(r#"=DISPIMG("p",1)"#),Some(r#"=IF(1,DISPIMG("p",1),"")"#)] {
            let mut photo = Workbook::new_blank();
            photo.sheets[0].set(0,0,Cell { formula:Some(r#"=DISPIMG("p",1)"#.into()),value:Value::Empty });
            photo.cell_images.insert("p".into(),CellImage {
                data:Arc::new(vec![92;9]),alt:"destination".into(),width:1,height:1,ext:"png".into(),
            });
            let mut src_book = Workbook::new_blank();
            if let Some(f) = input {
                src_book.sheets[0].set(0,0,Cell { formula:Some(f.into()),value:Value::Empty });
            } else {
                src_book.sheets[0].set(0,0,num(12.));
                src_book.sheets[0].charts.push(crate::charts::Chart {
                    kind:crate::charts::ChartKind::Unknown,part:"xl/charts/chart1.xml".into(),..Default::default()
                });
            }
            let sources = [src("A","A",&photo,0),src("B","B",&src_book,0)];
            assert!(preview_sources(&sources,DateSystem::D1900,&opts,&ctl).is_err(),"{input:?}");
            assert!(execute_sources(&sources,DateSystem::D1900,&opts,&ctl).is_err(),"{input:?}");
            if input.is_some() {
                src_book.cell_images.insert("p".into(),CellImage {
                    data:Arc::new(vec![18;9]),alt:"source".into(),width:1,height:1,ext:"png".into(),
                });
            } else {
                src_book.sheets[0].charts[0].kind = crate::charts::ChartKind::Column;
            }
            crate::formula::recalc_all_force(&mut src_book);
            let sources = [src("A","A",&photo,0),src("B","B",&src_book,0)];
            preview_sources(&sources,DateSystem::D1900,&opts,&ctl).unwrap();
            let out = execute_sources(&sources,DateSystem::D1900,&opts,&ctl).unwrap();
            if input.is_some() {
                assert!(out.images.values().any(|asset| asset.alt=="source"));
                assert!(out.images.values().any(|asset| asset.alt=="destination"));
            } else {
                assert_eq!(out.sheets[1].charts.len(),1);
            }
        }
    }

    fn make_book(sheets: Vec<Sheet>) -> Workbook {
        let mut wb = Workbook::new_blank();
        wb.sheets = sheets;
        wb
    }

    fn src<'a>(label: &str, stem: &str, book: &'a Workbook, sheet_index: usize) -> MergeSource<'a> {
        MergeSource {
            book_label: label.into(),
            book_stem: stem.into(),
            book,
            sheet_index,
            is_current_book: false,
        }
    }

    #[test]
    fn by_header_name_handles_multi_row_titles_case_insensitive_and_optional_source_cols() {
        let mut s1 = make_sheet(
            "一月",
            0,
            &[
                &["2024年销售统计表"],
                &["单位：元"],
                &[" 编号 ", "部门", "Amount"],
                &["'001", "市场", "100"],
                &["'002", "研发", "200"],
                &["合计", "", "300"],
                &["制表人：张三"],
            ],
        );
        s1.merges.merge_range(0, 0, 0, 2);
        let s2 = make_sheet(
            "二月",
            0,
            &[
                &["amount", "编号", "备注"],
                &["150", "'003", "加急"],
                &["小计", "", "150"],
            ],
        );
        let wb = make_book(vec![s1, s2]);
        let sources = [src("销售.xlsx", "销售", &wb, 0), src("销售.xlsx", "销售", &wb, 1)];
        let ctl = SplitControl::default();

        // 默认含来源列 + 跳过合计/表尾
        let opts = MergeOptions::default();
        let preview = preview_sources(&sources, DateSystem::D1900, &opts, &ctl).unwrap();
        assert_eq!(preview.source_tables, 2);
        assert_eq!(preview.estimated_rows, 3);
        assert_eq!(preview.estimated_cols, 6); // 2 source cols + 编号/部门/Amount/备注
        assert_eq!(preview.skipped_totals, 3); // 合计 + 制表人 + 小计

        let res = execute_sources(&sources, DateSystem::D1900, &opts, &ctl).unwrap();
        let out = &res.sheets[0];
        assert_eq!(out.value(0, 0).display(), "来源工作簿");
        assert_eq!(out.value(0, 1).display(), "来源工作表");
        assert_eq!(out.value(0, 2).display(), "编号");
        assert_eq!(out.value(0, 3).display(), "部门");
        assert_eq!(out.value(0, 4).display(), "Amount");
        assert_eq!(out.value(0, 5).display(), "备注");
        assert_eq!(out.value(1, 2), Value::text("001"));
        assert_eq!(out.value(1, 4), Value::Number(100.0));
        assert_eq!(out.value(3, 1).display(), "二月");
        assert_eq!(out.value(3, 2), Value::text("003"));
        assert_eq!(out.value(3, 4), Value::Number(150.0));
        assert_eq!(out.value(3, 5).display(), "加急");
        assert_eq!(out.used_bounds(), Some((0, 0, 3, 5)));

        // 关闭来源列
        let opts_no_src = MergeOptions {
            include_source_cols: false,
            ..Default::default()
        };
        let res2 = execute_sources(&sources, DateSystem::D1900, &opts_no_src, &ctl).unwrap();
        let out2 = &res2.sheets[0];
        assert_eq!(out2.value(0, 0).display(), "编号");
        assert_eq!(out2.value(3, 2), Value::Number(150.0));
        assert_eq!(out2.used_bounds(), Some((0, 0, 3, 3)));
    }

    #[test]
    fn by_column_position_supports_auto_manual_and_no_header() {
        let s1 = make_sheet("表1", 0, &[&["甲", "10"], &["乙", "20"]]);
        let s2 = make_sheet("表2", 0, &[&["丙", "30"], &["丁", "40"]]);
        let wb = make_book(vec![s1, s2]);
        let sources = [src("a.xlsx", "a", &wb, 0), src("a.xlsx", "a", &wb, 1)];
        let ctl = SplitControl::default();

        // 无表头模式：所有 4 行都应保留
        let opts = MergeOptions {
            mode: MergeMode::ByColumnPosition,
            header_mode: HeaderMode::NoHeader,
            include_source_cols: false,
            skip_totals: false,
            ..Default::default()
        };
        let res = execute_sources(&sources, DateSystem::D1900, &opts, &ctl).unwrap();
        assert_eq!(res.total_rows, 4);
        assert_eq!(res.sheets[0].value(0, 0).display(), "甲");
        assert_eq!(res.sheets[0].value(3, 0).display(), "丁");
        assert_eq!(res.sheets[0].value(3, 1), Value::Number(40.0));

        // 自动表头模式：首表表头作输出表头，各表首行跳过
        let s3 = make_sheet("一月", 0, &[&["品名", "销量"], &["苹果", "10"]]);
        let s4 = make_sheet("二月", 0, &[&["商品名称", "销售量"], &["香蕉", "20"]]);
        let wb2 = make_book(vec![s3, s4]);
        let sources2 = [src("b.xlsx", "b", &wb2, 0), src("b.xlsx", "b", &wb2, 1)];
        let opts2 = MergeOptions {
            mode: MergeMode::ByColumnPosition,
            header_mode: HeaderMode::Auto,
            include_source_cols: false,
            ..Default::default()
        };
        let res2 = execute_sources(&sources2, DateSystem::D1900, &opts2, &ctl).unwrap();
        assert_eq!(res2.total_rows, 2);
        assert_eq!(res2.sheets[0].value(0, 0).display(), "品名");
        assert_eq!(res2.sheets[0].value(1, 0).display(), "苹果");
        assert_eq!(res2.sheets[0].value(2, 0).display(), "香蕉");
    }

    #[test]
    fn visible_only_and_deduplication_exclude_hidden_and_duplicate_rows() {
        let mut s1 = make_sheet(
            "S1",
            0,
            &[
                &["编码", "金额"],
                &["A1", "10"],
                &["A2", "20"],
                &["A3", "30"],
            ],
        );
        s1.hidden_rows.insert(2); // 筛选隐藏 A2
        let mut s2 = make_sheet(
            "S2",
            0,
            &[
                &["编码", "金额"],
                &["A1", "10"], // 与 S1 完全重复（来源不同但数据相同）
                &["A4", "40"],
            ],
        );
        s2.hidden_rows_user.insert(2); // 手动隐藏 A4
        let wb = make_book(vec![s1, s2]);
        let sources = [src("x.xlsx", "x", &wb, 0), src("x.xlsx", "x", &wb, 1)];
        let ctl = SplitControl::default();
        let opts = MergeOptions {
            visible_only: true,
            deduplicate_rows: true,
            include_source_cols: true,
            ..Default::default()
        };
        let prev = preview_sources(&sources, DateSystem::D1900, &opts, &ctl).unwrap();
        assert_eq!(prev.skipped_hidden, 2);
        assert_eq!(prev.skipped_duplicates, 1);
        assert_eq!(prev.estimated_rows, 2);

        let res = execute_sources(&sources, DateSystem::D1900, &opts, &ctl).unwrap();
        assert_eq!(res.total_rows, 2);
        assert_eq!(res.skipped_hidden, 2);
        assert_eq!(res.skipped_duplicates, 1);
        assert_eq!(res.sheets[0].value(1, 2).display(), "A1");
        assert_eq!(res.sheets[0].value(2, 2).display(), "A3");
    }

    #[test]
    fn aggregate_by_key_aligns_text_and_numeric_ids_keeps_padded_zeros_and_computes_all_funcs() {
        let s1 = make_sheet(
            "华东",
            0,
            &[
                &["编号", "数量", "金额"],
                &["'1001", "2", "100"],
                &["'001", "1", "50"],
                &["1", "3", "30"],
            ],
        );
        let s2 = make_sheet(
            "华南",
            0,
            &[
                &["编号", "金额", "数量"],
                &["1001", "200", "4"], // 数字 1001 应与文本 "1001" 归为同一组
                &["'001", "70", "5"],  // "001" 保持文本，不与数字 1 合并
                &["合计", "270", "9"],
            ],
        );
        let wb = make_book(vec![s1, s2]);
        let sources = [src("m.xlsx", "m", &wb, 0), src("m.xlsx", "m", &wb, 1)];
        let ctl = SplitControl::default();

        for (func, expected_1001, expected_total) in [
            (AggregateFunc::Sum, 300.0, 450.0),
            (AggregateFunc::Count, 2.0, 5.0),
            (AggregateFunc::Average, 150.0, (150.0 + 60.0 + 30.0) / 3.0),
            (AggregateFunc::Max, 200.0, 200.0),
            (AggregateFunc::Min, 100.0, 30.0),
        ] {
            let opts = MergeOptions {
                mode: MergeMode::AggregateByKey,
                agg_key_columns: vec![title_key("编号")],
                agg_value_columns: vec![AggregateColumnSpec {
                    header_key: title_key("金额"),
                    title: "金额".into(),
                    func,
                }],
                include_grand_total: true,
                ..Default::default()
            };
            let res = execute_sources(&sources, DateSystem::D1900, &opts, &ctl).unwrap();
            assert_eq!(res.total_rows, 3, "1001 / 001 / 1 三组互不串组 ({func:?})");
            let out = &res.sheets[0];
            assert_eq!(out.value(1, 0), Value::text("1001"));
            assert_eq!(out.value(2, 0), Value::text("001"), "前导零编码保持文本");
            assert_eq!(out.value(3, 0), Value::Number(1.0));
            assert_eq!(out.value(1, 1), Value::Number(expected_1001));
            assert_eq!(out.value(4, 0).display(), "总计");
            if let Value::Number(got_total) = out.value(4, 1) {
                assert!((got_total - expected_total).abs() < 1e-9, "{func:?}: {got_total} vs {expected_total}");
            } else {
                panic!("总计格应为数值 ({func:?})");
            }
            assert!(out.formula_of(4, 1).is_some(), "总计行应带公式");
        }
    }

    #[test]
    fn date_system_conversion_normalizes_1904_into_1900_in_stack_and_combine_modes() {
        let mut wb1900 = Workbook::new_blank();
        let d1900 = wb1900.styles.intern(CellStyle {
            format: "yyyy-mm-dd".into(),
            ..Default::default()
        });
        wb1900.sheets[0].name = "A".into();
        wb1900.sheets[0].set(0, 0, text_cell("日期"));
        wb1900.sheets[0].set(1, 0, num(45001.0)); // 2023-03-16
        wb1900.sheets[0].set_style(1, 0, d1900);

        let mut wb1904 = Workbook::new_blank();
        wb1904.date_system = DateSystem::D1904;
        let d1904 = wb1904.styles.intern(CellStyle {
            format: "yyyy/m/d".into(),
            ..Default::default()
        });
        wb1904.sheets[0].name = "B".into();
        wb1904.sheets[0].set(0, 0, text_cell("日期"));
        wb1904.sheets[0].set(1, 0, num(43539.0)); // 同一天 2023-03-16 in 1904
        wb1904.sheets[0].set_style(1, 0, d1904);

        let sources = [
            src("1900.xlsx", "1900", &wb1900, 0),
            src("1904.xlsx", "1904", &wb1904, 0),
        ];
        let ctl = SplitControl::default();

        // 纵向合并模式
        let res = execute_sources(
            &sources,
            DateSystem::D1900,
            &MergeOptions {
                include_source_cols: false,
                ..Default::default()
            },
            &ctl,
        )
        .unwrap();
        assert_eq!(res.sheets[0].value(1, 0), Value::Number(45001.0));
        assert_eq!(res.sheets[0].value(2, 0), Value::Number(45001.0));
        assert_eq!(res.styles.get(res.sheets[0].style_of(2, 0)).format, "yyyy/m/d");

        // 合为多表模式
        let res2 = execute_sources(
            &sources,
            DateSystem::D1900,
            &MergeOptions {
                mode: MergeMode::CombineAsSheets,
                sheet_name_prefix: true,
                ..Default::default()
            },
            &ctl,
        )
        .unwrap();
        assert_eq!(res2.sheets.len(), 2);
        assert_eq!(res2.sheets[0].name, "1900-A");
        assert_eq!(res2.sheets[1].name, "1904-B");
        assert_eq!(res2.sheets[1].value(1, 0), Value::Number(45001.0));
    }

    #[test]
    fn combine_as_sheets_preserves_structure_styles_merges_images_and_31_char_dedup() {
        let mut wb1 = Workbook::new_blank();
        let fill_sid = wb1.styles.intern(CellStyle {
            fill: Some([255, 240, 200]),
            bold: true,
            ..Default::default()
        });
        wb1.sheets[0].name = "这是一张名字特别长的财务明细工作表名称".into();
        wb1.sheets[0].set(0, 0, text_cell("标题"));
        wb1.sheets[0].set_style(0, 0, fill_sid);
        wb1.sheets[0].merges.merge_range(0, 0, 0, 2);
        wb1.sheets[0].cols.set(0, 160.0);
        wb1.sheets[0].rows.set(0, 32.0);
        wb1.sheets[0].set(1, 0, text_cell("P1"));
        wb1.sheets[0].set(
            1,
            1,
            Cell {
                value: Value::text("照片"),
                formula: Some("_xlfn.DISPIMG(A2,1)".into()),
            },
        );
        let img = CellImage {
            data: Arc::new(vec![9, 8, 7, 6]),
            ext: "png".into(),
            alt: "照片".into(),
            width: 4,
            height: 4,
        };
        wb1.cell_images.insert("P1".into(), img.clone());

        let sources = [
            src("很长的分公司名称2024年度汇总表.xlsx", "很长的分公司名称2024年度汇总表", &wb1, 0),
            src("很长的分公司名称2024年度汇总表.xlsx", "很长的分公司名称2024年度汇总表", &wb1, 0),
        ];
        let ctl = SplitControl::default();
        let res = execute_sources(
            &sources,
            DateSystem::D1900,
            &MergeOptions {
                mode: MergeMode::CombineAsSheets,
                sheet_name_prefix: true,
                ..Default::default()
            },
            &ctl,
        )
        .unwrap();
        assert_eq!(res.sheets.len(), 2);
        assert!(res.sheets[0].name.chars().count() <= 31);
        assert!(res.sheets[1].name.chars().count() <= 31);
        assert_ne!(res.sheets[0].name, res.sheets[1].name);
        assert_eq!(res.sheets[0].merges.len(), 1);
        assert!((res.sheets[0].cols.size(0) - 160.0).abs() < 0.01);
        assert!((res.sheets[0].rows.size(0) - 32.0).abs() < 0.01);
        assert_eq!(res.styles.get(res.sheets[0].style_of(0, 0)).fill, Some([255, 240, 200]));
        assert_eq!(
            res.sheets[0].formula_of(1, 1),
            Some("_xlfn.DISPIMG(\"P1\",1)")
        );
        assert_eq!(res.images.get("P1"), Some(&img));
    }

    #[test]
    fn folder_scan_filters_temp_files_supports_subfolders_and_padded_csv() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("子目录");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(dir.path().join("~$锁定.xlsx"), b"lock").unwrap();
        std::fs::write(dir.path().join(".~CELLAN_tmp.xlsx"), b"tmp").unwrap();
        std::fs::write(dir.path().join("说明.txt"), b"ignore").unwrap();
        std::fs::write(dir.path().join("a.csv"), "编码,金额\n001,10\n002,20\n").unwrap();
        std::fs::write(sub.join("b.tsv"), "编码\t金额\n003\t30\n").unwrap();

        let ctl = SplitControl::default();
        let shallow = scan_folder_files(dir.path(), false, &ctl).unwrap();
        assert_eq!(shallow.files.len(), 1);
        assert_eq!(shallow.skipped_temp, 2);

        let deep = scan_folder_files(dir.path(), true, &ctl).unwrap();
        assert_eq!(deep.files.len(), 2);

        let book_a = load_external_workbook(&deep.files[0], &ctl).unwrap();
        let book_b = load_external_workbook(&deep.files[1], &ctl).unwrap();
        assert_eq!(book_a.sheets[0].value(1, 0), Value::text("001"));
        assert_eq!(book_b.sheets[0].value(1, 0), Value::text("003"));

        let sources = [
            src("a.csv", "a", &book_a, 0),
            src("b.tsv", "b", &book_b, 0),
        ];
        let res = execute_sources(
            &sources,
            DateSystem::D1900,
            &MergeOptions {
                include_source_cols: false,
                ..Default::default()
            },
            &ctl,
        )
        .unwrap();
        assert_eq!(res.total_rows, 3);
        assert_eq!(res.sheets[0].value(1, 0), Value::text("001"));
        assert_eq!(res.sheets[0].value(3, 0), Value::text("003"));
    }

    #[test]
    fn cancellation_and_empty_error_cases_stop_cleanly() {
        let s = make_sheet("空", 0, &[]);
        let wb = make_book(vec![s]);
        let sources = [src("empty.xlsx", "empty", &wb, 0)];
        let ctl = SplitControl::default();
        assert!(execute_sources(&[], DateSystem::D1900, &MergeOptions::default(), &ctl).is_err());
        assert!(execute_sources(&sources, DateSystem::D1900, &MergeOptions::default(), &ctl).is_err());

        let s_ok = make_sheet("数据", 0, &[&["列1"], &["值1"]]);
        let wb_ok = make_book(vec![s_ok]);
        let ok_src = [src("ok.xlsx", "ok", &wb_ok, 0)];
        ctl.cancel();
        assert!(execute_sources(&ok_src, DateSystem::D1900, &MergeOptions::default(), &ctl).is_err());
        assert!(preview_sources(&ok_src, DateSystem::D1900, &MergeOptions::default(), &ctl).is_err());
    }

    #[test]
    fn duplicate_headers_multi_level_headers_manual_row_and_vertical_merges() {
        // 表1：两级合并表头 + 纵向合并分类列
        let mut s1 = make_sheet(
            "明细1",
            0,
            &[
                &["基础", "", "金额", "金额"],
                &["部门", "单号", "一月", "二月"],
                &["市场", "'01", "10", "20"],
                &["", "'02", "30", "40"],
            ],
        );
        s1.merges.merge_range(0, 0, 0, 1);
        s1.merges.merge_range(2, 0, 3, 0);

        // 表2：相同结构，且验证单表内重名表头安全区分
        let s2 = make_sheet(
            "明细2",
            0,
            &[
                &["说明"],
                &["备注", "备注", "金额"],
                &["首条", "附注", "55"],
            ],
        );
        let wb = make_book(vec![s1, s2]);
        let ctl = SplitControl::default();

        // 表1两级表头合并
        let res1 = execute_sources(
            &[src("a.xlsx", "a", &wb, 0)],
            DateSystem::D1900,
            &MergeOptions {
                include_source_cols: false,
                ..Default::default()
            },
            &ctl,
        )
        .unwrap();
        let out1 = &res1.sheets[0];
        assert_eq!(out1.value(0, 0).display(), "基础 / 部门");
        assert_eq!(out1.value(0, 2).display(), "金额 / 一月");
        assert_eq!(out1.value(0, 3).display(), "金额 / 二月");
        assert_eq!(out1.value(2, 0).display(), "市场", "纵向合并分类格自动承接上方值");

        // 表2手动指定表头行 = 第 2 行，且两个「备注」列不冲突报错
        let res2 = execute_sources(
            &[src("a.xlsx", "a", &wb, 1)],
            DateSystem::D1900,
            &MergeOptions {
                header_mode: HeaderMode::ManualRow(2),
                include_source_cols: false,
                ..Default::default()
            },
            &ctl,
        )
        .unwrap();
        let out2 = &res2.sheets[0];
        assert_eq!(out2.value(0, 0).display(), "备注");
        assert_eq!(out2.value(0, 1).display(), "备注 (2)");
        assert_eq!(out2.value(1, 0).display(), "首条");
        assert_eq!(out2.value(1, 1).display(), "附注");
        assert_eq!(out2.value(1, 2), Value::Number(55.0));

        // 手动表头行超出某表行数时不崩溃
        assert!(
            execute_sources(
                &[src("a.xlsx", "a", &wb, 1)],
                DateSystem::D1900,
                &MergeOptions {
                    header_mode: HeaderMode::ManualRow(50),
                    ..Default::default()
                },
                &ctl,
            )
            .is_err()
        );
    }

    #[test]
    fn snapshot_filter_recalc_and_multi_key_aggregate_respect_16_digit_ids() {
        let mut s_keep = make_sheet(
            "销售明细",
            0,
            &[
                &["部门", "卡号", "金额"],
                &["华东", "'6222021234567890123", ""],
                &["华东", "6222021234567890000", "20"],
            ],
        );
        // 待重算公式
        s_keep.set(
            1,
            2,
            Cell {
                value: Value::Number(0.0),
                formula: Some("=10+5".into()),
            },
        );
        let s_skip = make_sheet("参数说明", 0, &[&["部门", "金额"], &["跳过", "999"]]);
        let mut cur = make_book(vec![s_keep, s_skip]);
        cur.calc_pending = true;
        let ids: Vec<u64> = cur.sheets.iter().map(|s| s.identity).collect();

        let snap = MergeSnapshot {
            current_book: cur,
            current_title: "当前.xlsx".into(),
            current_stem: "当前".into(),
            current_recalc: true,
            current_sheet_ids: ids,
            external_books: Vec::new(),
        };
        let opts = MergeOptions {
            mode: MergeMode::AggregateByKey,
            sheet_name_filter: "明细".into(),
            agg_key_columns: vec!["部门".into(), "卡号".into()],
            agg_default_func: AggregateFunc::Sum,
            include_grand_total: false,
            ..Default::default()
        };
        let ctl = SplitControl::default();
        let res = execute_on_snapshot(snap, &opts, &ctl, None).unwrap();
        assert_eq!(res.source_tables, 1, "只合并名称包含「明细」的表");
        assert_eq!(res.total_rows, 2, "16 位以上长数字不得与文本卡号误合并");
        let out = &res.sheets[0];
        assert_eq!(out.value(1, 2), Value::Number(15.0), "汇总前应完成待处理公式重算");
        assert_eq!(out.value(2, 2), Value::Number(20.0));
        assert!(out.cols.size(0) >= crate::layout::DEFAULT_COL_W);
        assert!(out.cols.size(2) >= crate::layout::DEFAULT_COL_W);
    }

    #[test]
    fn combine_as_sheets_saved_xlsx_delta_save_clears_provenance_and_materializes_pictures() {
        let dir = tempfile::tempdir().unwrap();
        let base_path = dir.path().join("base.xlsx");
        let ext_path = dir.path().join("external.xlsx");

        // 1. 构造并落盘基准工作簿 base.xlsx（重开后带 base_package 与 source_part）
        let mut base_wb = Workbook::new_blank();
        base_wb.sheets[0].name = "原表".into();
        base_wb.sheets[0].set(0, 0, text_cell("基准字段"));
        base_wb.sheets[0].set(1, 0, num(42.0));
        crate::xlsx::save_atomic(&base_path, &base_wb).unwrap();
        let mut loaded_base = crate::xlsx::load(&base_path).unwrap();
        assert!(loaded_base.path.is_some());
        assert!(loaded_base.sheets[0].source_part.is_some());

        // 2. 构造并落盘外部工作簿 external.xlsx（含样式、合并与落盘浮动图片）
        let mut ext_wb = Workbook::new_blank();
        let ext_fill = ext_wb.styles.intern(CellStyle {
            fill: Some([220, 238, 255]),
            bold: true,
            ..Default::default()
        });
        ext_wb.sheets[0].name = "外部表".into();
        ext_wb.sheets[0].set(0, 0, text_cell("外部标题"));
        ext_wb.sheets[0].set_style(0, 0, ext_fill);
        ext_wb.sheets[0].set(1, 0, num(99.0));
        ext_wb.sheets[0].merges.merge_range(0, 0, 0, 1);
        ext_wb.sheets[0].cols.set(0, 180.0);
        // 最小合法 1×1 PNG 字节
        let png_bytes = Arc::new(vec![
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00,
            0x00, 0x90, 0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08,
            0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D,
            0xB0, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ]);
        ext_wb.sheets[0].pictures.push(crate::pic::Picture {
            rect: (2, 0, 4, 2),
            off: [0; 4],
            part: "xl/media/image1.png".into(),
            data: Some(Arc::clone(&png_bytes)),
            ext: "png".into(),
            name: "外部图".into(),
            rot_deg: 0.0,
            crop: [0.0; 4],
            ..Default::default()
        });
        ext_wb.sheets[0].pictures_dirty = true;
        crate::xlsx::save_atomic(&ext_path, &ext_wb).unwrap();

        let ctl = SplitControl::default();
        let mut loaded_ext = load_external_workbook(&ext_path, &ctl).unwrap();
        assert!(loaded_ext.sheets[0].source_part.is_some());
        // 模拟仅通过 base_package 持有原包（path 为空）、且有待删图表历史，验证完整溯源剥离与图片物化
        loaded_ext.base_package = Some(crate::model::BasePackage::borrowed(ext_path.clone()));
        loaded_ext.path = None;
        loaded_ext.sheets[0]
            .deleted_charts
            .push(("xl/drawings/drawing1.xml".into(), "xl/charts/chart1.xml".into()));
        let ext_id = loaded_ext.sheets[0].identity;

        // 3. CombineAsSheets 合并外部工作表到已保存的 base.xlsx
        let snap = MergeSnapshot {
            current_book: loaded_base.clone(),
            current_title: "base.xlsx".into(),
            current_stem: "base".into(),
            current_recalc: false,
            current_sheet_ids: Vec::new(),
            external_books: vec![ExternalBookSnapshot {
                path: ext_path.clone(),
                file_name: "external.xlsx".into(),
                file_stem: "external".into(),
                book: Arc::new(loaded_ext),
                selected_sheet_ids: vec![ext_id],
            }],
        };
        let opts = MergeOptions {
            mode: MergeMode::CombineAsSheets,
            sheet_name_prefix: true,
            target: MergeTarget::CurrentWorkbook,
            ..Default::default()
        };
        let res = execute_on_snapshot(snap, &opts, &ctl, None).unwrap();
        assert_eq!(res.sheets.len(), 1);
        let imported = &res.sheets[0];
        assert!(imported.source_part.is_none(), "必须清空外来 source_part");
        assert!(imported.source_cells.is_none(), "必须清空外来 source_cells");
        assert!(imported.saved_cells.is_none(), "必须清空外来 saved_cells");
        assert!(!imported.source_needs_dom_repair);
        assert!(imported.biff8_origin.is_none());
        assert!(imported.biff8_imports.is_none());
        assert!(imported.audit_sheet_idx.is_none());
        assert!(imported.deleted_charts.is_empty(), "必须清空外来 deleted_charts");
        assert_eq!(imported.pictures.len(), 1);
        assert!(
            imported.pictures[0].data.is_some(),
            "应通过 base_package 物化外部延迟加载浮动图片"
        );

        // 4. 合并到带 base_package 的工作簿后增量保存并重开，验证原表与导入表均完好
        let settled = sheet_split::settle_sheets(
            res.sheets,
            &res.styles,
            &loaded_base.sheets,
            &mut loaded_base.styles,
        );
        let insert_idx = loaded_base.sheets.len();
        assert!(crate::sheet_ops::insert_sheets(
            &mut loaded_base,
            insert_idx,
            settled
        ));
        crate::xlsx::save_atomic(&base_path, &loaded_base).unwrap();

        let reopened = crate::xlsx::load(&base_path).unwrap();
        assert_eq!(reopened.sheets.len(), 2);
        assert_eq!(reopened.sheets[0].name, "原表");
        assert_eq!(reopened.sheets[0].value(0, 0).display(), "基准字段");
        assert_eq!(reopened.sheets[0].value(1, 0), Value::Number(42.0));
        assert_eq!(reopened.sheets[1].name, "external-外部表");
        assert_eq!(reopened.sheets[1].value(0, 0).display(), "外部标题");
        assert_eq!(reopened.sheets[1].value(1, 0), Value::Number(99.0));
        assert_eq!(reopened.sheets[1].merges.len(), 1);
        assert_eq!(
            reopened.styles.get(reopened.sheets[1].style_of(0, 0)).fill,
            Some([220, 238, 255])
        );
        assert_eq!(reopened.sheets[1].pictures.len(), 1);
    }

    #[test]
    fn merged_column_widths_use_pixel_units_and_preserve_wide_source_columns() {
        let mut s1 = make_sheet("一月", 0, &[&["部门", "金额"], &["市场", "100"]]);
        s1.cols.set(0, 180.0); // 180px 宽列
        let s2 = make_sheet("二月", 0, &[&["部门", "金额"], &["研发", "200"]]);
        let wb = make_book(vec![s1, s2]);
        let sources = [src("a.xlsx", "a", &wb, 0), src("a.xlsx", "a", &wb, 1)];
        let ctl = SplitControl::default();

        // 按表头纵向合并
        let by_hdr = execute_sources(&sources, DateSystem::D1900, &MergeOptions::default(), &ctl)
            .unwrap();
        let sh_hdr = &by_hdr.sheets[0];
        assert!(sh_hdr.cols.size(0) >= crate::layout::DEFAULT_COL_W, "来源工作簿列应为像素宽度");
        assert!(sh_hdr.cols.size(1) >= crate::layout::DEFAULT_COL_W, "来源工作表列应为像素宽度");
        assert!((sh_hdr.cols.size(2) - 180.0).abs() < 0.01, "应保留 180px 源列宽而非截成 60");
        assert!(sh_hdr.cols.size(3) >= crate::layout::DEFAULT_COL_W, "默认列宽应保持 >= 72px");

        // 按列位置纵向合并
        let by_pos = execute_sources(
            &sources,
            DateSystem::D1900,
            &MergeOptions {
                mode: MergeMode::ByColumnPosition,
                ..Default::default()
            },
            &ctl,
        )
        .unwrap();
        let sh_pos = &by_pos.sheets[0];
        assert!(sh_pos.cols.size(0) >= crate::layout::DEFAULT_COL_W);
        assert!(sh_pos.cols.size(1) >= crate::layout::DEFAULT_COL_W);
        assert!((sh_pos.cols.size(2) - 180.0).abs() < 0.01);
        assert!(sh_pos.cols.size(3) >= crate::layout::DEFAULT_COL_W);

        // 按表头汇总
        let agg = execute_sources(
            &sources,
            DateSystem::D1900,
            &MergeOptions {
                mode: MergeMode::AggregateByKey,
                ..Default::default()
            },
            &ctl,
        )
        .unwrap();
        let sh_agg = &agg.sheets[0];
        assert!(sh_agg.cols.size(0) >= crate::layout::DEFAULT_COL_W);
        assert!(sh_agg.cols.size(1) >= crate::layout::DEFAULT_COL_W);
    }

    #[test]
    fn combine_as_sheets_hydrates_lazy_pictures_from_encrypted_xlsx_and_office_source() {
        const PNG_1X1: &[u8] = &[
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A,
            0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
            0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01,
            0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53,
            0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41,
            0x54, 0x08, 0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00,
            0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D,
            0xB0, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E,
            0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        let dir = tempfile::tempdir().unwrap();
        let ctl = SplitControl::default();

        // 1. 加密 .xlsx：移除 decrypted 缓存且 pic.data == None，验证通过 open_media_zip_source() 解密水合图片
        let enc_path = dir.path().join("encrypted_pic.xlsx");
        let mut enc_wb = Workbook::new_blank();
        enc_wb.sheets[0].name = "机密图".into();
        enc_wb.sheets[0].set(0, 0, text_cell("编号"));
        enc_wb.sheets[0].pictures.push(crate::pic::Picture {
            rect: (1, 1, 3, 3),
            off: [0; 4],
            part: "xl/media/image1.png".into(),
            data: Some(Arc::new(PNG_1X1.to_vec())),
            ext: "png".into(),
            name: "EncPic".into(),
            rot_deg: 0.0,
            crop: [0.0; 4],
            ..Default::default()
        });
        enc_wb.sheets[0].pictures_dirty = true;
        enc_wb.encryption = Some(crate::crypto::EncryptionSettings::new("secret99"));
        crate::xlsx::save_atomic(&enc_path, &enc_wb).unwrap();

        let mut loaded_enc =
            crate::xlsx::load_with_password(&enc_path, "secret99").unwrap();
        loaded_enc.decrypted = None;
        loaded_enc.base_package = None;
        for pic in &mut loaded_enc.sheets[0].pictures {
            pic.data = None;
        }
        assert_eq!(loaded_enc.sheets[0].pictures.len(), 1);
        assert!(loaded_enc.sheets[0].pictures[0].data.is_none());

        // 2. office_source 归一化包：wb.path 指向非 xlsx 原文件（如 .ods/.xls），真实媒体位于 office_source.normalized
        let norm_path = dir.path().join("normalized_office.xlsx");
        let mut norm_wb = Workbook::new_blank();
        norm_wb.sheets[0].name = "兼容图".into();
        norm_wb.sheets[0].set(0, 0, text_cell("来源"));
        norm_wb.sheets[0].pictures.push(crate::pic::Picture {
            rect: (1, 1, 3, 3),
            off: [0; 4],
            part: "xl/media/image1.png".into(),
            data: Some(Arc::new(PNG_1X1.to_vec())),
            ext: "png".into(),
            name: "OfficePic".into(),
            rot_deg: 0.0,
            crop: [0.0; 4],
            ..Default::default()
        });
        norm_wb.sheets[0].pictures_dirty = true;
        crate::xlsx::save_atomic(&norm_path, &norm_wb).unwrap();

        let dummy_xls = dir.path().join("legacy_source.xls");
        std::fs::write(&dummy_xls, b"not-a-zip-cfb-placeholder").unwrap();
        let mut office_wb = crate::xlsx::load(&norm_path).unwrap();
        office_wb.path = Some(dummy_xls);
        office_wb.decrypted = None;
        office_wb.base_package = None;
        office_wb.office_source = Some(Arc::new(crate::office_compat::Source {
            original_digest: [0u8; 32],
            normalized: norm_path.clone(),
            has_normalized: true,
            attachments: None,
            native_properties: None,
            simple_biff_source: false,
            wps_origin: false,
            password_mode: None,
            delegated_full_rewrite: false,
            _directory: None,
        }));
        for pic in &mut office_wb.sheets[0].pictures {
            pic.data = None;
        }

        let sources = [
            src("encrypted_pic.xlsx", "encrypted_pic", &loaded_enc, 0),
            src("legacy_source.xls", "legacy_source", &office_wb, 0),
        ];
        let opts = MergeOptions {
            mode: MergeMode::CombineAsSheets,
            sheet_name_prefix: true,
            ..Default::default()
        };
        let res = execute_sources(&sources, DateSystem::D1900, &opts, &ctl).unwrap();
        assert_eq!(res.sheets.len(), 2);
        assert!(res.warnings.is_empty(), "不应丢图告警：{:?}", res.warnings);
        assert_eq!(
            res.sheets[0].pictures.len(),
            1,
            "加密 .xlsx 延迟浮动图片必须被水合保留"
        );
        assert_eq!(
            res.sheets[0].pictures[0].data.as_deref().map(Vec::as_slice),
            Some(PNG_1X1)
        );
        assert_eq!(
            res.sheets[1].pictures.len(),
            1,
            "office_source 延迟浮动图片必须被水合保留"
        );
        assert_eq!(
            res.sheets[1].pictures[0].data.as_deref().map(Vec::as_slice),
            Some(PNG_1X1)
        );
    }

    #[test]
    fn merge_build_detached_workbook_propagates_encryption_and_host_password() {
        let ctl = SplitControl::default();

        // 1. 单一打开密码来源 -> 新工作簿继承相同打开密码
        let mut enc_a = make_book(vec![make_sheet("一月", 0, &[&["项", "金额"], &["A", "10"]])]);
        enc_a.encryption = Some(crate::crypto::EncryptionSettings::new("pw-alpha"));
        let plain_b = make_book(vec![make_sheet("二月", 0, &[&["项", "金额"], &["B", "20"]])]);
        let res_single = execute_sources(
            &[src("a.xlsx", "a", &enc_a, 0), src("b.xlsx", "b", &plain_b, 0)],
            DateSystem::D1900,
            &MergeOptions::default(),
            &ctl,
        )
        .unwrap();
        let out_single = build_detached_workbook(res_single, DateSystem::D1900, "合并".into());
        assert_eq!(
            out_single.encryption.as_ref().map(|e| e.password.as_str()),
            Some("pw-alpha")
        );
        assert!(!out_single.host_has_open_password);

        // 2. 协作受邀加密来源（host_has_open_password == true）-> 新工作簿保留 host_has_open_password
        let mut guest_wb = make_book(vec![make_sheet("共享", 0, &[&["项", "金额"], &["C", "30"]])]);
        guest_wb.host_has_open_password = true;
        let res_guest = execute_sources(
            &[src("shared.xlsx", "shared", &guest_wb, 0)],
            DateSystem::D1900,
            &MergeOptions::default(),
            &ctl,
        )
        .unwrap();
        let out_guest = build_detached_workbook(res_guest, DateSystem::D1900, "合并".into());
        assert!(out_guest.encryption.is_none());
        assert!(out_guest.host_has_open_password);

        // 3. 两个不同打开密码来源 -> 不静默降级明文，标记 host_has_open_password 迫使保存前确认加密
        let mut enc_b = make_book(vec![make_sheet("二月", 0, &[&["项", "金额"], &["D", "40"]])]);
        enc_b.encryption = Some(crate::crypto::EncryptionSettings::new("pw-beta"));
        let res_multi = execute_sources(
            &[src("a.xlsx", "a", &enc_a, 0), src("b.xlsx", "b", &enc_b, 0)],
            DateSystem::D1900,
            &MergeOptions::default(),
            &ctl,
        )
        .unwrap();
        let out_multi = build_detached_workbook(res_multi, DateSystem::D1900, "合并".into());
        assert!(out_multi.encryption.is_none());
        assert!(out_multi.host_has_open_password);
    }

    #[cfg(windows)]
    #[test]
    fn scan_folder_files_handles_directory_junction_cycle_without_looping_or_duplicates() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let sub = root.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(root.join("a.xlsx"), b"x").unwrap();
        std::fs::write(sub.join("b.csv"), b"k,v\n1,2\n").unwrap();

        // 在 sub 下创建指回 root 的 NTFS 联接点环，以及指回 sub 的重复联接点
        let loop_back = sub.join("loop_to_root");
        let alias_sub = root.join("alias_sub");
        let ok1 = std::process::Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &loop_back.to_string_lossy(),
                &root.to_string_lossy(),
            ])
            .status()
            .is_ok_and(|s| s.success());
        let ok2 = std::process::Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &alias_sub.to_string_lossy(),
                &sub.to_string_lossy(),
            ])
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok1 && ok2, "creating NTFS junction for cycle test failed");

        let ctl = SplitControl::default();
        let scan = scan_folder_files(&root, true, &ctl).unwrap();
        assert!(!scan.truncated);
        assert_eq!(
            scan.files.len(),
            2,
            "带联接点环与别名目录时每个文件最多只应扫入一次：{:?}",
            scan.files
        );
        // 清理联接点避免 tempdir 删除异常
        let _ = std::fs::remove_dir(&loop_back);
        let _ = std::fs::remove_dir(&alias_sub);
    }

    #[test]
    fn combine_sheets_keeps_local_date_formula_live_after_cross_epoch_roundtrip() {
        use crate::{formula::recalc_all_force, xlsx};
        use DateSystem::{D1900, D1904};
        let temp = tempfile::tempdir().unwrap();
        for from in [D1900, D1904] {
            let mut w = make_book(vec![make_sheet("Data", 0, &[&["2024"]])]);
            w.date_system = from;
            let date = w.styles.intern(CellStyle {
                format: "yyyy-mm-dd hh:mm".into(),
                ..Default::default()
            });
            for (c, text) in [(1, "=DATE(A1,2,1)+0.5"), (2, "=A1*2")] {
                w.sheet_mut(0).set(
                    0,
                    c,
                    Cell {
                        value: Value::Empty,
                        formula: Some(text.into()),
                    },
                );
            }
            w.sheet_mut(0).set_style(0, 1, date);
            recalc_all_force(&mut w);
            let p = temp.path().join(format!("source-{from:?}.xlsx"));
            xlsx::save_atomic(&p, &w).unwrap();
            let w = xlsx::load(&p).unwrap();
            assert_eq!(w.display_cell(0, 0, 1), "2024-02-01 12:00");
            for to in [D1900, D1904] {
                let opts = MergeOptions {
                    mode: MergeMode::CombineAsSheets,
                    sheet_name_prefix: false,
                    target: MergeTarget::NewWorkbook,
                    ..Default::default()
                };
                let result = execute_sources(
                    &[src("source.xlsx", "source", &w, 0)],
                    to,
                    &opts,
                    &SplitControl::default(),
                )
                .unwrap();
                let mut out = build_detached_workbook(result, to, "Result".into());
                assert_eq!(out.display_cell(0, 0, 1), "2024-02-01 12:00");
                assert!(out.sheet(0).formula_of(0, 1).is_some(), "{from:?}->{to:?}");
                out.sheet_mut(0).set(0, 0, num(2028.));
                recalc_all_force(&mut out);
                let check = |x: &Workbook| {
                    assert_eq!(x.date_system, to);
                    assert_eq!(
                        x.sheet(0).value(0, 1),
                        Value::Number(if to == D1900 { 46784.5 } else { 45322.5 })
                    );
                    assert_eq!(x.display_cell(0, 0, 1), "2028-02-01 12:00");
                    assert!(x.sheet(0).formula_of(0, 1).is_some());
                    assert!(x.sheet(0).formula_of(0, 2).is_some());
                    assert_eq!(x.sheet(0).value(0, 2), Value::Number(4056.));
                };
                check(&out);
                let file = temp.path().join(format!("out-{from:?}-{to:?}.xlsx"));
                xlsx::save_atomic(&file, &out).unwrap();
                let mut disk = xlsx::load(&file).unwrap();
                check(&disk);
                recalc_all_force(&mut disk);
                check(&disk);
            }
        }
    }

    #[test]
    fn explicit_date_min_max_converts_values_before_aggregation_without_shifting_plain_numbers() {
        use DateSystem::{D1900, D1904};
        for date in [true, false] {
            let book = |epoch, raw: &str| {
                let mut w = make_book(vec![make_sheet(
                    "Data",
                    0,
                    &[&["编号", "金额"], &["A", raw]],
                )]);
                w.date_system = epoch;
                if date {
                    let id = w.styles.intern(CellStyle {
                        format: "yyyy-mm-dd".into(),
                        ..Default::default()
                    });
                    w.sheet_mut(0).set_style(1, 1, id);
                }
                w
            };
            let a = book(D1900, "45001");
            let b = book(D1904, "43540");
            for to in [D1900, D1904] {
                let [minimum, maximum] = if !date {
                    [43540., 45001.]
                } else if to == D1900 {
                    [45001., 45002.]
                } else {
                    [43539., 43540.]
                };
                for (first, second) in [(&a, &b), (&b, &a)] {
                    let inputs = [src("a.xlsx", "a", first, 0), src("b.xlsx", "b", second, 0)];
                    for (func, expected) in
                        [(AggregateFunc::Min, minimum), (AggregateFunc::Max, maximum)]
                    {
                        let opts = MergeOptions {
                            mode: MergeMode::AggregateByKey,
                            header_mode: HeaderMode::ManualRow(1),
                            include_source_cols: false,
                            include_grand_total: false,
                            target: MergeTarget::NewWorkbook,
                            agg_key_columns: vec!["编号".into()],
                            agg_value_columns: vec![AggregateColumnSpec {
                                header_key: "金额".into(),
                                title: "金额".into(),
                                func,
                            }],
                            ..Default::default()
                        };
                        let result =
                            execute_sources(&inputs, to, &opts, &SplitControl::default()).unwrap();
                        let out = build_detached_workbook(result, to, "Result".into());
                        assert_eq!(
                            out.sheet(0).value(1, 1),
                            Value::Number(expected),
                            "date={date} first={:?} to={to:?} func={func:?}",
                            first.date_system
                        );
                        let dir = tempfile::tempdir().unwrap();
                        let path = dir.path().join("aggr.xlsx");
                        crate::xlsx::save_atomic(&path, &out).unwrap();
                        let saved = crate::xlsx::load(&path).unwrap();
                        assert_eq!(saved.date_system, to);
                        assert_eq!(saved.sheet(0).value(1, 1), Value::Number(expected));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod aggregate_cost_tests {
    use super::*;
    use crate::capacity::expansion_cost::observe;

    fn src<'a>(wb: &'a Workbook, name: &str) -> MergeSource<'a> {
        MergeSource {
            book_label: format!("{name}.xlsx"),
            book_stem: name.into(),
            book: wb,
            sheet_index: 0,
            is_current_book: false,
        }
    }

    #[test]
    fn grouped_merge_without_totals_does_not_retain_a_second_numeric_grid() {
        assert!(check_aggregate_layout(1_000, 1, 200, false).is_ok());
        assert!(check_aggregate_layout(10_000, 1, 500, false).is_err());
        assert!(check_aggregate_layout(usize::MAX, 1, 1, true).is_err());
        assert!(check_aggregate_layout(1, usize::MAX, 1, true).is_err());
        assert!(crate::capacity::report_add::<u64>(0, usize::MAX, 2).is_err());
        let mut x = Workbook::new_blank();
        let mut y = Workbook::new_blank();
        let number = |n: u32| Cell { value: Value::Number(n as f64), formula: None };
        x.sheets[0].set(0, 0, text_cell("编号"));
        x.sheets[0].set(0, 1, text_cell("金额"));
        for i in 1..=36 {
            x.sheets[0].set(i, 0, number(i));
            x.sheets[0].set(i, 1, number(i));
        }
        y.sheets[0].set(0, 0, text_cell("编号"));
        y.sheets[0].set(1, 0, text_cell("1"));
        for j in 1..=12 {
            y.sheets[0].set(0, j, text_cell(&format!("额{j}")));
            y.sheets[0].set(1, j, number(j));
        }
        let data = [src(&x, "甲"), src(&y, "乙")];
        let sys = DateSystem::D1900;
        for totals in [true, false] {
            let opts = MergeOptions {
                mode: MergeMode::AggregateByKey,
                header_mode: HeaderMode::ManualRow(1),
                include_source_cols: false,
                sheet_name_prefix: false,
                agg_key_columns: vec!["编号".into()],
                agg_value_columns: vec![],
                agg_default_func: AggregateFunc::Sum,
                include_grand_total: totals,
                target: MergeTarget::NewWorkbook,
                ..Default::default()
            };
            let stopped = SplitControl::default();
            stopped.cancel();
            assert!(execute_sources(&data, sys, &opts, &stopped).is_err());
            let ctl = SplitControl::default();
            let pre = preview_sources(&data, sys, &opts, &ctl).unwrap();
            assert_eq!((pre.estimated_rows, pre.estimated_cols), (36, 14));
            assert_eq!(pre.estimated_cells, (37 + usize::from(totals)) * 14);
            let (r, cost) = observe(None, || execute_sources(&data, sys, &opts, &ctl).unwrap());
            assert_eq!(r.sheets[0].len(), pre.estimated_cells);
            let mut out = build_detached_workbook(r, sys, "汇总".into());
            crate::formula::recalc_all_force(&mut out);
            let sheet = &out.sheets[0];
            assert_eq!(sheet.value(1, 1), Value::Number(1.0));
            assert_eq!(sheet.value(1, 13), Value::Number(12.0));
            assert_eq!(sheet.value(36, 13), Value::Number(0.0));
            if totals {
                assert_eq!(sheet.value(37, 1), Value::Number(666.0));
                assert_eq!(sheet.value(37, 13), Value::Number(12.0));
                assert!(sheet.formula_of(37, 1).is_some());
            } else {
                assert_eq!(sheet.value(37, 1), Value::Empty);
                assert!(sheet.formula_of(37, 1).is_none());
            }
            let buckets = cost.get("merge.buckets");
            let pushed = cost.get("merge.totals");
            let reserved = cost.get("merge.reserved");
            eprintln!("totals={totals} buckets={buckets} totals_folded={pushed} accumulator_slots={reserved}");
            // 稀疏桶同样允许。输出的 36 个金额和首条 12 列数值必须来源于实际累加。
            assert!((48..=36 * 13).contains(&buckets));
            let exact = cost.get("report.bytes");
            assert!(exact > 0);
            for limit in [exact, exact - 1] {
                let (plan, _) =
                    observe(Some(("report.layout", limit)), || preview_sources(&data, sys, &opts, &ctl));
                let (result, meter) =
                    observe(Some(("report.layout", limit)), || execute_sources(&data, sys, &opts, &ctl));
                assert_eq!(plan.is_ok(), limit == exact);
                assert_eq!(result.is_ok(), limit == exact);
                if limit < exact {
                    assert!(result.err().unwrap().to_string().contains("布局预算"));
                    assert!(meter.get("merge.buckets") <= 35 * 13);
                    assert_eq!(meter.get("merge.totals"), 0);
                }
            }
            if totals {
                assert_eq!((pushed, reserved), (36 * 13, 13));
            } else {
                assert_eq!((pushed, reserved), (0, 0));
            }
        }

        for i in 37..=900 {
            x.sheets[0].set(i, 0, number(i));
            x.sheets[0].set(i, 1, number(i));
        }
        for j in 13..=200 {
            y.sheets[0].set(0, j, text_cell(&format!("额{j}")));
            y.sheets[0].set(1, j, number(j));
        }
        let data = [src(&x, "甲"), src(&y, "乙")];
        let opts = MergeOptions {
            mode: MergeMode::AggregateByKey,
            header_mode: HeaderMode::ManualRow(1),
            include_source_cols: false,
            sheet_name_prefix: false,
            agg_key_columns: vec!["编号".into()],
            agg_value_columns: vec![],
            agg_default_func: AggregateFunc::Sum,
            include_grand_total: false,
            target: MergeTarget::NewWorkbook,
            ..Default::default()
        };
        let ctl = SplitControl::default();
        let (r, meter) = observe(None, || execute_sources(&data, sys, &opts, &ctl).unwrap());
        assert_eq!(r.sheets[0].len(), 182_002);
        assert_eq!(meter.get("merge.buckets"), 180_900);
        assert_eq!(meter.get("merge.reserved"), 0);
        assert_eq!(meter.get("merge.totals"), 0);
        assert_eq!(r.sheets[0].value(900, 1), Value::Number(900.));
        assert_eq!(r.sheets[0].value(1, 201), Value::Number(200.));
        eprintln!("900x201 buckets=180900 cells=182002 totals=0 layout={}", meter.get("report.bytes"));
        assert!(check_aggregate_layout(500_000, 1, 201, false).is_err());
    }
}
