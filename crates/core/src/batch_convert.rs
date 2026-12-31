//! WPS 级「批量格式转换（BatchConvert）」核心引擎。
//!
//! 职责边界：
//! - 仅依赖 `sheetcore` 内部模块（`other_book`、`xlsx`、`csv`、`print`、`formula`、`crypto` 等），
//!   PDF 字体包通过调用方注入的 [`PdfRenderFn`] 回调提供，保持零循环依赖；
//! - 支持单文件与整文件夹（可选递归）扫描，受 [`MAX_BATCH_FILES`] 上限保护，自动跳过
//!   `~$*` Office 临时锁文件与 `.~CELLAN` 目录；
//! - 支持批量转为 `.xlsx`、`.pdf`（整簿含书签目录 / 仅首张可见表）、`.csv`/`.tsv`
//!   （UTF-8 BOM / UTF-8 / GB18030，逗号/制表符/分号，首张可见表 / 全部可见表）；
//! - 采用同卷私有暂存目录 + 非覆盖原子重命名（`persist_noclobber`）：取消或失败不留半成品，
//!   `AutoRename` 自动追加 ` (2)` / ` (3)` 绝不覆盖已有文件，`SkipExisting` 安全跳过；
//! - 单文件故障严格隔离：加密文件、损坏文件、无可见表工作簿不会中断批次；
//! - 提供线程安全 [`ConvertControl`] 实时进度/状态快照，以及可审计 200+ 文件的
//!   [`build_report_sheet`] 转换报告表构造器。

use crate::crypto::OpenDenied;
use crate::csv::{self, Encoding};
use crate::model::{Cell, Sheet, Value, Workbook};
use crate::other_book::{self, AskPassword};
use crate::path_norm::{file_name_lossy_nfc, file_stem_lossy_nfc, normalize_nfc_owned};
use crate::print::PdfFontPack;
use crate::sheet_split::unique_file_stem;
use crate::style::{Border, BorderSide, CellStyle, StyleTable};
use crate::wps_data::text_cell;
use crate::xlsx::{PublishedFile, SaveTarget, StagedVersion, TakeBack};
use anyhow::{Context, Result, anyhow, bail, ensure};
use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Instant;

/// 单批转换最多容纳的文件数。
pub const MAX_BATCH_FILES: usize = 500;

/// 支持导入转换的源表格扩展名（与 `other_book::EXTENSIONS` 一致）。
pub const CONVERTIBLE_EXTENSIONS: &[&str] = other_book::EXTENSIONS;

/// 文件夹递归扫描最大目录深度，防止深层嵌套或符号链接循环。
const MAX_SCAN_DEPTH: usize = 64;

/// `AutoRename` 单文件名最大自动编号尝试次数。
const MAX_COLLISION_ATTEMPTS: u32 = 10_000;

/// 输入文件快速筛选芯片类型。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ExtFilter {
    /// 全部受支持格式（`.xlsx/.xlsm/.xls/.xlsb/.csv/.tsv`）
    #[default]
    All,
    /// 仅旧版 `.xls`
    XlsOnly,
    /// 仅文本表格 `.csv` / `.tsv`
    CsvOnly,
}

impl ExtFilter {
    /// 判断小写扩展名（不含 `.`）是否满足筛选条件。
    pub fn matches_ext(self, ext: &str) -> bool {
        let lower = ext.to_ascii_lowercase();
        if !CONVERTIBLE_EXTENSIONS
            .iter()
            .any(|supported| *supported == lower)
        {
            return false;
        }
        match self {
            Self::All => true,
            Self::XlsOnly => lower == "xls",
            Self::CsvOnly => matches!(lower.as_str(), "csv" | "tsv"),
        }
    }

    /// 判断路径扩展名是否满足筛选条件。
    pub fn matches_path(self, path: &Path) -> bool {
        path.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| self.matches_ext(ext))
    }
}

/// 目标输出格式。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ConvertFormat {
    #[default]
    Xlsx,
    Pdf,
    Csv,
    Tsv,
}

impl ConvertFormat {
    pub fn label_zh(self) -> &'static str {
        match self {
            Self::Xlsx => ".xlsx",
            Self::Pdf => ".pdf",
            Self::Csv => ".csv",
            Self::Tsv => ".tsv",
        }
    }
}

/// 批量转 PDF 的工作表范围。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PdfScope {
    /// 整本工作簿（全部可见工作表 + PDF 侧边栏书签目录）
    #[default]
    WholeWorkbook,
    /// 仅首张可见工作表
    FirstVisibleSheet,
}

/// 批量转 CSV / TSV 的工作表范围。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CsvSheetScope {
    /// 仅首张可见工作表（输出 `{文件名}.csv`）
    #[default]
    FirstVisibleSheet,
    /// 全部可见工作表（多张表时输出 `{文件名}_{表名}.csv`）
    AllVisibleSheets,
}

/// 批量转 CSV / TSV 的目标文本编码。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CsvEncodingOption {
    #[default]
    Utf8Bom,
    Utf8,
    Gb18030,
}

impl CsvEncodingOption {
    pub fn to_csv_encoding(self) -> (Encoding, bool) {
        match self {
            Self::Utf8Bom => (Encoding::Utf8, true),
            Self::Utf8 => (Encoding::Utf8, false),
            Self::Gb18030 => (Encoding::Gb18030, false),
        }
    }
}

/// 批量转 CSV / TSV 的字段分隔符。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CsvDelimiter {
    #[default]
    Comma,
    Tab,
    Semicolon,
}

impl CsvDelimiter {
    pub fn as_char(self) -> char {
        match self {
            Self::Comma => ',',
            Self::Tab => '\t',
            Self::Semicolon => ';',
        }
    }

    pub fn file_ext(self) -> &'static str {
        match self {
            Self::Tab => "tsv",
            Self::Comma | Self::Semicolon => "csv",
        }
    }
}

/// 输出目录存在同名文件时的冲突策略（两者均绝不覆盖已有文件）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CollisionPolicy {
    /// 自动追加 ` (2)`、` (3)` 编号防覆盖（默认）
    #[default]
    AutoRename,
    /// 直接跳过已有文件
    SkipExisting,
}

/// 批量转换完整配置。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConvertOptions {
    pub format: ConvertFormat,
    pub output_dir: PathBuf,
    /// 保持源文件夹相对子目录结构
    pub preserve_subfolders: bool,
    pub collision: CollisionPolicy,
    /// 转为 `.xlsx` 时是否在保存前重算公式缓存
    pub recalc_formulas: bool,
    pub pdf_scope: PdfScope,
    pub csv_scope: CsvSheetScope,
    pub csv_encoding: CsvEncodingOption,
    pub csv_delimiter: CsvDelimiter,
}

impl Default for ConvertOptions {
    fn default() -> Self {
        Self {
            format: ConvertFormat::Xlsx,
            output_dir: PathBuf::new(),
            preserve_subfolders: false,
            collision: CollisionPolicy::AutoRename,
            recalc_formulas: true,
            pdf_scope: PdfScope::WholeWorkbook,
            csv_scope: CsvSheetScope::FirstVisibleSheet,
            csv_encoding: CsvEncodingOption::Utf8Bom,
            csv_delimiter: CsvDelimiter::Comma,
        }
    }
}

impl ConvertOptions {
    /// 当前目标格式对应的文件扩展名（不含 `.`）。
    pub fn output_extension(&self) -> &'static str {
        match self.format {
            ConvertFormat::Xlsx => "xlsx",
            ConvertFormat::Pdf => "pdf",
            ConvertFormat::Csv => self.csv_delimiter.file_ext(),
            ConvertFormat::Tsv => "tsv",
        }
    }

    /// 结合分隔符解析后的实际输出格式（制表符分隔对应 `.tsv`）。
    pub fn resolved_format(&self) -> ConvertFormat {
        match self.format {
            ConvertFormat::Csv if self.csv_delimiter == CsvDelimiter::Tab => ConvertFormat::Tsv,
            other => other,
        }
    }

    fn effective_csv_delimiter(&self) -> CsvDelimiter {
        if self.format == ConvertFormat::Tsv {
            CsvDelimiter::Tab
        } else {
            self.csv_delimiter
        }
    }
}

/// 队列中的单个输入文件描述。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConvertInput {
    pub path: PathBuf,
    /// 相对于扫描根目录的子目录路径（单文件添加或根目录文件为空路径）
    pub rel_dir: PathBuf,
    /// NFC 归一化后的展示文件名
    pub file_name: String,
    /// 小写扩展名（不含 `.`）
    pub ext: String,
}

impl ConvertInput {
    pub fn from_path(path: PathBuf, rel_dir: PathBuf) -> Self {
        let file_name = file_name_lossy_nfc(&path)
            .unwrap_or_else(|| normalize_nfc_owned(&path.to_string_lossy()));
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        Self {
            path,
            rel_dir: sanitize_rel_dir(&rel_dir),
            file_name,
            ext,
        }
    }

    /// 展示路径：若来自子目录则附带相对路径前缀，否则仅文件名。
    pub fn display_label(&self) -> String {
        if self.rel_dir.as_os_str().is_empty() {
            self.file_name.clone()
        } else {
            let rel = normalize_nfc_owned(&self.rel_dir.to_string_lossy()).replace('\\', "/");
            format!("{rel}/{}", self.file_name)
        }
    }
}

/// 文件夹扫描结果。
#[derive(Clone, Debug, Default)]
pub struct FolderScanResult {
    pub items: Vec<ConvertInput>,
    /// Deduplication identities captured while scanning. These never grant
    /// access to files or replace validation at conversion time.
    pub keys: std::collections::HashMap<PathBuf, String>,
    pub truncated: bool,
    pub skipped_temp: usize,
    pub warnings: Vec<String>,
}

/// 单个文件的转换状态。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileStatus {
    Pending,
    Running,
    Done {
        outputs: Vec<PathBuf>,
        elapsed_ms: u64,
    },
    Partial {
        outputs: Vec<PathBuf>,
        elapsed_ms: u64,
        note: String,
    },
    Skipped(String),
    Failed(String),
}

/// 单条文件的最终执行记录。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileRecord {
    pub input: ConvertInput,
    pub status: FileStatus,
}

/// 整批执行统计摘要。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BatchSummary {
    pub total: usize,
    pub succeeded: usize,
    pub skipped: usize,
    pub failed: usize,
    pub pending: usize,
    pub output_files: usize,
    pub total_elapsed_ms: u64,
    pub cancelled: bool,
}

impl BatchSummary {
    /// Pending includes work that was cancelled before it could start.
    pub fn partial(&self) -> usize {
        self.total.saturating_sub(self.succeeded + self.failed + self.skipped + self.pending)
    }

    pub fn outcome_counts(&self, english: bool) -> String {
        let Self { succeeded, skipped, failed, .. } = self;
        let partial = match (self.partial(), english) {
            (0, _) => String::new(),
            (n, true) => format!(" / {n} partial"),
            (n, false) => format!(" / 部分完成 {n}"),
        };
        if english {
            format!("{succeeded} succeeded{partial} / {skipped} skipped / {failed} failed")
        } else {
            format!("成功 {succeeded}{partial} / 跳过 {skipped} / 失败 {failed}")
        }
    }
}

/// 整批执行结果。
#[derive(Clone, Debug)]
pub struct BatchResult {
    pub records: Vec<FileRecord>,
    pub summary: BatchSummary,
    pub output_dir: PathBuf,
    pub format: ConvertFormat,
}

/// 后台转换期间供界面轮询的线程安全进度快照。
#[derive(Clone, Debug, Default)]
pub struct ConvertProgressSnapshot {
    pub done: usize,
    pub total: usize,
    pub current_file: String,
    pub cancelled: bool,
    pub statuses: Vec<FileStatus>,
}

#[derive(Default)]
struct ControlState {
    current_file: String,
    statuses: Vec<FileStatus>,
}

/// 批量转换线程安全控制器：进度计数、当前文件名、逐项实时状态与取消信号。
#[derive(Default)]
pub struct ConvertControl {
    done: AtomicUsize,
    total: AtomicUsize,
    cancel: AtomicBool,
    state: Mutex<ControlState>,
}

impl ConvertControl {
    pub fn new(total: usize) -> Self {
        Self {
            done: AtomicUsize::new(0),
            total: AtomicUsize::new(total),
            cancel: AtomicBool::new(false),
            state: Mutex::new(ControlState {
                current_file: String::new(),
                statuses: vec![FileStatus::Pending; total],
            }),
        }
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    pub fn cancel_flag(&self) -> &AtomicBool {
        &self.cancel
    }

    pub fn progress(&self) -> (usize, usize) {
        (
            self.done.load(Ordering::Relaxed),
            self.total.load(Ordering::Relaxed),
        )
    }

    pub fn current_file(&self) -> String {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .current_file
            .clone()
    }

    pub fn snapshot(&self) -> ConvertProgressSnapshot {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        ConvertProgressSnapshot {
            done: self.done.load(Ordering::Relaxed),
            total: self.total.load(Ordering::Relaxed),
            current_file: guard.current_file.clone(),
            cancelled: self.is_cancelled(),
            statuses: guard.statuses.clone(),
        }
    }

    fn begin(&self, total: usize) {
        self.done.store(0, Ordering::Relaxed);
        self.total.store(total, Ordering::Relaxed);
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.current_file.clear();
        guard.statuses.clear();
        guard.statuses.resize(total, FileStatus::Pending);
    }

    fn mark_running(&self, index: usize, file_name: &str) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.current_file.clear();
        guard.current_file.push_str(file_name);
        if let Some(slot) = guard.statuses.get_mut(index) {
            *slot = FileStatus::Running;
        }
    }

    fn finish_item(&self, index: usize, status: FileStatus) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = guard.statuses.get_mut(index) {
            *slot = status;
        }
        self.done.fetch_add(1, Ordering::Relaxed);
    }

    fn clear_current(&self) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .current_file
            .clear();
    }
}

/// 注入式 PDF 渲染器回调：接收已加载的工作簿、源路径、PDF 导出范围与临时目标路径，
/// 返回导出的总页数。通过回调注入字体包，避免 `sheetcore` 反向依赖 `app`。
pub type PdfRenderFn<'a> =
    &'a (dyn Fn(&Workbook, Option<&Path>, PdfScope, &Path) -> Result<usize> + Sync);

/// 使用指定 [`PdfFontPack`] 将工作簿渲染为 PDF 文件（供应用层回调直接复用）。
pub fn render_workbook_pdf_with_pack(
    wb: &Workbook,
    source: Option<&Path>,
    scope: PdfScope,
    dest: &Path,
    pack: PdfFontPack,
) -> Result<usize> {
    let first_visible = wb.sheets.iter().position(|s| !s.hidden);
    let Some(first_idx) = first_visible else {
        bail!("工作簿没有可见工作表");
    };
    match scope {
        PdfScope::WholeWorkbook => {
            crate::print::export_workbook_pdf_with_pack(wb, dest, pack, source)
        }
        PdfScope::FirstVisibleSheet => {
            crate::print::export_pdf_sheet_with_pack(wb, first_idx, dest, pack, source, None)
        }
    }
}

// ---------------------------------------------------------------------------
// 路径归一化、去重与文件夹扫描
// ---------------------------------------------------------------------------

/// 判断路径扩展名是否属于可转换表格文件。
pub fn is_convertible_path(path: &Path) -> bool {
    ExtFilter::All.matches_path(path)
}

fn is_temp_or_lock_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    name.starts_with("~$")
        || name.starts_with(".~")
        || upper.contains(".~CELLAN")
        || name.eq_ignore_ascii_case("desktop.ini")
        || name.eq_ignore_ascii_case(".DS_Store")
}

fn is_ignored_dir_name(name: &str) -> bool {
    is_temp_or_lock_name(name)
        || matches!(name, ".git" | ".worktrees" | "__MACOSX" | "node_modules")
}

/// 仅保留普通子目录段，杜绝 `..` 或根路径穿越输出目录。
fn sanitize_rel_dir(rel: &Path) -> PathBuf {
    let mut clean = PathBuf::new();
    for comp in rel.components() {
        if let Component::Normal(seg) = comp {
            clean.push(seg);
        }
    }
    clean
}

/// 归一化路径字符串为去重键（正确处理 Windows `\\?\UNC\server\share` -> `\\server\share` 与 `\\?\` 前缀）。
pub(crate) fn normalize_dedup_key_str(raw: &str) -> String {
    dedup_key_from_spelling(normalize_nfc_owned(raw))
}

fn dedup_key_from_spelling(spelling: String) -> String {
    #[cfg(windows)]
    {
        let normalized_sep = spelling.replace('/', "\\");
        let stripped = if normalized_sep
            .get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case(r"\\?\UNC\"))
        {
            format!(r"\\{}", &normalized_sep[8..])
        } else if let Some(rest) = normalized_sep.strip_prefix(r"\\?\") {
            rest.to_owned()
        } else {
            normalized_sep
        };
        stripped.to_lowercase()
    }
    #[cfg(not(windows))]
    {
        let nfc = spelling;
        if nfc
            .get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case(r"\\?\UNC\"))
        {
            format!(r"\\{}", &nfc[8..])
        } else if let Some(rest) = nfc.strip_prefix(r"\\?\") {
            rest.to_owned()
        } else {
            nfc
        }
    }
}

/// 已解析的 Windows 文件可以具有不同的组合与分解拼写。保留实际文件名，
/// 仅在解析失败时沿用原 NFC 回退。大小写、斜杠和 UNC 前缀仍按原规则处理。
pub fn path_dedup_key(path: &Path) -> String {
    match std::fs::canonicalize(path) {
        #[cfg(windows)]
        Ok(p) => dedup_key_from_spelling(p.to_string_lossy().into_owned()),
        #[cfg(not(windows))]
        Ok(p) => normalize_dedup_key_str(&p.to_string_lossy()),
        Err(_) => normalize_dedup_key_str(&path.to_string_lossy()),
    }
}

/// 将新加入的输入文件与已有队列去重合并，返回本次实际新增的条目（严格受 [`MAX_BATCH_FILES`] 约束）。
pub fn deduplicate_inputs(
    existing: &[ConvertInput],
    incoming: Vec<ConvertInput>,
) -> (Vec<ConvertInput>, usize, bool) {
    deduplicate_inputs_by(existing, incoming, path_dedup_key)
}

pub fn deduplicate_inputs_by(
    existing: &[ConvertInput],
    incoming: Vec<ConvertInput>,
    key_for: impl Fn(&Path) -> String,
) -> (Vec<ConvertInput>, usize, bool) {
    let mut seen: HashSet<String> = existing.iter().map(|it| key_for(&it.path)).collect();
    let mut added = Vec::new();
    let mut skipped_dups = 0usize;
    let mut truncated = false;
    let room = MAX_BATCH_FILES.saturating_sub(existing.len());

    for item in incoming {
        if !is_convertible_path(&item.path) {
            continue;
        }
        let key = key_for(&item.path);
        if !seen.insert(key) {
            skipped_dups += 1;
            continue;
        }
        if added.len() >= room {
            truncated = true;
            break;
        }
        added.push(item);
    }
    (added, skipped_dups, truncated)
}

/// 扫描文件夹中的可转换表格文件（支持递归与类型筛选，自动跳过 `~$*` 锁文件与 `.~CELLAN` 目录，
/// 单批上限 [`MAX_BATCH_FILES`] = 500）。
pub fn scan_convertible_files(
    folder: &Path,
    recursive: bool,
    ext_filter: ExtFilter,
) -> Result<FolderScanResult> {
    scan_convertible_files_with_cancel(folder, recursive, ext_filter, &|| false)
}

/// 可随时取消的文件夹扫描入口。
pub fn scan_convertible_files_with_cancel(
    folder: &Path,
    recursive: bool,
    ext_filter: ExtFilter,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<FolderScanResult> {
    ensure!(folder.exists(), "文件夹不存在：{}", folder.display());
    ensure!(folder.is_dir(), "所选路径不是文件夹：{}", folder.display());

    let mut out = FolderScanResult::default();
    let mut seen_files: HashSet<String> = HashSet::new();
    let mut seen_dirs: HashSet<String> = HashSet::new();
    seen_dirs.insert(path_dedup_key(folder));

    let mut stack: Vec<(PathBuf, usize)> = vec![(folder.to_path_buf(), 0)];
    while let Some((cur_dir, depth)) = stack.pop() {
        ensure!(!cancelled(), "已取消扫描文件夹");
        let rd = match std::fs::read_dir(&cur_dir) {
            Ok(rd) => rd,
            Err(e) => {
                out.warnings
                    .push(format!("无法读取文件夹 {}：{}", cur_dir.display(), e));
                continue;
            }
        };

        let mut entries = Vec::new();
        for entry in rd {
            match entry {
                Ok(e) => entries.push(e.path()),
                Err(e) => out
                    .warnings
                    .push(format!("读取 {} 中的项目失败：{}", cur_dir.display(), e)),
            }
        }
        entries.sort_by(|a, b| {
            let ka = a
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_lowercase();
            let kb = b
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_lowercase();
            ka.cmp(&kb)
        });

        let mut subdirs = Vec::new();
        for path in entries {
            ensure!(!cancelled(), "已取消扫描文件夹");
            let name = path
                .file_name()
                .map(|s| s.to_string_lossy())
                .unwrap_or_default();
            if path.is_dir() {
                if is_ignored_dir_name(&name) {
                    if is_temp_or_lock_name(&name) {
                        out.skipped_temp += 1;
                    }
                    continue;
                }
                if recursive && depth < MAX_SCAN_DEPTH {
                    let dir_key = path_dedup_key(&path);
                    if seen_dirs.insert(dir_key) {
                        subdirs.push((path, depth + 1));
                    }
                }
                continue;
            }
            if is_temp_or_lock_name(&name) {
                out.skipped_temp += 1;
                continue;
            }
            if !ext_filter.matches_path(&path) {
                continue;
            }
            let key = path_dedup_key(&path);
            if !seen_files.insert(key.clone()) {
                continue;
            }
            if out.items.len() >= MAX_BATCH_FILES {
                out.truncated = true;
                out.warnings.push(format!(
                    "已达到单批上限 {MAX_BATCH_FILES} 个文件，其余文件未继续加入"
                ));
                return Ok(out);
            }
            let rel_dir = path
                .parent()
                .and_then(|p| p.strip_prefix(folder).ok())
                .map(Path::to_path_buf)
                .unwrap_or_default();
            out.keys.insert(path.clone(), key);
            out.items.push(ConvertInput::from_path(path, rel_dir));
        }

        // 逆序入栈以保持按名称正序遍历子目录。
        for sub in subdirs.into_iter().rev() {
            stack.push(sub);
        }
    }

    Ok(out)
}

// ---------------------------------------------------------------------------
// 批量转换执行引擎
// ---------------------------------------------------------------------------

/// 执行整批格式转换（支持实时进度快照、随时取消与单文件故障隔离）。
pub fn run_batch(
    inputs: &[ConvertInput],
    options: &ConvertOptions,
    ctl: &ConvertControl,
    ask: AskPassword<'_>,
    pdf_renderer: Option<PdfRenderFn<'_>>,
) -> Result<BatchResult> {
    ensure!(!inputs.is_empty(), "请至少添加一个待转换的文件");
    ensure!(
        inputs.len() <= MAX_BATCH_FILES,
        "单次批量转换最多支持 {MAX_BATCH_FILES} 个文件"
    );
    ensure!(
        !options.output_dir.as_os_str().is_empty(),
        "请选择输出目录"
    );
    if options.format == ConvertFormat::Pdf {
        ensure!(pdf_renderer.is_some(), "PDF 渲染字体未初始化");
    }
    std::fs::create_dir_all(&options.output_dir).with_context(|| {
        format!(
            "无法创建输出目录 {}",
            options.output_dir.display()
        )
    })?;
    ensure!(
        options.output_dir.is_dir(),
        "输出路径不是文件夹：{}",
        options.output_dir.display()
    );

    ctl.begin(inputs.len());
    let batch_start = Instant::now();
    let mut records = Vec::with_capacity(inputs.len());
    let mut cancelled = false;

    for (idx, input) in inputs.iter().enumerate() {
        if ctl.is_cancelled() {
            cancelled = true;
            break;
        }
        ctl.mark_running(idx, &input.file_name);
        let file_start = Instant::now();
        let outcome = convert_single_file(input, options, ctl, ask, pdf_renderer, file_start);

        if ctl.is_cancelled() {
            cancelled = true;
            // 若单文件在取消瞬间尚未落盘，则标记为已跳过/取消并立即停止后续文件。
            let status = match outcome {
                SingleOutcome::Completed(FileStatus::Done { outputs, elapsed_ms }) => {
                    FileStatus::Done {
                        outputs,
                        elapsed_ms,
                    }
                }
                SingleOutcome::Completed(st @ FileStatus::Partial { .. }) => st,
                // 停止时有文件没有撤回，要告诉用户。
                SingleOutcome::Completed(FileStatus::Skipped(reason)) => FileStatus::Skipped(reason),
                _ => FileStatus::Skipped("已取消".into()),
            };
            ctl.finish_item(idx, status.clone());
            records.push(FileRecord {
                input: input.clone(),
                status,
            });
            break;
        }

        let status = match outcome {
            SingleOutcome::Completed(st) => st,
            SingleOutcome::Cancelled => {
                cancelled = true;
                FileStatus::Skipped("已取消".into())
            }
        };
        ctl.finish_item(idx, status.clone());
        records.push(FileRecord {
            input: input.clone(),
            status,
        });
    }

    // 取消后未开始的文件保持 Pending 记录，便于报告表与进度条完整对账。
    if records.len() < inputs.len() {
        for input in &inputs[records.len()..] {
            records.push(FileRecord {
                input: input.clone(),
                status: FileStatus::Pending,
            });
        }
    }

    ctl.clear_current();
    let summary = summarize_records(&records, batch_start.elapsed().as_millis() as u64, cancelled);
    Ok(BatchResult {
        records,
        summary,
        output_dir: options.output_dir.clone(),
        format: options.resolved_format(),
    })
}

enum SingleOutcome {
    Completed(FileStatus),
    Cancelled,
}

fn summarize_records(
    records: &[FileRecord],
    total_elapsed_ms: u64,
    cancelled: bool,
) -> BatchSummary {
    let mut summary = BatchSummary {
        total: records.len(),
        total_elapsed_ms,
        cancelled,
        ..Default::default()
    };
    for rec in records {
        match &rec.status {
            FileStatus::Done { outputs, .. } | FileStatus::Partial { outputs, .. } => {
                if matches!(rec.status, FileStatus::Done { .. }) {
                    summary.succeeded += 1;
                }
                summary.output_files += outputs.len();
            }
            FileStatus::Skipped(_) => summary.skipped += 1,
            FileStatus::Failed(_) => summary.failed += 1,
            FileStatus::Pending | FileStatus::Running => summary.pending += 1,
        }
    }
    summary
}

fn sanitize_output_stem(raw: &str) -> String {
    let mut taken = HashSet::new();
    unique_file_stem(raw, &mut taken)
}

fn resolve_target_dir(options: &ConvertOptions, input: &ConvertInput) -> Result<PathBuf> {
    let dir = if options.preserve_subfolders && !input.rel_dir.as_os_str().is_empty() {
        options.output_dir.join(sanitize_rel_dir(&input.rel_dir))
    } else {
        options.output_dir.clone()
    };
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("无法创建目标子目录 {}", dir.display()))?;
    Ok(dir)
}

fn convert_single_file(
    input: &ConvertInput,
    options: &ConvertOptions,
    ctl: &ConvertControl,
    ask: AskPassword<'_>,
    pdf_renderer: Option<PdfRenderFn<'_>>,
    started: Instant,
) -> SingleOutcome {
    if ctl.is_cancelled() {
        return SingleOutcome::Cancelled;
    }

    let target_dir = match resolve_target_dir(options, input) {
        Ok(d) => d,
        Err(e) => return SingleOutcome::Completed(FileStatus::Failed(format!("{e:#}"))),
    };
    let raw_stem = file_stem_lossy_nfc(&input.path).unwrap_or_else(|| "未命名".to_owned());
    let base_stem = sanitize_output_stem(&raw_stem);
    let ext = options.output_extension();

    // 单输出格式在 SkipExisting 下先探测目标路径，已存在时直接免加载跳过。
    let single_output = matches!(
        options.format,
        ConvertFormat::Xlsx | ConvertFormat::Pdf
    ) || (matches!(options.format, ConvertFormat::Csv | ConvertFormat::Tsv)
        && options.csv_scope == CsvSheetScope::FirstVisibleSheet);
    if single_output && options.collision == CollisionPolicy::SkipExisting {
        let candidate = target_dir.join(format!("{base_stem}.{ext}"));
        match candidate.try_exists() {
            Ok(true) => {
                return SingleOutcome::Completed(FileStatus::Skipped(format!(
                    "目标文件已存在：{}",
                    candidate
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                )));
            }
            Ok(false) => {}
            Err(e) => {
                return SingleOutcome::Completed(FileStatus::Failed(format!(
                    "检查目标路径失败：{e}"
                )));
            }
        }
    }

    // 读取源工作簿（保留前导零与中文编码，可选重算公式缓存）。
    let should_recalc = match options.format {
        ConvertFormat::Xlsx => options.recalc_formulas,
        ConvertFormat::Pdf | ConvertFormat::Csv | ConvertFormat::Tsv => true,
    };
    let book = match load_source_workbook(&input.path, should_recalc, ctl, ask) {
        Ok(b) => b,
        Err(LoadFailure::Cancelled) => return SingleOutcome::Cancelled,
        Err(LoadFailure::Error(msg)) => return SingleOutcome::Completed(FileStatus::Failed(msg)),
    };
    if ctl.is_cancelled() {
        return SingleOutcome::Cancelled;
    }

    let mut skipped_existing = Vec::new();
    let res = match options.format {
        ConvertFormat::Xlsx => export_single_xlsx(&book, &target_dir, &base_stem, options, ctl),
        ConvertFormat::Pdf => {
            export_single_pdf(&book, &input.path, &target_dir, &base_stem, options, ctl, pdf_renderer)
        }
        ConvertFormat::Csv | ConvertFormat::Tsv => export_single_csv(
            &book, &target_dir, &base_stem, options, ctl, &mut skipped_existing,
        ),
    };

    match res {
        Ok(ExportOutcome::Written(outputs)) if !skipped_existing.is_empty() => {
            let note = format!(
                "同名文件已存在，跳过 {} 个，未更新的文件为 {}",
                skipped_existing.len(), skipped_existing.join("、")
            );
            SingleOutcome::Completed(FileStatus::Partial {
                outputs, elapsed_ms: started.elapsed().as_millis() as u64, note,
            })
        }
        Ok(ExportOutcome::Written(outputs)) => {
            let elapsed_ms = started.elapsed().as_millis() as u64;
            SingleOutcome::Completed(FileStatus::Done {
                outputs,
                elapsed_ms,
            })
        }
        Ok(ExportOutcome::Skipped(reason)) => {
            SingleOutcome::Completed(FileStatus::Skipped(reason))
        }
        Ok(ExportOutcome::Cancelled) => SingleOutcome::Cancelled,
        Err(e) => {
            if ctl.is_cancelled() {
                SingleOutcome::Cancelled
            } else {
                SingleOutcome::Completed(FileStatus::Failed(format!("{e:#}")))
            }
        }
    }
}

enum LoadFailure {
    Cancelled,
    Error(String),
}

fn load_source_workbook(
    path: &Path,
    recalc_formulas: bool,
    ctl: &ConvertControl,
    ask: AskPassword<'_>,
) -> std::result::Result<Workbook, LoadFailure> {
    if ctl.is_cancelled() {
        return Err(LoadFailure::Cancelled);
    }
    if let Err(e) = std::fs::File::open(path) {
        let msg = match e.kind() {
            ErrorKind::NotFound => "找不到源文件，可能已移动或删除".to_owned(),
            _ => format!("无法打开源文件，可能没有权限或正被其他程序占用（{e}）"),
        };
        return Err(LoadFailure::Error(msg));
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();

    let mut book = if matches!(ext.as_str(), "csv" | "tsv") {
        other_book::load(path, &|| ctl.is_cancelled(), ask).map_err(|e| {
            if ctl.is_cancelled() {
                LoadFailure::Cancelled
            } else {
                LoadFailure::Error(format!("{e:#}"))
            }
        })?
    } else {
        let (book, diag) = other_book::load_workbook(path, ask).map_err(|e| {
            if ctl.is_cancelled() {
                return LoadFailure::Cancelled;
            }
            match OpenDenied::of(&e) {
                Some(OpenDenied::NoPassword | OpenDenied::PasswordRequired) => {
                    LoadFailure::Error("文件已加密，需要打开密码".to_owned())
                }
                Some(OpenDenied::WrongPassword) => {
                    LoadFailure::Error("打开密码不正确".to_owned())
                }
                Some(OpenDenied::RightsManaged) => {
                    LoadFailure::Error("文件受企业权限管理（IRM）保护，无法自动转换".to_owned())
                }
                None => LoadFailure::Error(format!(
                    "文件已损坏，或不是有效的表格文件（{}）",
                    e.root_cause()
                )),
            }
        })?;
        if ctl.is_cancelled() {
            return Err(LoadFailure::Cancelled);
        }
        if diag.has_fatal() {
            return Err(LoadFailure::Error(format!(
                "未能完整读取文件：{}",
                diag.summary()
            )));
        }
        book
    };

    if ctl.is_cancelled() {
        return Err(LoadFailure::Cancelled);
    }
    if recalc_formulas && (book.calc_pending || book.sheets.iter().any(|s| s.has_formulas())) {
        let finished =
            crate::formula::recalc_all_force_impl(&mut book, Some(ctl.cancel_flag()), None);
        if !finished || ctl.is_cancelled() {
            return Err(LoadFailure::Cancelled);
        }
    }
    Ok(book)
}

enum ExportOutcome {
    Written(Vec<PathBuf>),
    Skipped(String),
    Cancelled,
}

enum PublishOutcome {
    Written(PublishedFile),
    Skipped(PathBuf),
}

/// 在目标目录同级分配点前缀暂存路径，先完整写入暂存文件并检查取消信号，
/// 确认未取消后再以非覆盖原子移动（`persist_noclobber`）发布到最终目标路径。
///
/// 同级暂存确保 `.xlsx` 保存时的相对外部链接重基以 `target_dir` 为基准（避免嵌套子目录多拼一层 `../`）；
/// 当 `precreate_staged` 为 `false` 时，在调用 `write_staged` 前释放 0 字节占位文件，
/// 使 `xlsx::save_atomic` 对带整簿签名的工作簿可正常走 `save_unsigned_copy`（要求目标尚不存在）；
/// 失败或取消时 `TempPath` 自动回收，绝不在输出目录残留半成品文件。
fn write_and_publish_atomic(
    target_dir: &Path,
    stem: &str,
    ext: &str,
    collision: CollisionPolicy,
    ctl: &ConvertControl,
    precreate_staged: bool,
    write_staged: impl FnOnce(&Path) -> Result<()>,
) -> Result<ExportOutcome> {
    if ctl.is_cancelled() {
        return Ok(ExportOutcome::Cancelled);
    }
    let mut staged_temp = tempfile::Builder::new()
        .prefix(".~cellan-convert-")
        .suffix(&format!(".{ext}"))
        .tempfile_in(target_dir)
        .with_context(|| format!("无法在 {} 创建临时暂存文件", target_dir.display()))?
        .into_temp_path();

    if !precreate_staged {
        ensure!(
            remove_file_with_retry(&staged_temp),
            "无法释放临时暂存路径：{}",
            staged_temp.display()
        );
    }

    write_staged(&staged_temp)?;

    if ctl.is_cancelled() {
        // `staged_temp` 随作用域自动删除，绝不留下未完成产物。
        let _ = remove_file_with_retry(&staged_temp);
        return Ok(ExportOutcome::Cancelled);
    }

    match publish_staged_file(&staged_temp, target_dir, stem, ext, collision)? {
        PublishOutcome::Written(dest) => {
            let dest = dest.into_path();
            staged_temp.disable_cleanup(true);
            Ok(ExportOutcome::Written(vec![dest]))
        }
        PublishOutcome::Skipped(existing) => {
            let _ = remove_file_with_retry(&staged_temp);
            Ok(ExportOutcome::Skipped(format!(
                "目标文件已存在：{}",
                existing
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
            )))
        }
    }
}

fn is_windows_transient_lock(err: &std::io::Error) -> bool {
    cfg!(windows) && matches!(err.raw_os_error(), Some(5 | 32 | 33))
}

/// 返回文件是否已不存在。
fn remove_file_with_retry(path: &Path) -> bool {
    let mut waits = [15u64, 25, 40, 60, 90, 120, 150].into_iter();
    loop {
        match std::fs::remove_file(path) {
            Ok(()) => return true,
            Err(e) if e.kind() == ErrorKind::NotFound => return true,
            Err(e) => match waits.next().filter(|_| is_windows_transient_lock(&e)) {
                Some(ms) => std::thread::sleep(std::time::Duration::from_millis(ms)),
                None => return false,
            },
        }
    }
}

/// 撤回已写入目标目录的文件。有文件被占用而删不掉时返回提示，由调用方告诉用户。
///
/// 只删除本次写出且之后没有变化的文件。同名位置上换入或改过的内容属于别人，原样保留。
fn rollback_published_files(published: &[PublishedFile]) -> Option<String> {
    let (mut busy, mut changed) = (Vec::new(), Vec::new());
    for file in published {
        let mut waits = [15u64, 25, 40, 60, 90, 120, 150].into_iter();
        let left = loop {
            match file.take_back() {
                Ok(TakeBack::Removed) => break None,
                Ok(TakeBack::Changed) => break Some(&mut changed),
                Ok(TakeBack::Busy) => match waits.next() {
                    Some(ms) => std::thread::sleep(std::time::Duration::from_millis(ms)),
                    None => break Some(&mut busy),
                },
                Err(_) => break Some(&mut busy),
            }
        };
        if let Some(left) = left {
            let path = file.path();
            left.push(path.file_name().unwrap_or(path.as_os_str()).to_string_lossy().into_owned());
        }
    }
    let mut notes = Vec::new();
    if !busy.is_empty() {
        notes.push(format!("以下已导出的文件被占用，未能撤回，请手动删除：{}", busy.join("、")));
    }
    if !changed.is_empty() {
        notes.push(format!("以下文件在导出后被其他程序更改，已保留：{}", changed.join("、")));
    }
    (!notes.is_empty()).then(|| notes.join("。"))
}

fn publish_staged_file(
    staged_path: &Path,
    target_dir: &Path,
    stem: &str,
    ext: &str,
    collision: CollisionPolicy,
) -> Result<PublishOutcome> {
    for n in 1..=MAX_COLLISION_ATTEMPTS {
        let name = if n == 1 {
            format!("{stem}.{ext}")
        } else {
            format!("{stem} ({n}).{ext}")
        };
        let dest = target_dir.join(&name);
        if dest.try_exists()? {
            match collision {
                CollisionPolicy::SkipExisting => return Ok(PublishOutcome::Skipped(dest)),
                CollisionPolicy::AutoRename => continue,
            }
        }
        let staged = StagedVersion::of(staged_path);
        let mut temp = tempfile::TempPath::try_from_path(staged_path.to_path_buf())
            .with_context(|| format!("准备提交暂存文件失败：{}", staged_path.display()))?;
        // 失败时保留 staged_path，供下一轮编号重试或由外层 `TempPath`/`TempDir` 统一清理。
        temp.disable_cleanup(true);
        let mut waits = [15u64, 25, 40, 60, 90, 120, 150].into_iter();
        loop {
            match temp.persist_noclobber(&dest) {
                Ok(()) => return Ok(PublishOutcome::Written(staged.published(dest))),
                Err(fail)
                    if fail.error.kind() == ErrorKind::AlreadyExists
                        || dest.try_exists().unwrap_or(false) =>
                {
                    match collision {
                        CollisionPolicy::SkipExisting => return Ok(PublishOutcome::Skipped(dest)),
                        CollisionPolicy::AutoRename => break,
                    }
                }
                Err(fail) => {
                    let busy = is_windows_transient_lock(&fail.error);
                    match waits.next().filter(|_| busy) {
                        Some(ms) => {
                            temp = fail.path;
                            temp.disable_cleanup(true);
                            std::thread::sleep(std::time::Duration::from_millis(ms));
                        }
                        None => {
                            return Err(anyhow!(
                                "提交输出文件 {} 失败：{}",
                                dest.display(),
                                fail.error
                            ));
                        }
                    }
                }
            }
        }
    }
    bail!("目标目录中同名文件过多，已超出自动编号上限")
}

fn export_single_xlsx(
    book: &Workbook,
    target_dir: &Path,
    base_stem: &str,
    options: &ConvertOptions,
    ctl: &ConvertControl,
) -> Result<ExportOutcome> {
    ensure!(!book.sheets.is_empty(), "工作簿不包含任何工作表");
    let precreate_staged = book.document_signature_source.is_none();
    write_and_publish_atomic(
        target_dir,
        base_stem,
        "xlsx",
        options.collision,
        ctl,
        precreate_staged,
        |staged| crate::xlsx::save_atomic(staged, book),
    )
}

fn export_single_pdf(
    book: &Workbook,
    source_path: &Path,
    target_dir: &Path,
    base_stem: &str,
    options: &ConvertOptions,
    ctl: &ConvertControl,
    pdf_renderer: Option<PdfRenderFn<'_>>,
) -> Result<ExportOutcome> {
    let has_visible = book.sheets.iter().any(|s| !s.hidden);
    if !has_visible {
        return Ok(ExportOutcome::Skipped("工作簿没有可见工作表".into()));
    }
    let render = pdf_renderer.ok_or_else(|| anyhow!("PDF 渲染器未提供"))?;
    write_and_publish_atomic(
        target_dir,
        base_stem,
        "pdf",
        options.collision,
        ctl,
        true,
        |staged| {
            let pages = render(book, Some(source_path), options.pdf_scope, staged)?;
            ensure!(pages > 0, "PDF 渲染未生成任何页面");
            std::fs::File::options()
                .write(true)
                .open(staged)
                .and_then(|f| f.sync_all())
                .with_context(|| format!("同步 PDF 暂存文件失败：{}", staged.display()))?;
            Ok(())
        },
    )
}

#[cfg(test)]
std::thread_local! {
    static TEST_AFTER_CSV_PUBLISH: std::cell::RefCell<Option<Box<dyn FnMut(usize, &Path, &Path)>>> =
        const { std::cell::RefCell::new(None) };
}

fn export_single_csv(
    book: &Workbook,
    target_dir: &Path,
    base_stem: &str,
    options: &ConvertOptions,
    ctl: &ConvertControl,
    skipped_existing: &mut Vec<String>,
) -> Result<ExportOutcome> {
    let visible: Vec<usize> = book
        .sheets
        .iter()
        .enumerate()
        .filter(|(_, s)| !s.hidden)
        .map(|(i, _)| i)
        .collect();
    if visible.is_empty() {
        return Ok(ExportOutcome::Skipped("工作簿没有可见工作表".into()));
    }

    let targets: Vec<usize> = match options.csv_scope {
        CsvSheetScope::FirstVisibleSheet => vec![visible[0]],
        CsvSheetScope::AllVisibleSheets => visible,
    };
    let multi = targets.len() > 1;
    let delimiter = options.effective_csv_delimiter();
    let ext = delimiter.file_ext();
    let delim = delimiter.as_char();
    let (encoding, utf8_bom) = options.csv_encoding.to_csv_encoding();

    // 在同一个暂存目录内一次性生成该工作簿的全部 CSV 产物，若中途取消或失败则整批回滚。
    let stage_dir = tempfile::Builder::new()
        .prefix(".cellan-convert-")
        .tempdir_in(target_dir)
        .with_context(|| format!("无法在 {} 创建临时暂存目录", target_dir.display()))?;

    let mut local_taken = HashSet::new();
    let mut staged_items: Vec<(PathBuf, String)> = Vec::with_capacity(targets.len());

    for si in targets {
        if ctl.is_cancelled() {
            return Ok(ExportOutcome::Cancelled);
        }
        let sheet = &book.sheets[si];
        let stem = if multi {
            let raw = format!("{base_stem}_{}", sheet.name);
            unique_file_stem(&raw, &mut local_taken)
        } else {
            base_stem.to_owned()
        };

        if options.collision == CollisionPolicy::SkipExisting
            && target_dir.join(format!("{stem}.{ext}")).try_exists()?
        {
            skipped_existing.push(target_dir.join(format!("{stem}.{ext}")).display().to_string());
            continue;
        }

        let staged_path = stage_dir.path().join(format!("{stem}.{ext}"));
        let target = SaveTarget::new_file(&staged_path)?;
        csv::export_sheet_csv_to_target(
            sheet,
            &book.styles,
            book.date_system,
            &target,
            delim,
            encoding,
            utf8_bom,
        )
        .with_context(|| format!("导出工作表「{}」为 CSV 失败", sheet.name))?;
        staged_items.push((staged_path, stem));
    }

    if ctl.is_cancelled() {
        return Ok(ExportOutcome::Cancelled);
    }

    let mut published = Vec::with_capacity(staged_items.len());
    for (staged_path, stem) in staged_items {
        if ctl.is_cancelled() {
            return Ok(match rollback_published_files(&published) {
                Some(left) => ExportOutcome::Skipped(format!("已停止。{left}")),
                None => ExportOutcome::Cancelled,
            });
        }
        match publish_staged_file(&staged_path, target_dir, &stem, ext, options.collision) {
            Ok(PublishOutcome::Written(dest)) => {
                #[cfg(test)]
                TEST_AFTER_CSV_PUBLISH.with(|hook| {
                    if let Some(cb) = hook.borrow_mut().as_mut() {
                        cb(published.len() + 1, dest.path(), stage_dir.path());
                    }
                });
                published.push(dest);
            }
            Ok(PublishOutcome::Skipped(path)) => skipped_existing.push(path.display().to_string()),
            Err(e) => {
                return Err(match rollback_published_files(&published) {
                    Some(left) => e.context(left),
                    None => e,
                });
            }
        }
    }

    if published.is_empty() {
        Ok(ExportOutcome::Skipped(format!(
            "目标文件已存在（已跳过 {} 个），未更新的文件为 {}", skipped_existing.len(), skipped_existing.join("、")
        )))
    } else {
        Ok(ExportOutcome::Written(published.into_iter().map(PublishedFile::into_path).collect()))
    }
}

// ---------------------------------------------------------------------------
// 转换报告日志表构造器（供审阅 200+ 文件批次与一步撤销插入当前工作簿）
// ---------------------------------------------------------------------------

/// 构造「批量转换报告」工作表与配套样式表。
///
/// 列结构：
/// - A: `序号`
/// - B: `源文件`
/// - C: `原格式`
/// - D: `状态`
/// - E: `输出文件`
/// - F: `耗时(ms)`
/// - G: `说明/错误原因`
pub fn build_report_sheet(result: &BatchResult) -> (Sheet, StyleTable) {
    let mut styles = StyleTable::new();
    let mut header_border = [Border::default(); 4];
    header_border[BorderSide::Bottom.idx()] = Border {
        style: Border::from_ooxml_name("thin"),
        color: [165, 185, 210],
    };
    let mut summary_border = [Border::default(); 4];
    summary_border[BorderSide::Top.idx()] = Border {
        style: Border::from_ooxml_name("thin"),
        color: [210, 218, 228],
    };
    let header_sid = styles.intern(CellStyle {
        bold: true,
        fill: Some([232, 240, 250]),
        color: [24, 43, 73],
        halign: 1,
        valign: 2,
        border: header_border,
        ..Default::default()
    });
    let num_sid = styles.intern(CellStyle {
        halign: 3,
        valign: 2,
        format: "#,##0".into(),
        ..Default::default()
    });
    let done_sid = styles.intern(CellStyle {
        bold: true,
        fill: Some([232, 246, 236]),
        color: [21, 115, 71],
        halign: 2,
        valign: 2,
        ..Default::default()
    });
    let skip_sid = styles.intern(CellStyle {
        bold: true,
        fill: Some([254, 243, 215]),
        color: [154, 92, 0],
        halign: 2,
        valign: 2,
        ..Default::default()
    });
    let fail_sid = styles.intern(CellStyle {
        bold: true,
        fill: Some([253, 236, 236]),
        color: [180, 35, 24],
        halign: 2,
        valign: 2,
        ..Default::default()
    });
    let pending_sid = styles.intern(CellStyle {
        fill: Some([243, 244, 246]),
        color: [100, 116, 139],
        halign: 2,
        valign: 2,
        ..Default::default()
    });
    let summary_sid = styles.intern(CellStyle {
        bold: true,
        fill: Some([246, 248, 251]),
        color: [30, 41, 59],
        border: summary_border,
        ..Default::default()
    });

    let mut sheet = Sheet::new_blank("批量转换报告");
    sheet.freeze = Some((1, 0));
    sheet.freeze_dirty = true;

    let headers = [
        "序号",
        "源文件",
        "原格式",
        "状态",
        "输出文件",
        "耗时(ms)",
        "说明/错误原因",
    ];
    for (col, title) in headers.iter().enumerate() {
        sheet.set(0, col as u32, text_cell(*title));
        sheet.set_style(0, col as u32, header_sid);
    }
    sheet.rows.set(0, 28.0_f32);

    for (idx, rec) in result.records.iter().enumerate() {
        let row = idx as u32 + 1;
        sheet.set(
            row,
            0,
            Cell {
                value: Value::Number((idx + 1) as f64),
                formula: None,
            },
        );
        sheet.set_style(row, 0, num_sid);
        sheet.set(row, 1, text_cell(rec.input.path.display().to_string()));
        sheet.set(row, 2, text_cell(rec.input.ext.to_ascii_uppercase()));

        match &rec.status {
            FileStatus::Done { outputs, elapsed_ms }
            | FileStatus::Partial { outputs, elapsed_ms, .. } => {
                let partial = matches!(&rec.status, FileStatus::Partial { .. });
                sheet.set(row, 3, text_cell(if partial { "部分完成" } else { "完成" }));
                sheet.set_style(row, 3, if partial { skip_sid } else { done_sid });
                let joined = outputs
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join("; ");
                sheet.set(row, 4, text_cell(joined));
                sheet.set(
                    row,
                    5,
                    Cell {
                        value: Value::Number(*elapsed_ms as f64),
                        formula: None,
                    },
                );
                sheet.set_style(row, 5, num_sid);
                let note = if let FileStatus::Partial { note, .. } = &rec.status {
                    note.clone()
                } else if outputs.len() > 1 {
                    format!("共输出 {} 个文件", outputs.len())
                } else {
                    String::new()
                };
                if !note.is_empty() {
                    sheet.set(row, 6, text_cell(note));
                }
            }
            FileStatus::Skipped(reason) => {
                sheet.set(row, 3, text_cell("跳过"));
                sheet.set_style(row, 3, skip_sid);
                sheet.set(row, 6, text_cell(reason.as_str()));
            }
            FileStatus::Failed(reason) => {
                sheet.set(row, 3, text_cell("失败"));
                sheet.set_style(row, 3, fail_sid);
                sheet.set(row, 6, text_cell(reason.as_str()));
            }
            FileStatus::Pending | FileStatus::Running => {
                let label = if result.summary.cancelled {
                    "未处理"
                } else {
                    "待转换"
                };
                sheet.set(row, 3, text_cell(label));
                sheet.set_style(row, 3, pending_sid);
                if result.summary.cancelled {
                    sheet.set(row, 6, text_cell("批次已取消，未开始转换"));
                }
            }
        }
    }

    // 底部汇总行
    let summary_row = result.records.len() as u32 + 1;
    let s = &result.summary;
    sheet.set(summary_row, 0, text_cell("汇总"));
    sheet.set(
        summary_row,
        1,
        text_cell(format!(
            "目标格式：{} ｜ 输出目录：{}",
            result.format.label_zh(),
            result.output_dir.display()
        )),
    );
    sheet.set(
        summary_row,
        3,
        text_cell(s.outcome_counts(false)),
    );
    sheet.set(
        summary_row,
        4,
        text_cell(format!("共输出 {} 个文件", s.output_files)),
    );
    sheet.set(
        summary_row,
        5,
        Cell {
            value: Value::Number(s.total_elapsed_ms as f64),
            formula: None,
        },
    );
    if s.cancelled {
        sheet.set(
            summary_row,
            6,
            text_cell(format!("已手动停止（剩余 {} 个未处理）", s.pending)),
        );
    }
    for col in 0..7u32 {
        sheet.set_style(summary_row, col, summary_sid);
    }
    sheet.set_style(summary_row, 5, num_sid);

    let widths = [56.0_f32, 300.0, 68.0, 96.0, 340.0, 88.0, 280.0];
    for (col, w) in widths.iter().enumerate() {
        sheet.cols.set(col as u32, *w);
    }

    (sheet, styles)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::EncryptionSettings;

    fn make_sample_workbook(title: &str, amount: f64) -> Workbook {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "销售".into();
        wb.sheets[0].set(0, 0, text_cell("项目"));
        wb.sheets[0].set(0, 1, text_cell("金额"));
        wb.sheets[0].set(1, 0, text_cell(title));
        wb.sheets[0].set(
            1,
            1,
            Cell {
                value: Value::Number(amount),
                formula: None,
            },
        );
        wb
    }

    #[test]
    fn batch_convert_folder_scan_recursive_skips_temp_and_filters_ext() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("a.xlsx"), b"x").unwrap();
        std::fs::write(root.join("b.xls"), b"x").unwrap();
        std::fs::write(root.join("c.csv"), b"x").unwrap();
        std::fs::write(root.join("d.tsv"), b"x").unwrap();
        std::fs::write(root.join("readme.txt"), b"x").unwrap();
        // Office 锁文件与 .~CELLAN 目录均必须跳过
        std::fs::write(root.join("~$a.xlsx"), b"lock").unwrap();
        std::fs::create_dir_all(root.join(".~CELLAN")).unwrap();
        std::fs::write(root.join(".~CELLAN").join("backup.xlsx"), b"x").unwrap();
        // 嵌套子目录
        let nested = root.join("华东").join("2026");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("legacy.xls"), b"x").unwrap();
        std::fs::write(nested.join("detail.csv"), b"x").unwrap();
        std::fs::write(nested.join("~$legacy.xls"), b"lock").unwrap();

        // 1. 非递归全部扫描
        let flat = scan_convertible_files(root, false, ExtFilter::All).unwrap();
        let flat_names: Vec<&str> = flat.items.iter().map(|i| i.file_name.as_str()).collect();
        assert_eq!(flat_names, vec!["a.xlsx", "b.xls", "c.csv", "d.tsv"]);
        assert!(flat.items.iter().all(|i| i.rel_dir.as_os_str().is_empty()));
        assert!(flat.skipped_temp >= 2, "应跳过 ~$* 与 .~CELLAN");

        // 2. 递归全部扫描（携带相对子目录）
        let rec = scan_convertible_files(root, true, ExtFilter::All).unwrap();
        assert_eq!(rec.items.len(), 6);
        let deep_xls = rec
            .items
            .iter()
            .find(|i| i.file_name == "legacy.xls")
            .unwrap();
        assert_eq!(deep_xls.rel_dir, Path::new("华东").join("2026"));
        assert!(
            rec.items.iter().all(|i| !i.file_name.starts_with("~$")
                && !i.path.to_string_lossy().contains(".~CELLAN"))
        );

        // 3. 仅 .xls 与仅 .csv/.tsv 过滤
        let xls_only = scan_convertible_files(root, true, ExtFilter::XlsOnly).unwrap();
        assert_eq!(xls_only.items.len(), 2);
        assert!(xls_only.items.iter().all(|i| i.ext == "xls"));

        let csv_only = scan_convertible_files(root, true, ExtFilter::CsvOnly).unwrap();
        assert_eq!(csv_only.items.len(), 3);
        assert!(
            csv_only
                .items
                .iter()
                .all(|i| matches!(i.ext.as_str(), "csv" | "tsv"))
        );

        // 4. 路径去重（重复加入同一文件不重复入队）
        let (added, dups, truncated) = deduplicate_inputs(
            &flat.items,
            vec![
                ConvertInput::from_path(root.join("a.xlsx"), PathBuf::new()),
                ConvertInput::from_path(nested.join("legacy.xls"), PathBuf::new()),
            ],
        );
        assert_eq!(added.len(), 1);
        assert_eq!(dups, 1);
        assert!(!truncated);
    }

    #[test]
    fn batch_convert_xls_and_csv_to_xlsx_preserves_padded_ids_gbk_and_recalc() {
        let dir = tempfile::tempdir().unwrap();
        let src_dir = dir.path().join("in");
        let out_dir = dir.path().join("out");
        std::fs::create_dir_all(&src_dir).unwrap();

        // 1. 真实 BIFF8 .xls 文件，含未更新缓存的公式 (=B2+C2)
        let mut xls_wb = Workbook::new_blank();
        xls_wb.sheets[0].name = "台账".into();
        xls_wb.sheets[0].set(0, 0, text_cell("科目"));
        xls_wb.sheets[0].set(0, 1, text_cell("一月"));
        xls_wb.sheets[0].set(0, 2, text_cell("二月"));
        xls_wb.sheets[0].set(0, 3, text_cell("合计"));
        xls_wb.sheets[0].set(1, 0, text_cell("研发费用"));
        xls_wb.sheets[0].set(1, 1, Cell { value: Value::Number(120.5), formula: None });
        xls_wb.sheets[0].set(1, 2, Cell { value: Value::Number(79.5), formula: None });
        xls_wb.sheets[0].set(
            1,
            3,
            Cell {
                value: Value::Number(0.0), // 故意放过期缓存 0，验证重算
                formula: Some("=B2+C2".into()),
            },
        );
        let xls_path = src_dir.join("旧版报表.xls");
        crate::xlsx::save_atomic(&xls_path, &xls_wb).unwrap();

        // 2. GB18030 中文 CSV（含前导零单号与带逗号引号字段）
        let csv_body = "单号,摘要,金额\n001,\"货款,华东\",125.5\n020,运费,74.5\n";
        let (gbk_bytes, _, _) = encoding_rs::GB18030.encode(csv_body);
        let csv_path = src_dir.join("流水_gbk.csv");
        std::fs::write(&csv_path, &gbk_bytes).unwrap();

        // 3. UTF-8 TSV（含前导零工号）
        let tsv_path = src_dir.join("名单.tsv");
        std::fs::write(&tsv_path, "工号\t姓名\n0007\t张三\n").unwrap();

        let inputs = vec![
            ConvertInput::from_path(xls_path, PathBuf::new()),
            ConvertInput::from_path(csv_path, PathBuf::new()),
            ConvertInput::from_path(tsv_path, PathBuf::new()),
        ];
        let opts = ConvertOptions {
            format: ConvertFormat::Xlsx,
            output_dir: out_dir.clone(),
            recalc_formulas: true,
            ..Default::default()
        };
        let ctl = ConvertControl::new(inputs.len());
        let res = run_batch(&inputs, &opts, &ctl, &|_, _| None, None).unwrap();
        assert_eq!(res.summary.succeeded, 3);
        assert_eq!(res.summary.failed, 0);

        // 校验 .xls -> .xlsx 公式已重算且中文完整保留
        let out_xls = crate::xlsx::load(&out_dir.join("旧版报表.xlsx")).unwrap();
        assert_eq!(out_xls.sheets[0].name, "台账");
        assert_eq!(out_xls.sheets[0].value(1, 0), Value::text("研发费用"));
        assert_eq!(out_xls.sheets[0].value(1, 3), Value::Number(200.0));
        assert_eq!(out_xls.sheets[0].formula_of(1, 3), Some("=B2+C2"));

        // 校验 GBK CSV -> .xlsx 前导零与中文保留
        let out_csv = crate::xlsx::load(&out_dir.join("流水_gbk.xlsx")).unwrap();
        assert_eq!(out_csv.sheets[0].value(1, 0), Value::text("001"));
        assert_eq!(out_csv.sheets[0].value(2, 0), Value::text("020"));
        assert_eq!(out_csv.sheets[0].value(1, 1), Value::text("货款,华东"));
        assert_eq!(out_csv.sheets[0].value(1, 2), Value::Number(125.5));

        // 校验 TSV -> .xlsx 前导零保留
        let out_tsv = crate::xlsx::load(&out_dir.join("名单.xlsx")).unwrap();
        assert_eq!(out_tsv.sheets[0].value(1, 0), Value::text("0007"));
        assert_eq!(out_tsv.sheets[0].value(1, 1), Value::text("张三"));
    }

    #[test]
    fn batch_convert_xlsx_to_csv_encodings_delimiters_all_sheets_and_subfolders() {
        let dir = tempfile::tempdir().unwrap();
        let src_dir = dir.path().join("in");
        std::fs::create_dir_all(&src_dir).unwrap();

        let mut wb = make_sample_workbook("华东,一月", 1234.5);
        let mut s2 = Sheet::new("汇总");
        s2.set(0, 0, text_cell("大区"));
        s2.set(0, 1, text_cell("总额"));
        s2.set(1, 0, text_cell("全国"));
        s2.set(1, 1, Cell { value: Value::Number(9999.0), formula: None });
        wb.sheets.push(s2);
        let mut hidden = Sheet::new("内部底稿");
        hidden.set_visibility(crate::model::SheetVisibility::Hidden);
        hidden.set(0, 0, text_cell("不应导出"));
        wb.sheets.push(hidden);

        let src_path = src_dir.join("月报.xlsx");
        crate::xlsx::save_atomic(&src_path, &wb).unwrap();
        let input = ConvertInput::from_path(src_path, Path::new("2026").join("Q1"));

        // 1. 首张可见表 + UTF-8 BOM + 逗号 + 保持子目录结构
        let out_bom = dir.path().join("out_bom");
        let opts_bom = ConvertOptions {
            format: ConvertFormat::Csv,
            output_dir: out_bom.clone(),
            preserve_subfolders: true,
            csv_scope: CsvSheetScope::FirstVisibleSheet,
            csv_encoding: CsvEncodingOption::Utf8Bom,
            csv_delimiter: CsvDelimiter::Comma,
            ..Default::default()
        };
        let res_bom = run_batch(
            std::slice::from_ref(&input),
            &opts_bom,
            &ConvertControl::default(),
            &|_, _| None,
            None,
        )
        .unwrap();
        assert_eq!(res_bom.summary.succeeded, 1);
        let bom_file = out_bom.join("2026").join("Q1").join("月报.csv");
        let bom_bytes = std::fs::read(&bom_file).unwrap();
        assert!(bom_bytes.starts_with(&[0xEF, 0xBB, 0xBF]), "必须带 UTF-8 BOM");
        let bom_text = std::str::from_utf8(&bom_bytes[3..]).unwrap();
        assert!(bom_text.contains("\"华东,一月\",1234.5"));

        // 2. 全部可见表（跳过隐藏表）+ GB18030 + 分号
        let out_all = dir.path().join("out_all");
        let opts_all = ConvertOptions {
            format: ConvertFormat::Csv,
            output_dir: out_all.clone(),
            preserve_subfolders: false,
            csv_scope: CsvSheetScope::AllVisibleSheets,
            csv_encoding: CsvEncodingOption::Gb18030,
            csv_delimiter: CsvDelimiter::Semicolon,
            ..Default::default()
        };
        let res_all = run_batch(
            std::slice::from_ref(&input),
            &opts_all,
            &ConvertControl::default(),
            &|_, _| None,
            None,
        )
        .unwrap();
        assert_eq!(res_all.summary.succeeded, 1);
        assert_eq!(res_all.summary.output_files, 2);
        let p_sales = out_all.join("月报_销售.csv");
        let p_sum = out_all.join("月报_汇总.csv");
        assert!(p_sales.exists() && p_sum.exists());
        assert!(!out_all.join("月报_内部底稿.csv").exists(), "隐藏表不应导出");
        let raw_sum = std::fs::read(&p_sum).unwrap();
        let (decoded, _, bad) = encoding_rs::GB18030.decode(&raw_sum);
        assert!(!bad);
        assert!(decoded.contains("大区;总额"));
        assert!(decoded.contains("全国;9999"));

        // 3. UTF-8 无 BOM + Tab（输出 .tsv）
        let out_tsv = dir.path().join("out_tsv");
        let opts_tsv = ConvertOptions {
            format: ConvertFormat::Csv,
            output_dir: out_tsv.clone(),
            csv_scope: CsvSheetScope::FirstVisibleSheet,
            csv_encoding: CsvEncodingOption::Utf8,
            csv_delimiter: CsvDelimiter::Tab,
            ..Default::default()
        };
        let res_tsv = run_batch(
            std::slice::from_ref(&input),
            &opts_tsv,
            &ConvertControl::default(),
            &|_, _| None,
            None,
        )
        .unwrap();
        assert_eq!(res_tsv.summary.succeeded, 1);
        let tsv_bytes = std::fs::read(out_tsv.join("月报.tsv")).unwrap();
        assert!(!tsv_bytes.starts_with(&[0xEF, 0xBB, 0xBF]));
        assert!(String::from_utf8(tsv_bytes).unwrap().contains("项目\t金额"));
    }

    #[test]
    fn batch_convert_collision_auto_rename_vs_skip_existing_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("sales.csv");
        std::fs::write(&src, "名称,金额\n测试,10\n").unwrap();
        let out_dir = dir.path().join("out");
        std::fs::create_dir_all(&out_dir).unwrap();

        let sentinel_path = out_dir.join("sales.xlsx");
        let sentinel = b"EXISTING_SENTINEL_DO_NOT_OVERWRITE";
        std::fs::write(&sentinel_path, sentinel).unwrap();

        let inputs = vec![ConvertInput::from_path(src, PathBuf::new())];

        // 1. AutoRename：绝不覆盖已有文件，自动生成 sales (2).xlsx 与 sales (3).xlsx
        let opts_rename = ConvertOptions {
            format: ConvertFormat::Xlsx,
            output_dir: out_dir.clone(),
            collision: CollisionPolicy::AutoRename,
            ..Default::default()
        };
        let r1 = run_batch(&inputs, &opts_rename, &ConvertControl::default(), &|_, _| None, None)
            .unwrap();
        assert_eq!(r1.summary.succeeded, 1);
        assert_eq!(std::fs::read(&sentinel_path).unwrap(), sentinel);
        let renamed_2 = out_dir.join("sales (2).xlsx");
        assert!(renamed_2.exists());
        assert_eq!(
            crate::xlsx::load(&renamed_2).unwrap().sheets[0].value(1, 1),
            Value::Number(10.0)
        );

        let r2 = run_batch(&inputs, &opts_rename, &ConvertControl::default(), &|_, _| None, None)
            .unwrap();
        assert_eq!(r2.summary.succeeded, 1);
        assert!(out_dir.join("sales (3).xlsx").exists());

        // 2. SkipExisting：检测到同名目标存在时直接跳过，不改原文件也不新建编号文件
        let opts_skip = ConvertOptions {
            format: ConvertFormat::Xlsx,
            output_dir: out_dir.clone(),
            collision: CollisionPolicy::SkipExisting,
            ..Default::default()
        };
        let r3 =
            run_batch(&inputs, &opts_skip, &ConvertControl::default(), &|_, _| None, None).unwrap();
        assert_eq!(r3.summary.succeeded, 0);
        assert_eq!(r3.summary.skipped, 1);
        assert!(matches!(r3.records[0].status, FileStatus::Skipped(_)));
        assert_eq!(std::fs::read(&sentinel_path).unwrap(), sentinel);
        assert!(!out_dir.join("sales (4).xlsx").exists());
    }

    #[test]
    fn batch_convert_mid_batch_cancel_leaves_zero_partial_files() {
        let dir = tempfile::tempdir().unwrap();
        let src_dir = dir.path().join("in");
        let out_dir = dir.path().join("out");
        std::fs::create_dir_all(&src_dir).unwrap();

        let mut inputs = Vec::new();
        for i in 1..=3 {
            let p = src_dir.join(format!("doc{i}.xlsx"));
            crate::xlsx::save_atomic(&p, &make_sample_workbook(&format!("项{i}"), i as f64))
                .unwrap();
            inputs.push(ConvertInput::from_path(p, PathBuf::new()));
        }

        let ctl = ConvertControl::new(inputs.len());
        let calls = AtomicUsize::new(0);
        let render = |_wb: &Workbook, _src: Option<&Path>, _scope: PdfScope, dest: &Path| {
            let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
            std::fs::write(dest, b"%PDF-1.7\n%%EOF\n")?;
            if n == 2 {
                // 模拟第二个文件写到一半时用户点击「停止转换」
                ctl.cancel();
            }
            Ok(1)
        };

        let opts = ConvertOptions {
            format: ConvertFormat::Pdf,
            output_dir: out_dir.clone(),
            ..Default::default()
        };
        let res = run_batch(&inputs, &opts, &ctl, &|_, _| None, Some(&render)).unwrap();
        assert!(res.summary.cancelled);
        assert_eq!(res.summary.succeeded, 1);
        assert_eq!(calls.load(Ordering::SeqCst), 2, "第三个文件不应启动");
        assert!(out_dir.join("doc1.pdf").exists(), "已完成的首个文件应正常提交");
        assert!(!out_dir.join("doc2.pdf").exists(), "取消时半成品绝不可提交到输出目录");
        assert!(!out_dir.join("doc3.pdf").exists());
        assert_eq!(res.records[2].status, FileStatus::Pending);

        // 输出目录中不得残留任何 .cellan-convert-* 临时目录或临时文件
        let remaining: Vec<String> = std::fs::read_dir(&out_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(remaining, vec!["doc1.pdf"]);
    }

    #[test]
    fn batch_convert_isolates_corrupt_encrypted_and_empty_visible_files() {
        let dir = tempfile::tempdir().unwrap();
        let src_dir = dir.path().join("in");
        let out_dir = dir.path().join("out");
        std::fs::create_dir_all(&src_dir).unwrap();

        // 1. 正常文件 A
        let good1 = src_dir.join("good1.xlsx");
        crate::xlsx::save_atomic(&good1, &make_sample_workbook("第一笔", 10.0)).unwrap();

        // 2. 损坏文件
        let corrupt = src_dir.join("corrupt.xlsx");
        std::fs::write(&corrupt, b"not-a-valid-xlsx-or-zip-header").unwrap();

        // 3. 密码加密文件
        let enc_path = src_dir.join("secret.xlsx");
        let mut enc_wb = make_sample_workbook("机密", 88.0);
        enc_wb.encryption = Some(EncryptionSettings::new("pass123"));
        crate::xlsx::save_atomic(&enc_path, &enc_wb).unwrap();
        assert!(crate::crypto::needs_password(&enc_path));

        // 4. 全部工作表均隐藏的外部异常工作簿（直接补丁 workbook.xml state="hidden"，转 CSV 时安全跳过）
        let hidden_path = src_dir.join("all_hidden.xlsx");
        let hidden_wb = Workbook::new_blank();
        crate::xlsx::save_atomic(&hidden_path, &hidden_wb).unwrap();
        {
            use std::io::{Read as _, Write as _};
            let orig_bytes = std::fs::read(&hidden_path).unwrap();
            let mut reader = zip::ZipArchive::new(std::io::Cursor::new(orig_bytes)).unwrap();
            let mut out_buf = std::io::Cursor::new(Vec::new());
            {
                let mut writer = zip::ZipWriter::new(&mut out_buf);
                for i in 0..reader.len() {
                    let mut entry = reader.by_index(i).unwrap();
                    let name = entry.name().unwrap().into_owned();
                    let mut data = Vec::new();
                    entry.read_to_end(&mut data).unwrap();
                    if name == "xl/workbook.xml" {
                        let xml = String::from_utf8(data).unwrap();
                        let patched = xml.replacen("<sheet ", "<sheet state=\"hidden\" ", 1);
                        data = patched.into_bytes();
                    }
                    let opts = zip::write::SimpleFileOptions::default()
                        .compression_method(entry.compression());
                    writer.start_file(name, opts).unwrap();
                    writer.write_all(&data).unwrap();
                }
                writer.finish().unwrap();
            }
            std::fs::write(&hidden_path, out_buf.into_inner()).unwrap();
        }

        // 5. 正常文件 B（排在异常文件之后，验证批处理绝不中断）
        let good2 = src_dir.join("good2.xlsx");
        crate::xlsx::save_atomic(&good2, &make_sample_workbook("最后一笔", 99.0)).unwrap();

        let inputs = vec![
            ConvertInput::from_path(good1, PathBuf::new()),
            ConvertInput::from_path(corrupt, PathBuf::new()),
            ConvertInput::from_path(enc_path, PathBuf::new()),
            ConvertInput::from_path(hidden_path, PathBuf::new()),
            ConvertInput::from_path(good2, PathBuf::new()),
        ];
        let opts = ConvertOptions {
            format: ConvertFormat::Csv,
            output_dir: out_dir.clone(),
            ..Default::default()
        };
        let res =
            run_batch(&inputs, &opts, &ConvertControl::default(), &|_, _| None, None).unwrap();
        assert_eq!(res.summary.total, 5);
        assert_eq!(res.summary.succeeded, 2);
        assert_eq!(res.summary.skipped, 1);
        assert_eq!(res.summary.failed, 2);
        assert!(matches!(res.records[0].status, FileStatus::Done { .. }));
        assert!(matches!(res.records[1].status, FileStatus::Failed(_)));
        match &res.records[2].status {
            FileStatus::Failed(reason) => {
                assert!(reason.contains("密码") || reason.contains("加密"), "{reason}");
            }
            other => panic!("encrypted file should fail cleanly: {other:?}"),
        }
        assert!(matches!(res.records[3].status, FileStatus::Skipped(_)));
        assert!(matches!(res.records[4].status, FileStatus::Done { .. }));
        assert!(out_dir.join("good1.csv").exists());
        assert!(out_dir.join("good2.csv").exists());
    }

    #[test]
    fn batch_convert_report_sheet_builder_captures_all_statuses_and_roundtrips() {
        let dir = tempfile::tempdir().unwrap();
        let out_dir = dir.path().join("out");
        let result = BatchResult {
            records: vec![
                FileRecord {
                    input: ConvertInput::from_path(PathBuf::from("a.xls"), PathBuf::new()),
                    status: FileStatus::Done {
                        outputs: vec![out_dir.join("a.xlsx")],
                        elapsed_ms: 42,
                    },
                },
                FileRecord {
                    input: ConvertInput::from_path(PathBuf::from("b.csv"), PathBuf::new()),
                    status: FileStatus::Skipped("目标文件已存在：b.xlsx".into()),
                },
                FileRecord {
                    input: ConvertInput::from_path(PathBuf::from("c.xlsx"), PathBuf::new()),
                    status: FileStatus::Failed("文件已加密，需要打开密码".into()),
                },
                FileRecord {
                    input: ConvertInput::from_path(PathBuf::from("d.xlsx"), PathBuf::new()),
                    status: FileStatus::Pending,
                },
            ],
            summary: BatchSummary {
                total: 4,
                succeeded: 1,
                skipped: 1,
                failed: 1,
                pending: 1,
                output_files: 1,
                total_elapsed_ms: 55,
                cancelled: true,
            },
            output_dir: out_dir,
            format: ConvertFormat::Xlsx,
        };

        let (sheet, styles) = build_report_sheet(&result);
        assert_eq!(sheet.name, "批量转换报告");
        assert_eq!(sheet.freeze, Some((1, 0)));
        assert_eq!(sheet.value(0, 0), Value::text("序号"));
        assert_eq!(sheet.value(0, 3), Value::text("状态"));
        assert_eq!(sheet.value(1, 2), Value::text("XLS"));
        assert_eq!(sheet.value(1, 3), Value::text("完成"));
        assert_eq!(sheet.value(1, 5), Value::Number(42.0));
        assert_eq!(sheet.value(2, 3), Value::text("跳过"));
        assert_eq!(sheet.value(3, 3), Value::text("失败"));
        assert_eq!(sheet.value(3, 6), Value::text("文件已加密，需要打开密码"));
        assert_eq!(sheet.value(4, 3), Value::text("未处理"));
        assert_eq!(sheet.value(5, 0), Value::text("汇总"));

        // XLSX 保存重开往返校验
        let mut wb = Workbook::new_blank();
        wb.styles = styles;
        wb.sheets = vec![sheet];
        let path = dir.path().join("report.xlsx");
        crate::xlsx::save_atomic(&path, &wb).unwrap();
        let reopened = crate::xlsx::load(&path).unwrap();
        assert_eq!(reopened.sheets[0].name, "批量转换报告");
        assert_eq!(reopened.sheets[0].value(1, 5), Value::Number(42.0));
        assert_eq!(
            reopened.sheets[0].value(3, 6),
            Value::text("文件已加密，需要打开密码")
        );
    }

    #[test]
    fn batch_convert_xlsx_preserves_relative_external_links_at_same_and_different_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let src_dir = dir.path().join("reports");
        let sub_out = src_dir.join("out");
        let sibling_out = dir.path().join("archive");
        std::fs::create_dir_all(&src_dir).unwrap();

        let prices_path = src_dir.join("prices.xlsx");
        let prices_wb = make_sample_workbook("单价表", 88.0);
        crate::xlsx::save_atomic(&prices_path, &prices_wb).unwrap();

        let mut q1_wb = make_sample_workbook("季度汇总", 100.0);
        q1_wb.sheets[0].set(
            2,
            1,
            Cell {
                value: Value::Number(88.0),
                formula: Some("='[1]销售'!B2".into()),
            },
        );
        q1_wb.links.push(crate::xlinks::ExternalBook {
            index: 1,
            part: "xl/externalLinks/externalLink1.xml".into(),
            target: "prices.xlsx".into(),
            abs: None,
            sheets: vec!["销售".into()],
            defined_names: Vec::new(),
            cache: Default::default(),
            refreshed: false,
        });
        let q1_path = src_dir.join("q1.xlsx");
        crate::xlsx::save_atomic(&q1_path, &q1_wb).unwrap();

        let input = ConvertInput::from_path(q1_path.clone(), PathBuf::new());

        // 1. 输出到源目录同级（AutoRename 生成 q1 (2).xlsx）：相对链接必须保持 prices.xlsx，不得变成 ../prices.xlsx
        let opts_same = ConvertOptions {
            format: ConvertFormat::Xlsx,
            output_dir: src_dir.clone(),
            collision: CollisionPolicy::AutoRename,
            recalc_formulas: false,
            ..Default::default()
        };
        let res_same = run_batch(
            std::slice::from_ref(&input),
            &opts_same,
            &ConvertControl::default(),
            &|_, _| None,
            None,
        )
        .unwrap();
        assert_eq!(res_same.summary.succeeded, 1);
        let same_out = src_dir.join("q1 (2).xlsx");
        let loaded_same = crate::xlsx::load(&same_out).unwrap();
        assert_eq!(loaded_same.links.len(), 1);
        assert_eq!(
            loaded_same.links[0].target, "prices.xlsx",
            "同目录批量转 .xlsx 不得因临时子目录多拼一层 ../"
        );

        // 2. 输出到下级子目录 reports/out/q1.xlsx：应恰好重基为 ../prices.xlsx（而非 ../../prices.xlsx）
        let opts_sub = ConvertOptions {
            format: ConvertFormat::Xlsx,
            output_dir: sub_out.clone(),
            recalc_formulas: false,
            ..Default::default()
        };
        let res_sub = run_batch(
            std::slice::from_ref(&input),
            &opts_sub,
            &ConvertControl::default(),
            &|_, _| None,
            None,
        )
        .unwrap();
        assert_eq!(res_sub.summary.succeeded, 1);
        let loaded_sub = crate::xlsx::load(&sub_out.join("q1.xlsx")).unwrap();
        assert_eq!(loaded_sub.links.len(), 1);
        assert_eq!(loaded_sub.links[0].target, "../prices.xlsx");

        // 3. 输出到兄弟目录 archive/q1.xlsx：应恰好重基为 ../reports/prices.xlsx
        let opts_sib = ConvertOptions {
            format: ConvertFormat::Xlsx,
            output_dir: sibling_out.clone(),
            recalc_formulas: false,
            ..Default::default()
        };
        let res_sib = run_batch(
            std::slice::from_ref(&input),
            &opts_sib,
            &ConvertControl::default(),
            &|_, _| None,
            None,
        )
        .unwrap();
        assert_eq!(res_sib.summary.succeeded, 1);
        let loaded_sib = crate::xlsx::load(&sibling_out.join("q1.xlsx")).unwrap();
        assert_eq!(loaded_sib.links.len(), 1);
        assert_eq!(loaded_sib.links[0].target, "../reports/prices.xlsx");

        // 4. 任一目录均不得残留 .~cellan-convert-* 临时文件
        for d in [&src_dir, &sub_out, &sibling_out] {
            for entry in std::fs::read_dir(d).unwrap() {
                let name = entry.unwrap().file_name().to_string_lossy().into_owned();
                assert!(!name.contains("cellan-convert"), "残留临时文件：{name}");
            }
        }
    }

    #[test]
    fn batch_convert_csv_mid_publish_cancel_and_error_roll_back_all_published_sheets() {
        let dir = tempfile::tempdir().unwrap();
        let src_path = dir.path().join("multi.xlsx");
        let mut wb = make_sample_workbook("表一数据", 10.0);
        let mut s2 = Sheet::new("表二");
        s2.set(0, 0, text_cell("列2"));
        let mut s3 = Sheet::new("表三");
        s3.set(0, 0, text_cell("列3"));
        wb.sheets.push(s2);
        wb.sheets.push(s3);
        crate::xlsx::save_atomic(&src_path, &wb).unwrap();

        let input = ConvertInput::from_path(src_path, PathBuf::new());

        // Case A: 发布第 1 张分表后触发取消 -> 必须回滚已发布的第 1 张，不计入 succeeded
        let out_cancel = dir.path().join("out_cancel");
        let opts_cancel = ConvertOptions {
            format: ConvertFormat::Csv,
            output_dir: out_cancel.clone(),
            csv_scope: CsvSheetScope::AllVisibleSheets,
            ..Default::default()
        };
        let ctl = std::sync::Arc::new(ConvertControl::new(1));
        let ctl_hook = std::sync::Arc::clone(&ctl);
        TEST_AFTER_CSV_PUBLISH.with(|h| {
            *h.borrow_mut() = Some(Box::new(move |count, _dest, _stage_dir| {
                if count == 1 {
                    ctl_hook.cancel();
                }
            }));
        });
        let res_cancel = run_batch(
            std::slice::from_ref(&input),
            &opts_cancel,
            &ctl,
            &|_, _| None,
            None,
        )
        .unwrap();
        TEST_AFTER_CSV_PUBLISH.with(|h| *h.borrow_mut() = None);

        assert!(res_cancel.summary.cancelled);
        assert_eq!(
            res_cancel.summary.succeeded, 0,
            "中途取消不得将半成品误报为成功"
        );
        assert!(matches!(res_cancel.records[0].status, FileStatus::Skipped(_)));
        let remaining_cancel: Vec<_> = std::fs::read_dir(&out_cancel)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            remaining_cancel.is_empty(),
            "中途取消必须回滚本工作簿已发布的分表，残留：{remaining_cancel:?}"
        );

        // Case B: 发布第 1 张后第 2 张暂存文件缺失触发发布失败 -> 必须回滚第 1 张并返回 Failed
        let out_err = dir.path().join("out_err");
        let opts_err = ConvertOptions {
            format: ConvertFormat::Csv,
            output_dir: out_err.clone(),
            csv_scope: CsvSheetScope::AllVisibleSheets,
            ..Default::default()
        };
        TEST_AFTER_CSV_PUBLISH.with(|h| {
            *h.borrow_mut() = Some(Box::new(move |count, _dest, stage_dir| {
                if count == 1 {
                    for e in std::fs::read_dir(stage_dir).unwrap().flatten() {
                        let _ = std::fs::remove_file(e.path());
                    }
                }
            }));
        });
        let res_err = run_batch(
            std::slice::from_ref(&input),
            &opts_err,
            &ConvertControl::new(1),
            &|_, _| None,
            None,
        )
        .unwrap();
        TEST_AFTER_CSV_PUBLISH.with(|h| *h.borrow_mut() = None);

        assert_eq!(res_err.summary.succeeded, 0);
        assert_eq!(res_err.summary.failed, 1);
        assert!(matches!(res_err.records[0].status, FileStatus::Failed(_)));
        let remaining_err: Vec<_> = std::fs::read_dir(&out_err)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            remaining_err.is_empty(),
            "中途发布失败必须回滚本工作簿已发布的分表，残留：{remaining_err:?}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn rollback_reports_files_that_stay_locked() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (free, locked) = (dir.path().join("a.csv"), dir.path().join("b.csv"));
        std::fs::write(&free, "1").unwrap();
        std::fs::write(&locked, "2").unwrap();
        let hold = std::fs::OpenOptions::new().read(true).share_mode(1).open(&locked).unwrap();
        let own = |p: &PathBuf| StagedVersion::of(p).published(p.clone());
        let note = rollback_published_files(&[own(&free), own(&locked)]).unwrap();
        assert!(note.contains("b.csv") && !note.contains("a.csv"), "{note}");
        assert!(!free.exists());
        drop(hold);
        assert_eq!(rollback_published_files(&[own(&locked)]), None);
    }

    #[cfg(windows)]
    #[test]
    fn m314x_split_export_cancel_keeps_a_file_someone_else_put_in_its_place() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("book.xlsx");
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, crate::model::Cell { value: crate::model::Value::Number(1.), formula: None });
        let mut second = wb.sheets[0].clone();
        second.name = "Second".into();
        second.identity = crate::Sheet::new("x").identity;
        wb.sheets.push(second);
        crate::xlsx::save_atomic(&src, &wb).unwrap();
        // replace: another file moved over the name. rewrite: new contents of the same size with
        // the old write time. none: nobody touched it, so cancelling leaves nothing behind.
        for mode in ["replace", "rewrite", "none"] {
            let out = dir.path().join(mode);
            let options = ConvertOptions {
                format: ConvertFormat::Csv,
                output_dir: out.clone(),
                csv_scope: CsvSheetScope::AllVisibleSheets,
                ..Default::default()
            };
            let ctl = std::sync::Arc::new(ConvertControl::new(1));
            let (hook, spare) = (ctl.clone(), dir.path().join(format!("{mode}.new")));
            TEST_AFTER_CSV_PUBLISH.with(|h| {
                *h.borrow_mut() = Some(Box::new(move |count, dest, _| {
                    if count != 1 {
                        return;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(40));
                    if mode == "replace" {
                        std::fs::write(&spare, "replacement").unwrap();
                        std::fs::rename(&spare, dest).unwrap();
                    } else if mode == "rewrite" {
                        let meta = std::fs::metadata(dest).unwrap();
                        std::fs::write(dest, vec![b'7'; meta.len() as usize]).unwrap();
                        std::fs::File::options().write(true).open(dest).unwrap()
                            .set_modified(meta.modified().unwrap()).unwrap();
                    }
                    hook.cancel();
                }));
            });
            let result = run_batch(
                &[ConvertInput::from_path(src.clone(), PathBuf::new())],
                &options,
                &ctl,
                &|_, _| None,
                None,
            )
            .unwrap();
            TEST_AFTER_CSV_PUBLISH.with(|h| *h.borrow_mut() = None);
            assert_eq!(result.summary.succeeded, 0, "{mode}");
            let left: Vec<_> = std::fs::read_dir(&out).unwrap().map(|e| e.unwrap().path()).collect();
            if mode == "none" {
                assert!(left.is_empty(), "{left:?}");
                continue;
            }
            assert_eq!(left.len(), 1, "{mode}: {left:?}");
            let kept = std::fs::read(&left[0]).unwrap();
            assert!(if mode == "replace" { kept == b"replacement" } else { kept.iter().all(|b| *b == b'7') });
            let FileStatus::Skipped(why) = &result.records[0].status else { panic!("{mode}") };
            assert!(why.contains("已保留"), "{mode}: {why}");
        }
    }

    #[test]
    fn batch_convert_encrypted_xlsx_to_pdf_preserves_lazy_floating_pictures() {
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
        let enc_path = dir.path().join("sealed_with_pic.xlsx");
        let out_dir = dir.path().join("pdf_out");

        let mut wb = make_sample_workbook("盖章单据", 500.0);
        wb.sheets[0].pictures.push(crate::pic::Picture {
            rect: (1, 2, 4, 4),
            off: [0; 4],
            part: "xl/media/image1.png".into(),
            data: Some(std::sync::Arc::new(PNG_1X1.to_vec())),
            ext: "png".into(),
            name: "Seal".into(),
            rot_deg: 0.0,
            crop: [0.0; 4],
            ..Default::default()
        });
        wb.sheets[0].pictures_dirty = true;
        wb.encryption = Some(EncryptionSettings::new("pdfpass"));
        crate::xlsx::save_atomic(&enc_path, &wb).unwrap();
        assert!(crate::crypto::needs_password(&enc_path));

        let font_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../assets/fonts/subset/NotoSansSC-Regular.subset.ttf");
        let regular_font = crate::pdf::Font::load(&font_path).unwrap();
        let renderer = |book: &Workbook, source: Option<&Path>, scope: PdfScope, dest: &Path| {
            let pack = PdfFontPack {
                regular: regular_font.clone(),
                bold: None,
                fallback: None,
                fallback_bold: None,
            };
            render_workbook_pdf_with_pack(book, source, scope, dest, pack)
        };

        let inputs = vec![ConvertInput::from_path(enc_path, PathBuf::new())];
        let opts = ConvertOptions {
            format: ConvertFormat::Pdf,
            output_dir: out_dir.clone(),
            pdf_scope: PdfScope::WholeWorkbook,
            ..Default::default()
        };
        let res = run_batch(
            &inputs,
            &opts,
            &ConvertControl::new(1),
            &|_, _| Some("pdfpass".into()),
            Some(&renderer),
        )
        .unwrap();
        assert_eq!(res.summary.succeeded, 1);
        let pdf_bytes = std::fs::read(out_dir.join("sealed_with_pic.pdf")).unwrap();
        assert!(pdf_bytes.starts_with(b"%PDF-"));
        let pdf_text = String::from_utf8_lossy(&pdf_bytes);
        assert!(
            pdf_text.contains("/Subtype /Image"),
            "加密 .xlsx 延迟浮动图片必须渲染进转换出的 PDF"
        );
    }

    #[test]
    fn path_dedup_key_normalizes_windows_unc_verbatim_and_non_ascii_safely() {
        let verbatim_unc = normalize_dedup_key_str(r"\\?\UNC\FileServer\Finance\2026\Q1.xlsx");
        let verbatim_unc_lower =
            normalize_dedup_key_str(r"\\?\unc\fileserver\finance\2026\q1.xlsx");
        let plain_unc = normalize_dedup_key_str(r"\\FileServer\Finance\2026\Q1.xlsx");
        let slash_unc = normalize_dedup_key_str("//fileserver/finance/2026/q1.xlsx");
        assert_eq!(verbatim_unc, plain_unc);
        #[cfg(windows)]
        {
            assert_eq!(verbatim_unc, verbatim_unc_lower);
            assert_eq!(verbatim_unc, slash_unc);
            assert!(
                verbatim_unc.starts_with(r"\\fileserver\"),
                "UNC 前缀必须还原为 \\\\server\\share：{verbatim_unc}"
            );
            assert_eq!(
                normalize_dedup_key_str(r"\\?\D:\财务\月报.xlsx"),
                normalize_dedup_key_str(r"d:/财务/月报.xlsx")
            );
        }
        // 含多字节中文字符的路径切片不得 panic
        let zh = normalize_dedup_key_str("中文目录/季度报表.xlsx");
        assert!(zh.contains("季度报表.xlsx"));
    }

    #[cfg(windows)]
    #[test]
    fn publish_staged_file_retries_transient_sharing_violation() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let staged = dir.path().join(".~cellan-convert-locktest.xlsx");
        std::fs::write(&staged, b"payload-ok").unwrap();

        // 模拟杀毒软件/搜索索引器短暂共享读锁住暂存文件（阻止移动），60ms 后释放
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&staged)
            .unwrap();
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(60));
            drop(held);
        });
        let outcome =
            publish_staged_file(&staged, dir.path(), "report", "xlsx", CollisionPolicy::AutoRename)
                .unwrap();
        releaser.join().unwrap();
        match outcome {
            PublishOutcome::Written(dest) => {
                let dest = dest.into_path();
                assert_eq!(dest, dir.path().join("report.xlsx"));
                assert_eq!(std::fs::read(&dest).unwrap(), b"payload-ok");
                assert!(!staged.exists());
            }
            PublishOutcome::Skipped(p) => panic!("unexpected skip: {}", p.display()),
        }
    }

    #[test]
    fn h6_batch_convert_signed_workbook_to_xlsx_succeeds_without_clobber() {
        use std::io::Write as _;

        let dir = tempfile::tempdir().unwrap();
        let src_dir = dir.path().join("signed_in");
        let sub_out = src_dir.join("xlsx_out");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::create_dir_all(&sub_out).unwrap();

        let signed_xls = src_dir.join("signed_report.xls");
        let wb = make_sample_workbook("已签报表", 1234.5);
        crate::xlsx::save_atomic(&signed_xls, &wb).unwrap();
        {
            let mut cf = cfb::open_rw(&signed_xls).unwrap();
            cf.create_storage("/_xmlsignatures").unwrap();
            cf.create_stream("/_xmlsignatures/1")
                .unwrap()
                .write_all(b"<Signature/>")
                .unwrap();
            cf.flush().unwrap();
        }
        assert!(crate::document_sign::is_signed(&signed_xls).unwrap());
        let orig_bytes = std::fs::read(&signed_xls).unwrap();

        let mut loaded = crate::xlsx::load(&signed_xls).unwrap();
        assert!(
            loaded.document_signature_source.is_some(),
            "loaded signed workbook must retain document_signature_source"
        );
        // Attach a relative external link to verify H6 keeps sibling staging so link rebasing
        // uses `target_dir` directly (no extra `../` from nested staging subdirs).
        loaded.links.push(crate::xlinks::ExternalBook {
            index: 1,
            part: "xl/externalLinks/externalLink1.xml".into(),
            target: "prices.xlsx".into(),
            abs: None,
            sheets: vec!["单价".into()],
            defined_names: Vec::new(),
            cache: Default::default(),
            refreshed: false,
        });

        let opts_auto = ConvertOptions {
            format: ConvertFormat::Xlsx,
            output_dir: sub_out.clone(),
            collision: CollisionPolicy::AutoRename,
            recalc_formulas: false,
            ..Default::default()
        };

        // 1. Export signed workbook to subdirectory `signed_in/xlsx_out/signed_report.xlsx`.
        let out_xlsx = match export_single_xlsx(
            &loaded,
            &sub_out,
            "signed_report",
            &opts_auto,
            &ConvertControl::default(),
        )
        .expect("signed workbook export_single_xlsx must not fail save_unsigned_copy existence guard")
        {
            ExportOutcome::Written(paths) => {
                assert_eq!(paths.len(), 1);
                paths[0].clone()
            }
            ExportOutcome::Skipped(r) => panic!("unexpected skip: {r}"),
            ExportOutcome::Cancelled => panic!("unexpected cancel"),
        };
        assert_eq!(out_xlsx, sub_out.join("signed_report.xlsx"));
        assert!(
            !crate::document_sign::is_signed(&out_xlsx).unwrap(),
            "converted xlsx must be unsigned"
        );
        let reopened = crate::xlsx::load(&out_xlsx).unwrap();
        assert_eq!(reopened.sheets[0].value(1, 0), Value::text("已签报表"));
        assert_eq!(reopened.sheets[0].value(1, 1), Value::Number(1234.5));
        assert_eq!(
            reopened.links.first().map(|l| l.target.as_str()),
            Some("../prices.xlsx"),
            "signed workbook export to subdir must rebase relative link to ../prices.xlsx (not ../../prices.xlsx)"
        );

        // 2. Second run with AutoRename must not clobber the first output and writes "(2)".
        let out_xlsx_2 = match export_single_xlsx(
            &loaded,
            &sub_out,
            "signed_report",
            &opts_auto,
            &ConvertControl::default(),
        )
        .unwrap()
        {
            ExportOutcome::Written(paths) => paths[0].clone(),
            other => panic!("expected Written, got {}", matches!(other, ExportOutcome::Cancelled)),
        };
        assert_eq!(out_xlsx_2, sub_out.join("signed_report (2).xlsx"));

        // 3. SkipExisting must return Skipped and clean up staged file without touching existing output.
        let opts_skip = ConvertOptions {
            collision: CollisionPolicy::SkipExisting,
            ..opts_auto.clone()
        };
        let skipped = export_single_xlsx(
            &loaded,
            &sub_out,
            "signed_report",
            &opts_skip,
            &ConvertControl::default(),
        )
        .unwrap();
        assert!(matches!(skipped, ExportOutcome::Skipped(_)));

        // 4. Same-dir export preserves relative link as `prices.xlsx` without adding `../`.
        let same_dir_out = match export_single_xlsx(
            &loaded,
            &src_dir,
            "signed_report",
            &opts_auto,
            &ConvertControl::default(),
        )
        .unwrap()
        {
            ExportOutcome::Written(paths) => paths[0].clone(),
            _ => panic!("expected Written for same-dir signed export"),
        };
        assert_eq!(same_dir_out, src_dir.join("signed_report.xlsx"));
        let reopened_same = crate::xlsx::load(&same_dir_out).unwrap();
        assert_eq!(
            reopened_same.links.first().map(|l| l.target.as_str()),
            Some("prices.xlsx")
        );

        // 5. Original signed file stays byte-for-byte untouched and no temp files remain.
        assert_eq!(std::fs::read(&signed_xls).unwrap(), orig_bytes);
        for d in [&src_dir, &sub_out] {
            for entry in std::fs::read_dir(d).unwrap() {
                let name = entry.unwrap().file_name().to_string_lossy().into_owned();
                assert!(!name.contains("cellan-convert"), "leftover temp file: {name}");
            }
        }
    }
}

#[cfg(test)]
#[path = "m5p2c_m_batch.rs"]
mod m5p2c_m;
