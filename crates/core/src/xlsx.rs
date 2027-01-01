use crate::xml_scope::UnqualifiedAttrs;
use crate::model::{Cell, DateSystem, Sheet, Value, Workbook};
#[path = "ods_formula.rs"]
mod ods_formula;
#[path = "xlsx_binary.rs"]
mod binary;
#[path = "biff8_native.rs"]
mod biff8;
pub use crate::biff8_pivot_extra::biff8_grid_report_count;
#[path = "biff8_reloc.rs"]
pub(crate) mod biff8_reloc;
#[path = "biff8_rowblock.rs"]
pub(crate) mod biff8_rowblock;
#[path = "xlsx_biff_reference_cache.rs"]
mod biff_reference_cache;
#[path = "xlsx_biff_text.rs"]
mod biff_text_io;
#[path = "biff_office_xml.rs"]
mod biff_office_xml;
#[path = "xlsx_biff_office.rs"]
mod biff_office_strings;
pub(crate) use biff8::ensure_unsigned as ensure_unsigned_biff;
pub(crate) use biff8::check_source as check_detached_biff_source;
pub(crate) use biff8::same_biff8_unchanged_metadata;
#[path = "xlsx_office.rs"]
mod office;
use anyhow::{Context, Result};
use calamine::{open_workbook_auto, Data, Reader};
#[path = "xlsx_save_target.rs"]
mod save_target;
pub use save_target::{SaveTarget, export_folder, write_new_file};
pub(crate) use save_target::{PublishedFile, StagedVersion, TakeBack};
use std::borrow::Cow;
use std::path::Path;

/// 从单次读取的 BIFF `Workbook` 流中还原列宽、行高与预去重样式，避免多次整包重读 `.xls`。
fn apply_xls_meta_stream(stream: &[u8], wb: &mut Workbook) {
    binary::read_access(stream, wb);
    let sizes = crate::xls_layout::parse(stream);
    let by_name: std::collections::HashMap<_, _> = sizes.sheets.iter()
        .map(|sizes| (sizes.name.as_str(), sizes)).collect();
    for sheet in &mut wb.sheets {
        let Some(sz) = by_name.get(sheet.name.as_str()) else { continue };
        if let Some(width) = sz.default_col_width {
            sheet.cols.set_default(width);
        }
        for (a, b, w) in sz.cols.iter() {
            if b.saturating_sub(*a) < 1024 {
                sheet.cols.set_many((*a..=*b).map(|c| (c, *w)));
            } else {
                sheet.cols.set_default(*w);
            }
        }
        if let Some(def_h) = sz.default_row_height
            && (def_h - crate::layout::DEFAULT_ROW_H).abs() > 0.5
        {
            sheet.rows.set_default(def_h);
        }
        sheet.rows.set_many(sz.rows.iter().map(|(r, h)| (*r, *h)));
        if !sz.auto_row_heights.is_empty() {
            sheet.auto_row_heights = crate::layout::HiddenIndices::from_intervals(
                sz.auto_row_heights.iter().map(|&r| (r, r)),
            );
        }
        sheet.hidden_cols = crate::layout::HiddenIndices::from_intervals(sz.hidden_cols.iter().copied());
        sheet.hidden_rows_user = crate::xls_layout::hidden_rows(
            sz.rows_hidden_by_default, &sz.visible_rows, &sz.hidden_rows,
        );
        sheet.row_levels.extend(sz.row_levels.iter().copied());
        for &(first, last, level) in &sz.col_levels {
            sheet.col_levels.extend((first..=last).map(|col| (col, level)));
        }
        if let Some((below, right)) = sz.outline_summary {
            sheet.outline_summary_below = below;
            sheet.outline_summary_right = right;
        }
        if let Some(symbols) = sz.outline_symbols {
            sheet.outline_symbols = symbols;
        }
        sheet.freeze=sz.freeze;
        if let Some(percent) = sz.zoom_scale {
            sheet.zoom_scale = percent;
        }
        if let Some(g) = sz.show_gridlines {
            sheet.show_gridlines = g;
        }
        if let Some(h) = sz.show_headings {
            sheet.show_headings = h;
        }
        if sz.open_active_cell.is_some() {
            sheet.open_active_cell = sz.open_active_cell;
        }
        if sz.open_top_left.is_some() {
            sheet.open_top_left = sz.open_top_left;
        }
        if sz.tab_color.is_some() {
            sheet.tab_color = sz.tab_color;
        }
        sheet.page = sz.page.clone();
        for (address,link) in &sz.links {sheet.hyperlinks.insert(*address, link.clone());}
        sheet.protection = sz.protection.clone();
        if !sz.protected_ranges.is_empty() {
            sheet.protected_ranges = sz.protected_ranges.clone();
        }
        sheet.hidden = sz.visibility != crate::model::SheetVisibility::Visible;
        sheet.very_hidden = sz.visibility == crate::model::SheetVisibility::VeryHidden;
    }
    if let Some(active_name) = sizes.active_sheet_name.as_deref()
        && let Some(idx) = wb
            .sheets
            .iter()
            .position(|s| s.name == active_name && !s.hidden)
    {
        wb.active_sheet = Some(idx);
    }
    crate::xls_style::apply_stream_to_workbook(stream, wb);
}

/// .xls 的样式/列宽/行高/批注（供内置 BIFF 兜底分支单次复用）
fn apply_xls_meta_fallback(path: &Path, stream: &[u8], wb: &mut Workbook) {
    apply_xls_meta_stream(stream, wb);
    if let Ok(all) = crate::notes::load_notes(path) {
        for sheet in wb.sheets.iter_mut() {
            if let Some(list) = all.get(&sheet.name) {
                for n in list.iter() {
                    sheet.notes.insert(crate::model::CellRef::new(n.r, n.c), n.clone());
                }
            }
        }
    }
}
#[path = "xlsx_load.rs"]
pub(crate) mod sheets;
#[path = "xlsx_delta.rs"]
mod delta;
#[path = "xlsx_fresh.rs"]
mod fresh;
pub(crate) use fresh::decode_xstring;
#[path = "xlsx_dynamic.rs"]
mod dynamic;
#[path = "xlsx_rich_errors.rs"]
mod rich_errors;
pub(crate) use rich_errors::{NativeImage, NativeProjection, transient_native_handle};
pub(crate) use delta::SourceCells;
#[path = "xlsx_structure.rs"]
mod structure;
#[path = "xlsx_restored_sheet.rs"]
mod restored_sheet;
pub(crate) use restored_sheet::{Generation, SheetOrigins};
#[path = "xlsx_pivots.rs"]
mod pivots;
pub(crate) use pivots::is_session_pivot_cache_xml;

pub(crate) fn data_to_value(d: &Data, sys: DateSystem) -> Value {
    match d {
        Data::Empty => Value::Empty,
        Data::String(s) => Value::Text(s.as_str().into()),
        Data::Float(f) => Value::Number(*f),
        Data::Int(i) => Value::Number(*i as f64),
        Data::Bool(b) => Value::Bool(*b),
        Data::DateTime(dt) => Value::Number(dt.as_f64()),
        Data::DateTimeIso(s) => iso_date_value(s, sys),
        Data::DurationIso(s) => Value::Text(s.as_str().into()),
        // 低层错误类型要映射回我们自己的 ErrKind，不能 Debug 拼字符串：
        // `Data::Error` 的 Debug 输出和我们显示/存盘用的文本并不是一回事。
        Data::Error(e) => match e {
            calamine::CellErrorType::Div0 => Value::Error(crate::formula::ErrKind::Div0),
            calamine::CellErrorType::Name => Value::Error(crate::formula::ErrKind::Name),
            calamine::CellErrorType::NA => Value::Error(crate::formula::ErrKind::Na),
            calamine::CellErrorType::Num => Value::Error(crate::formula::ErrKind::Num),
            calamine::CellErrorType::Value => Value::Error(crate::formula::ErrKind::Value),
            calamine::CellErrorType::Ref => Value::Error(crate::formula::ErrKind::Ref),
            calamine::CellErrorType::Null => Value::Error(crate::formula::ErrKind::Null),
            _ => Value::Error(crate::formula::ErrKind::Value),
        },
    }
}

/// Excel uses numeric serials for ISO-typed date and time cells too.
pub(crate) fn iso_date_value(s: &str, sys: DateSystem) -> Value {
    let local = s.trim().strip_suffix('Z').unwrap_or(s.trim());
    let serial = if local.as_bytes().get(2) == Some(&b':') {
        crate::clipboard_xmlss::time_fraction(local)
    } else {
        crate::clipboard_xmlss::iso_to_serial(sys, local).map(|(serial, _)| serial)
    };
    serial.map(Value::Number).unwrap_or_else(|| Value::Text(s.into()))
}

/// 一次加载中发现的问题。`fatal` 表示"覆盖保存会丢掉用户的真实数据"，
/// 调用方（应用层）必须据此禁止普通覆盖保存，只能只读查看或另存抢救副本。
#[derive(Clone, Debug, PartialEq)]
pub struct LoadProblem {
    /// 工作表名（部件级问题为 None）
    pub sheet: Option<String>,
    /// 出问题的部件或环节，例如 `xl/worksheets/sheet1.xml`、`styles`、`sharedStrings`
    pub part: String,
    /// 丢了什么：单元格数据 / 公式 / 样式 / 关系 …
    pub what: String,
    pub detail: String,
    pub fatal: bool,
}

/// Calculation state reported by the OOXML producer. A cached value alone does
/// not say whether the calculation that produced it ever finished.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OpenFormulaCache {
    /// A worksheet formula actually reads another BIFF workbook or one of its names.
    pub uses_biff_external_operand: bool,
    /// A worksheet formula actually uses an add-in function CELLAN cannot calculate locally.
    pub uses_biff_addin_operand: bool,
    /// The workbook declares a completed calculation. `Workbook::calc_pending`
    /// and these per-cell exceptions take precedence over this declaration.
    pub declared_current: bool,
    /// Worksheet formula cells explicitly marked for the next calculation.
    pub dirty_formulas: Vec<crate::formula::deps::CellKey>,
    /// Cached source cells from the original BIFF8 file, for offline open-time calculation.
    pub offline_biff_inputs: Vec<crate::xlinks::ExternalBook>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct LoadDiag {
    pub problems: Vec<LoadProblem>,
    pub open_formula_cache: OpenFormulaCache,
    // Set only by the complete native BIFF8 decode, before attaching the validated original.
    preserved_biff_references: bool,
    /// True when the BIFF8 source CFB container passed `biff8_cfb::check_relocatable_cfb`.
    pub biff8_relocatable: bool,
}

impl LoadDiag {
    fn take_sheet_diagnostics(&mut self, sheet: usize, part: &mut sheets::Loaded) {
        self.problems.append(&mut part.diag.problems);
        self.open_formula_cache.dirty_formulas.extend(
            part.dirty_formulas.drain(..).map(|(row, col)| (sheet, row, col)),
        );
    }

    pub fn push(&mut self, sheet: Option<&str>, part: &str, what: &str, detail: String, fatal: bool) {
        self.problems.push(LoadProblem {
            sheet: sheet.map(|s| s.to_string()),
            part: part.into(),
            what: what.into(),
            detail,
            fatal,
        });
    }
    pub fn is_complete(&self) -> bool {
        self.problems.is_empty()
    }
    pub fn has_fatal(&self) -> bool {
        self.problems.iter().any(|p| p.fatal)
    }
    /// 给状态栏/对话框用的一句话摘要
    pub fn summary(&self) -> String {
        if self.problems.is_empty() {
            return String::new();
        }
        let fatal = self.problems.iter().filter(|p| p.fatal).count();
        let first = &self.problems[0];
        format!(
            "{} 处读取问题（{} 处会丢数据）：{}{} {}",
            self.problems.len(),
            fatal,
            first.sheet.as_deref().map(|s| format!("{s} ")).unwrap_or_default(),
            first.what,
            first.detail
        )
    }
}

/// XLS/ODS readers expose values, styles and formulas as separate ranges.
fn load_legacy_sheet(
    reader: &mut calamine::Sheets<std::io::BufReader<std::fs::File>>,
    sheet: &mut Sheet,
    styles: &mut crate::style::StyleTable,
    sys: DateSystem,
    diag: &mut LoadDiag,
) {
    let name = sheet.name.clone();
    let part = sheet.source_part.clone().unwrap_or_default();
    match reader.worksheet_range(&name) {
        Ok(range) => {
            let (r0, c0) = range.start().unwrap_or((0, 0));
            for (row, col, data) in range.used_cells() {
                let value = data_to_value(data, sys);
                if !value.is_empty() {
                    sheet.set(r0 + row as u32, c0 + col as u32, Cell { value, formula: None });
                }
            }
        }
        Err(e) => diag.push(Some(&name), &part, "全部单元格数据", format!("{e:#}"), true),
    }
    if let calamine::Sheets::Xls(x) = reader {
        if let Ok(regions) = x.merge_cells_by_sheet_name(&name) {
            sheet.merges = regions
                .iter()
                .map(|d| (d.start.0, d.start.1, d.end.0, d.end.1))
                .collect();
        }
    } else if !matches!(reader,calamine::Sheets::Xlsb(_)) {
        match reader.worksheet_style(&name) {
            Ok(range) => {
                for (row, col, style) in range.cells() {
                    let id = styles.intern(convert_style(style));
                    if id != 0 { sheet.set_style_loaded(row, col, id); }
                }
            }
            Err(e) => diag.push(Some(&name), &part, "单元格样式", format!("{e:#}"), true),
        }
    }
    match reader.worksheet_formula(&name) {
        Ok(range) => {
            let (r0, c0) = range.start().unwrap_or((0, 0));
            for (row, col, f) in range.used_cells().filter(|(_, _, f)| !f.is_empty()) {
                let r = r0 + row as u32;
                let c = c0 + col as u32;
                let mut cell = sheet.get(r, c).map(|c| c.into_owned()).unwrap_or_default();
                let converted = if matches!(reader, calamine::Sheets::Ods(_)) {
                    match ods_formula::to_excel(f) {
                        Ok(f) => f,
                        Err(err) => {
                            diag.push(Some(&name), &part, "OpenDocument 公式",
                                format!("{}：{err}，已保留缓存值", crate::model::cell_name(r, c)), true);
                            continue;
                        }
                    }
                } else {
                    format!("={}", f.trim_start_matches('='))
                };
                cell.formula = Some(crate::formula_from_ooxml(&converted).into());
                sheet.set(r, c, cell);
            }
        }
        Err(e) => diag.push(Some(&name), &part, "全部公式", format!("{e:#}"), true),
    }
}

/// Read values, cached results and shared-formula placements together. This
/// iterator visits physical cells even when the declared dimension is absent.
fn load_xlsx_cells(
    book: &mut calamine::Xlsx<std::io::BufReader<std::fs::File>>,
    sheet: &mut Sheet,
    sys: DateSystem,
) -> Result<()> {
    use calamine::XlsxFormulaMetadata as F;
    let mut reader = match book.worksheet_cells_reader(&sheet.name) {
        Err(calamine::XlsxError::NotAWorksheet(_)) => return Ok(()),
        result => result?,
    };
    let mut masters = std::collections::HashMap::<usize, ((u32, u32), String)>::new();
    let mut children = Vec::new();
    while let Some(record) = reader.next_cell_with_formula_metadata()? {
        let (row, col) = record.pos;
        let formula = match record.formula {
            Some(F::Shared { shared_index, formula, .. }) => {
                masters.insert(shared_index, (record.pos, formula.clone()));
                Some(formula)
            }
            Some(F::SharedDerived { shared_index }) => {
                children.push((row, col, shared_index));
                None
            }
            Some(F::Normal { formula }) => Some(formula),
            Some(_) => anyhow::bail!("无法读取的公式类型"),
            None => None,
        };
        let value = match record.value {
            calamine::DataRef::SharedString(text) => Value::Text(text.into()),
            calamine::DataRef::String(text) => Value::Text(text.into()),
            other => data_to_value(&other.into(), sys),
        };
        let formula = formula.filter(|f| !f.is_empty()).map(|f| {
            crate::formula_from_ooxml(&format!("={}", f.trim_start_matches('='))).into()
        });
        let cell = Cell { value, formula };
        if !cell.is_blank() { sheet.set(row, col, cell); }
    }
    for (row, col, index) in children {
        let ((r, c), master) = masters.get(&index).context("共享公式缺少主单元格")?;
        let translated = crate::refs::translate(master, i64::from(row) - i64::from(*r), i64::from(col) - i64::from(*c), &sheet.name);
        let mut cell = sheet.get(row, col).map(|c| c.into_owned()).unwrap_or_default();
        cell.formula = Some(crate::formula_from_ooxml(&format!("={translated}")).into());
        sheet.set(row, col, cell);
    }
    Ok(())
}

/// Office 加密文件是 CFB 容器，里面有一个叫 EncryptedPackage 的流。
/// 直接通过 CFB 扇区目录表跳转定位（~1.5KB），避免打开大型 `.xls` 时全盘逐块扫描。
fn is_password_encrypted(path: &Path) -> bool {
    crate::crypto::is_encrypted(path)
}

pub fn load(path: &Path) -> Result<Workbook> {
    load_diag(path).map(|(wb, _)| wb)
}

std::thread_local! {
    // 记录上一次 load_diag 实际走的读取分支，避免并行加载测试互相覆盖。
    static LAST_LOAD_KIND: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
}

/// 当前线程上一次加载实际走的分支。
pub fn last_load_kind() -> u8 {
    LAST_LOAD_KIND.with(|c| c.get())
}

fn set_load_kind(kind: u8) {
    LAST_LOAD_KIND.with(|c| c.set(kind));
}

/// 故障注入按“文件路径”登记，而不是进程级环境变量：
/// 同一测试进程里并行跑的其他加载不会被误伤（环境变量是全局的，会串台）。
static INJECT_WORKER_PANIC: std::sync::Mutex<Vec<std::path::PathBuf>> =
    std::sync::Mutex::new(Vec::new());
static INJECT_SIDE_PANIC: std::sync::Mutex<Vec<std::path::PathBuf>> =
    std::sync::Mutex::new(Vec::new());

fn canonical_or_self(path: &std::path::Path) -> std::path::PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// 测试用：让指定路径的主加载线程 panic。
pub fn inject_worker_panic(path: &std::path::Path) {
    INJECT_WORKER_PANIC
        .lock()
        .unwrap()
        .push(canonical_or_self(path));
}

/// 测试用：让指定路径的旁路扫描线程 panic。
pub fn inject_side_panic(path: &std::path::Path) {
    INJECT_SIDE_PANIC.lock().unwrap().push(canonical_or_self(path));
}

/// 测试用：清空全部注入（用例结束必须调用）。
pub fn clear_fault_injections() {
    INJECT_WORKER_PANIC.lock().unwrap().clear();
    INJECT_SIDE_PANIC.lock().unwrap().clear();
}

/// 测试用：按文件路径注册可控 Office 转换桩，确定性验证 `LOAD_STAGE_OFFICE_CONVERT` 期间的取消与完成边界。
#[doc(hidden)]
pub use office::TestConvertHookGuard as OfficeConvertHookGuard;

#[doc(hidden)]
pub fn install_office_convert_hook(
    path: &std::path::Path,
    hook: impl Fn(&std::path::Path, &std::path::Path, Option<&LoadControl>) -> std::result::Result<(), String>
        + Send
        + Sync
        + 'static,
) -> OfficeConvertHookGuard {
    office::install_test_convert_hook(path, hook)
}

fn injected(list: &std::sync::Mutex<Vec<std::path::PathBuf>>, path: &std::path::Path) -> bool {
    let p = canonical_or_self(path);
    list.lock().unwrap().iter().any(|x| *x == p)
}
pub const LOAD_KIND_UNKNOWN: u8 = 0;
pub const LOAD_KIND_BIFF_CALAMINE: u8 = 1;
pub const LOAD_KIND_BIFF_BUILTIN: u8 = 2;
pub const LOAD_KIND_OOXML: u8 = 3;

pub const LOAD_CANCELLED_ERR: &str = "LOAD_CANCELLED";

pub const LOAD_STAGE_NONE: u8 = 0;
pub const LOAD_STAGE_READING: u8 = 1;
pub const LOAD_STAGE_OFFICE_CONVERT: u8 = 2;
pub const LOAD_STAGE_PARSING: u8 = 3;
pub const LOAD_STAGE_VERIFYING: u8 = 4;
/// 工作表字节已读完，正在合并样式、对象并交给界面。此后没有可量化的进度。
pub const LOAD_STAGE_FINISHING: u8 = 5;

/// 异步打开工作簿时的字节级进度、阶段提示与取消控制柄。
#[derive(Debug, Default)]
pub struct LoadControl {
    pub done: std::sync::atomic::AtomicU64,
    pub total: std::sync::atomic::AtomicU64,
    pub cancel: std::sync::atomic::AtomicBool,
    pub stage: std::sync::atomic::AtomicU8,
}

impl LoadControl {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn set_stage(&self, stage: u8) {
        self.stage.store(stage, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn stage(&self) -> u8 {
        let stage = self.stage.load(std::sync::atomic::Ordering::Relaxed);
        if matches!(stage, LOAD_STAGE_NONE | LOAD_STAGE_PARSING) && self.bytes_finished() {
            return LOAD_STAGE_FINISHING;
        }
        stage
    }

    fn bytes_finished(&self) -> bool {
        let total = self.total.load(std::sync::atomic::Ordering::Relaxed);
        total > 0 && self.done.load(std::sync::atomic::Ordering::Relaxed) >= total
    }

    pub fn stage_label(&self) -> Option<&'static str> {
        match self.stage() {
            LOAD_STAGE_READING => Some("正在读取工作簿结构"),
            LOAD_STAGE_OFFICE_CONVERT => Some("正在调用本机 Office 转换原生格式"),
            LOAD_STAGE_PARSING => Some("正在解析工作表数据"),
            LOAD_STAGE_VERIFYING => Some("正在核验工作簿完整性"),
            LOAD_STAGE_FINISHING => Some("正在准备显示"),
            _ => None,
        }
    }

    /// 工作表字节的读取比例。读完后返回 `None`：后续步骤无法量化，不能让界面停在 100%。
    pub fn progress(&self) -> Option<f32> {
        let total = self.total.load(std::sync::atomic::Ordering::Relaxed);
        if total == 0 || self.bytes_finished() || self.stage() == LOAD_STAGE_FINISHING {
            return None;
        }
        let done = self.done.load(std::sync::atomic::Ordering::Relaxed);
        Some((done as f64 / total as f64).clamp(0.0, 1.0) as f32)
    }
}

pub fn is_load_cancelled_err(err: &anyhow::Error) -> bool {
    err.chain().any(|e| e.to_string().contains(LOAD_CANCELLED_ERR))
}

/// 读取工作簿并带回结构化诊断，包括缺失部件、受影响的内容和严重程度。
/// 仅需工作簿时可使用 [`load`]。
pub fn load_diag(path: &Path) -> Result<(Workbook, LoadDiag)> {
    load_diag_with_control(path, None)
}

#[cfg(test)]
std::thread_local! {
    static LAST_DRAWING_DECOMPRESS_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn last_drawing_decompress_count() -> usize {
    LAST_DRAWING_DECOMPRESS_COUNT.with(|c| c.get())
}

/// Per-load thread-safe single-flight cache of decoded `xl/drawings/drawingN.xml` parts,
/// shared across `pic`, `textbox`, `charts`, and `pivot_controls` so each drawing XML is
/// decompressed at most once per workbook open and discarded immediately when load completes.
#[derive(Default)]
pub(crate) struct DrawingXmlCache {
    entries: std::sync::Mutex<
        std::collections::HashMap<
            String,
            std::sync::Arc<std::sync::OnceLock<std::result::Result<std::sync::Arc<str>, String>>>,
        >,
    >,
    #[cfg(test)]
    decompressed: std::sync::atomic::AtomicUsize,
}

impl DrawingXmlCache {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    fn entry_cell(
        &self,
        part: &str,
    ) -> std::sync::Arc<std::sync::OnceLock<std::result::Result<std::sync::Arc<str>, String>>> {
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cell) = guard.get(part) {
            return std::sync::Arc::clone(cell);
        }
        let cell = std::sync::Arc::new(std::sync::OnceLock::new());
        guard.insert(part.to_owned(), std::sync::Arc::clone(&cell));
        cell
    }

    pub(crate) fn get_or_read<R: std::io::Read + std::io::Seek>(
        &self,
        zip: &mut zip::ZipArchive<R>,
        part: &str,
    ) -> Option<std::sync::Arc<str>> {
        self.get_or_read_result(zip, part).ok()
    }

    pub(crate) fn get_or_read_result<R: std::io::Read + std::io::Seek>(
        &self,
        zip: &mut zip::ZipArchive<R>,
        part: &str,
    ) -> Result<std::sync::Arc<str>> {
        let cell = self.entry_cell(part);
        let cached = cell.get_or_init(|| {
            #[cfg(test)]
            self.decompressed
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            read_zip_text(zip, part)
                .map(std::sync::Arc::<str>::from)
                .map_err(|e| format!("{e:#}"))
        });
        match cached {
            Ok(xml) => Ok(std::sync::Arc::clone(xml)),
            Err(msg) => Err(anyhow::anyhow!("{msg}")),
        }
    }

    #[cfg(test)]
    pub(crate) fn decompressed_count(&self) -> usize {
        self.decompressed.load(std::sync::atomic::Ordering::Relaxed)
    }
}

pub fn load_diag_with_control(
    path: &Path,
    ctrl: Option<std::sync::Arc<LoadControl>>,
) -> Result<(Workbook, LoadDiag)> {
    if ctrl.as_ref().is_some_and(|c| c.is_cancelled()) {
        anyhow::bail!(LOAD_CANCELLED_ERR);
    }
    if let Some(password) = crate::crypto::default_password_for(path)? {
        return load_with_password_diag_with_control(path, password, ctrl);
    }
    // Single-open OOXML fast path: open + mmap `path` once, inspect ZIP signatures using the
    // same in-memory `ZipArchive`, and pass it straight into `load_rust_inner` with zero
    // redundant `File::open + ZipArchive::new` calls. Skip `.xls` here so pseudo-`.xls` files
    // always go through `load_document_contents` -> `xls_pseudo`.
    if crate::office_compat::format(path) != Some(56)
        && let Some(ab) = sheets::ArchiveBytes::try_open_ooxml(path)?.map(std::sync::Arc::new)
    {
        let (mut shared_zip, package_stamp) = sheets::open_bytes_stamped(ab.as_slice(), true)?;
        let is_signed = ab.as_slice().starts_with(b"PK\x03\x04")
            && crate::document_sign::signed_opc(&mut shared_zip)?;
        if !is_signed {
            if shared_zip.index_for_name("xl/workbook.bin").is_some()
                && shared_zip.index_for_name("xl/workbook.xml").is_none()
            {
                let has_vba = shared_zip.index_for_name("xl/vbaProject.bin").is_some();
                drop(shared_zip);
                drop(ab);
                return load_document_contents_xlsb(path, has_vba, ctrl);
            }
            if crate::office_compat::format(path).is_none() {
                return load_rust_inner(path, ctrl, Some((&ab, shared_zip, package_stamp)));
            }
            drop(shared_zip);
            drop(ab);
            return load_document_contents(path, ctrl);
        }
        drop(shared_zip);
        drop(ab);
    } else if !crate::document_sign::is_signed(path)? {
        return load_document_contents(path, ctrl);
    }
    let digest = binary::native::digest(path)?;
    // Native Office opens an explicitly unsigned private input to expose the complete
    // editable model. The public file stays signed throughout the editing session.
    let mut native_error = None;
    let native = if crate::office_compat::format(path).is_some()
        && crate::office_compat::enabled()
        && !is_password_encrypted(path)
    {
        let dir = private_workbook_dir()?;
        let copy = dir.path().join("unsigned").with_extension(path.extension().unwrap_or_default());
        match crate::document_sign::unsigned_copy(path, &copy)
            .and_then(|()| load_document_contents(&copy, ctrl.clone()))
        {
            Ok(data) => Some(data),
            Err(e) if is_load_cancelled_err(&e) => return Err(e),
            Err(e) => {
                native_error = Some(e);
                None
            }
        }
    } else {
        None
    };
    let (mut wb, mut diag) = match native {
        Some(data) => data,
        None => load_document_contents(path, ctrl)?,
    };
    anyhow::ensure!(
        binary::native::digest(path)? == digest,
        "打开期间已签名原件发生变化，请重新打开"
    );
    if let Some(error) = native_error {
        diag.push(None, "Workbook", "签名原件编辑基准", format!("无法准备原生编辑副本：{error:#}"), false);
    }
    wb.path = Some(path.to_owned());
    wb.document_signature_source = Some(digest);
    diag.biff8_relocatable = false;
    if let Some(s) = wb.office_source.as_mut() {
        let s = std::sync::Arc::make_mut(s);
        s.original_digest = digest;
        if !s.has_normalized {
            s.normalized = path.to_owned();
        }
    }
    Ok((wb, diag))
}

/// Native BIFF8 loader driven by the already-read `BiffPreflight::wb_stream`
/// (zero redundant CFB opens). Uses the sparse single-pass `xls_read::load_biff_fast_stream`
/// (decoding `SHRFMLA`, `ARRAY`, 3D refs, styles, layout, notes, and `RECALCID` in one pass),
/// falling back to `calamine` / legacy builtin only if the stream is non-BIFF8 (e.g. BIFF5).
fn load_biff_native_stream(
    path: &Path,
    pf: &crate::office_compat::BiffPreflight,
    ctrl: Option<std::sync::Arc<LoadControl>>,
) -> Result<(Workbook, LoadDiag, bool, bool)> {
    if ctrl.as_ref().is_some_and(|c| c.is_cancelled()) {
        anyhow::bail!(LOAD_CANCELLED_ERR);
    }
    if injected(&INJECT_WORKER_PANIC, path) {
        panic!("注入：主加载线程 panic");
    }
    if let Some(c) = ctrl.as_deref() {
        c.set_stage(LOAD_STAGE_PARSING);
    }
    let stream = &pf.wb_stream;
    let cancel_fn = || ctrl.as_deref().is_some_and(LoadControl::is_cancelled);
    match crate::xls_read::try_load_biff8(path, stream, pf.has_vba, Some(&cancel_fn)) {
        Ok(Some(res)) => {
            set_load_kind(LOAD_KIND_BIFF_CALAMINE);
            let mut wb = res.workbook;
            let mut diag = LoadDiag::default();
            diag.biff8_relocatable = pf.biff8_relocatable;
            binary::apply_biff_missing_features(&res.missing_features, &mut diag);
            diag.preserved_biff_references = pf.preserved_references_only
                && res.formulas_complete
                && res.values_complete
                && res.text_complete
                && res.missing_features.iter().all(|feature| matches!(
                    *feature, "图形、图表或嵌入对象" | "定义名称"
                ));
            if !res.formulas_complete {
                let detail = res
                    .formula_issues
                    .first()
                    .map(|(sh, r, c, msg)| {
                        format!(
                            "{}!{}：{}（共 {} 处公式未完整解码）",
                            sh,
                            crate::model::cell_name(*r, *c),
                            msg,
                            res.formula_issues.len()
                        )
                    })
                    .unwrap_or_else(|| "工作簿包含无法完整解码的 BIFF8 公式".into());
                diag.push(None, "Workbook", "全部公式", detail, true);
            }
            diag.open_formula_cache.declared_current = res.cache_declared_current;
            diag.open_formula_cache.uses_biff_external_operand = res.uses_biff_external_operand;
            diag.open_formula_cache.uses_biff_addin_operand = res.uses_biff_addin_operand;
            diag.open_formula_cache.dirty_formulas = res.dirty_formulas;
            wb.load_incomplete = diag.has_fatal();
            mark_uncalculated_import(&mut wb, pf.has_uncalced);
            return Ok((
                wb,
                diag,
                res.text_complete && res.values_complete,
                res.formulas_complete,
            ));
        }
        Err(_) if cancel_fn() => anyhow::bail!(LOAD_CANCELLED_ERR),
        Err(e) => return Err(e),
        Ok(None) => {}
    }
    if pf.uses_default_password {
        return load_rust(path, ctrl).map(|(wb, diag)| (wb, diag, true, false));
    }
    let mut diag = LoadDiag::default();
    diag.biff8_relocatable = pf.biff8_relocatable;
    let mut reader = match open_workbook_auto(path) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("[load] calamine 打不开，改用内置 BIFF 读取器：{e}");
            set_load_kind(LOAD_KIND_BIFF_BUILTIN);
            let mut wb = crate::xls_read::load_from_stream(path, stream)?;
            wb.has_vba = pf.has_vba;
            apply_xls_meta_stream(stream, &mut wb);
            if pf.needs_office {
                if let Ok(all) = crate::notes::load_notes(path) {
                    for sheet in wb.sheets.iter_mut() {
                        if let Some(list) = all.get(&sheet.name) {
                            for n in list.iter() {
                                sheet
                                    .notes
                                    .insert(crate::model::CellRef::new(n.r, n.c), n.clone());
                            }
                        }
                    }
                }
            }
            binary::diagnose_biff(stream, &mut diag);
            wb.load_incomplete = diag.has_fatal();
            return Ok((wb, diag, true, false));
        }
    };
    set_load_kind(LOAD_KIND_BIFF_CALAMINE);
    let names = reader.sheet_names();
    let date_system = if crate::xls_read::read_date1904(stream) {
        crate::model::DateSystem::D1904
    } else {
        crate::model::DateSystem::D1900
    };
    let mut wb = Workbook::new_blank();
    wb.path = Some(path.to_path_buf());
    wb.has_vba = pf.has_vba;
    wb.date_system = date_system;
    wb.calc_manual = pf.calc_manual;
    wb.precision_as_displayed = crate::xls_read::precision_as_displayed(stream);
    crate::xls_read::apply_iteration_settings(stream, &mut wb);
    wb.sheets.clear();
    for name in &names {
        if ctrl.as_ref().is_some_and(|c| c.is_cancelled()) {
            anyhow::bail!(LOAD_CANCELLED_ERR);
        }
        let mut sheet = Sheet::new_blank(name.clone());
        sheet.loading = true;
        load_legacy_sheet(&mut reader, &mut sheet, &mut wb.styles, wb.date_system, &mut diag);
        sheet.loading = false;
        sheet.edited = false;
        wb.sheets.push(sheet);
    }
    if wb.sheets.is_empty() {
        wb.sheets.push(Sheet::new_blank("Sheet1"));
    }
    binary::diagnose_biff(stream, &mut diag);
    apply_xls_meta_stream(stream, &mut wb);
    if pf.needs_office {
        if let Ok(all) = crate::notes::load_notes(path) {
            for sheet in wb.sheets.iter_mut() {
                if let Some(list) = all.get(&sheet.name) {
                    for n in list.iter() {
                        sheet
                            .notes
                            .insert(crate::model::CellRef::new(n.r, n.c), n.clone());
                    }
                }
            }
        }
    }
    wb.load_incomplete = diag.has_fatal();
    mark_uncalculated_import(&mut wb, pf.has_uncalced);
    Ok((wb, diag, true, false))
}

fn load_document_contents_xlsb(
    path: &Path,
    has_vba: bool,
    ctrl: Option<std::sync::Arc<LoadControl>>,
) -> Result<(Workbook, LoadDiag)> {
    set_load_kind(LOAD_KIND_UNKNOWN);
    if ctrl.as_ref().is_some_and(|c| c.is_cancelled()) {
        anyhow::bail!(LOAD_CANCELLED_ERR);
    }
    if injected(&INJECT_WORKER_PANIC, path) {
        panic!("注入：主加载线程 panic");
    }
    let office_enabled = crate::office_compat::enabled();
    let (mut wb, mut diag) = binary::load_xlsb(path, has_vba, ctrl.as_deref())?;
    if office_enabled && crate::office_compat::format(path).is_some_and(|f| f != 56) {
        match office::load(path, &wb, ctrl) {
            Ok(result) => return Ok(result),
            Err(e) if is_load_cancelled_err(&e) => return Err(e),
            Err(e) => {
                if diag.has_fatal() {
                    if let Some(first) = diag.problems.first_mut() {
                        first.detail.push_str(&format!(" 本机转换未完成：{e}"));
                    }
                } else if crate::office_compat::format(path) != Some(56)
                    || !crate::xls_write::lossy_features(&wb).is_empty()
                {
                    diag.push(None, "", "原生转换未完成", e.to_string(), true);
                }
            }
        }
    }
    wb.load_incomplete = diag.has_fatal();
    Ok((wb, diag))
}

fn load_document_contents(
    path: &Path,
    ctrl: Option<std::sync::Arc<LoadControl>>,
) -> Result<(Workbook, LoadDiag)> {
    let (mut wb, diag) = load_document_contents_inner(path, ctrl)?;
    if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("xls")) {
        wb.package_revision.xls_columns = crate::xls_layout::ColumnOrigins::loaded(&wb);
    }
    Ok((wb, diag))
}

fn load_document_contents_inner(
    path: &Path,
    ctrl: Option<std::sync::Arc<LoadControl>>,
) -> Result<(Workbook, LoadDiag)> {
    if ctrl.as_ref().is_some_and(|c| c.is_cancelled()) {
        anyhow::bail!(LOAD_CANCELLED_ERR);
    }
    let office_enabled = crate::office_compat::enabled();
    let biff = biff8::is_container(path);
    if biff {
        if let Some(c) = ctrl.as_deref() {
            c.set_stage(LOAD_STAGE_READING);
        }
        if let Some(mut pf) = crate::office_compat::preflight_biff(path)? {
            if pf.is_password_encrypted {
                return Err(crate::crypto::OpenDenied::PasswordRequired.into());
            }
            let mut office_attempted = false;
            let mut office_error: Option<anyhow::Error> = None;

            // Pure Rust FIRST for BIFF8 `.xls` (format == 56): never spawn fragile Office COM
            // on open for .xls by default. The independent provider comparison
            // can explicitly request Office on a passive, inspected source.
            let is_biff8_xls = pf.format == 56 && pf.is_biff8;
            let hook_active = office::has_test_convert_hook(path);
            let compare_provider = cfg!(feature = "office-provider-comparison") && is_biff8_xls && office_enabled
                && !pf.has_vba && pf.biff8_relocatable
                && std::env::var("CELLAN_BIFF8_PROVIDER").as_deref() == Ok("office");
            if (office_enabled || hook_active) && pf.can_use_office_directly() && (!is_biff8_xls || compare_provider || hook_active) {
                crate::xls_read::validate_biff8_for_fallback(&pf.wb_stream)?;
                office_attempted = true;
                match office::load_preflighted(path, &pf, ctrl.clone()) {
                    Ok(result) => return Ok(result),
                    Err(e) if is_load_cancelled_err(&e) => return Err(e),
                    Err(e) => office_error = Some(e),
                }
            }

            // Fast Native Path (clean plain .xls) or fallback when Office is disabled/unavailable.
            let mut raw_arc = pf.raw_bytes.take().map(std::sync::Arc::new);
            let is_xls_ext = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("xls"));
            // A workbook that will most likely keep `biff8_source` never uses this copy. If the
            // native check later rejects it, the fallback below retains synchronously and still
            // verifies the digest against `pf.digest`.
            let likely_biff8_source = pf.inspect_raw.is_err()
                || pf.has_vba
                || (is_biff8_xls && (pf.has_wps_ext || pf.has_extra_streams || pf.needs_office));
            let mut bg_retain = if is_xls_ext && !pf.native_validation_properties && !office_enabled
                && !likely_biff8_source
            {
                raw_arc.as_ref().and_then(|ab| {
                    let ab_bg = std::sync::Arc::clone(ab);
                    let p_bg = path.to_path_buf();
                    std::thread::Builder::new()
                        .name("cellan-retain-xls".into())
                        .spawn(move || retain_package(&p_bg, ab_bg.as_slice()))
                        .ok()
                })
                .inspect(|_| {
                    #[cfg(test)]
                    XLS_BG_RETAIN_STARTS.with(|c| c.set(c.get() + 1));
                })
            } else {
                None
            };
            let (mut wb, mut diag, cells_complete, fast_formulas_complete) =
                load_biff_native_stream(path, &pf, ctrl.clone())?;

            if is_biff8_xls && pf.has_extra_streams
                && let Err(e) = biff8::objects::restore(
                    path, raw_arc.as_deref().map(Vec::as_slice), &pf.wb_stream, &mut wb,
                )
            {
                // An external writer may leave behind an obsolete private stream.
                // Keep the native grid readable without installing unverified pivot
                // rectangles or granting an overwrite receipt.
                diag.biff8_relocatable = false;
                diag.push(None, "CELLAN.BIFF8", "透视表或批注扩展校验失败",
                    format!("{e:#}。已保留工作表和传统批注，禁止覆盖原文件。"), true);
            }

            // Without a converter, a fully modeled validation workbook may still
            // have passive CFB properties. Retain its original container so that
            // native writes replace only Workbook, including on later Save As.
            if (!office_enabled || office_attempted || is_biff8_xls) && pf.native_validation_properties && cells_complete
                && !diag.has_fatal() && wb.protection.is_none() && wb.file_sharing.is_none()
                && wb.sheets.iter().all(|s| s.protection.is_none())
                && wb.names.is_empty() && wb.links.is_empty() && wb.sources.is_empty() && wb.external_pivots.is_empty()
                && crate::xls_write::lossy_features(&wb).is_empty()
            {
                let mut source = crate::office_compat::Source::lazy_simple_biff(pf.digest, path.to_path_buf());
                source.native_properties = Some(crate::office_compat::attachments::Original::capture_native_properties(
                    path, raw_arc.as_deref().map(Vec::as_slice), pf.digest,
                )?);
                anyhow::ensure!(binary::native::digest(path)? == pf.digest, "打开期间来源已变化，请重新打开");
                wb.office_source = Some(std::sync::Arc::new(source));
                return Ok((wb, diag));
            }

            // If Office is enabled and we haven't tried it yet:
            // - Clean native .xls skips Office COM completely and attaches a lazy simple_biff_source.
            // - Otherwise (unexpected fatal diag, lossy feature, or incomplete formula scan),
            //   run Office conversion now as a safety fallback.
            if office_enabled && !office_attempted && cells_complete {
                let clean_native = pf.is_clean_native_xls()
                    && !diag.has_fatal()
                    && !pf.has_file_sharing
                    && wb.file_sharing.is_none()
                    && wb.names.is_empty()
                    && wb.links.is_empty()
                    && wb.sources.is_empty()
                    && wb.external_pivots.is_empty()
                    && crate::xls_write::lossy_features(&wb).is_empty();
                if clean_native {
                    anyhow::ensure!(
                        binary::native::digest(path)? == pf.digest,
                        "打开期间来源已变化，请重新打开"
                    );
                    wb.office_source = Some(std::sync::Arc::new(
                        crate::office_compat::Source::lazy_simple_biff(
                            pf.digest,
                            path.to_path_buf(),
                        ),
                    ));
                    wb.load_incomplete = false;
                    return Ok((wb, diag));
                }
                if pf.inspect_stream.is_ok() && !is_biff8_xls {
                    match office::load(path, &wb, ctrl.clone()) {
                        Ok(result) => return Ok(result),
                        Err(e) if is_load_cancelled_err(&e) => return Err(e),
                        Err(e) => office_error = Some(e),
                    }
                }
            }

            if let Some(e) = office_error {
                if diag.has_fatal() {
                    if let Some(first) = diag.problems.first_mut() {
                        first.detail.push_str(&format!(" 本机转换未完成：{e}"));
                    }
                } else if pf.format != 56 || !crate::xls_write::lossy_features(&wb).is_empty() {
                    diag.push(None, "", "原生转换未完成", e.to_string(), true);
                }
            }
            let opaque = pf.inspect_raw.is_err();
            if let Err(e) = &pf.inspect_raw {
                diag.push(None, "Workbook", "原生部件未完整建模", e.to_string(), true);
            }
            anyhow::ensure!(
                binary::native::digest(path)? == pf.digest,
                "打开期间来源已变化，请重新打开"
            );
            wb.biff8_unmodeled_objects = collect_biff8_unmodeled_objects(&wb, &diag);
            if pf.has_saved_views {
                wb.biff8_unmodeled_objects.push("自定义视图".to_owned());
            }
            let needs_biff8_source = opaque
                || wb.has_vba
                || diag.has_fatal()
                || (is_biff8_xls
                    && (pf.has_wps_ext || pf.has_extra_streams || pf.needs_office));
            if !pf.uses_default_password && needs_biff8_source && biff8::known_diagnostics(&diag) {
                match biff8::check_source_bytes(raw_arc.as_deref().map(Vec::as_slice), &pf.wb_stream, path) {
                    Ok(()) => {
                        wb.biff8_source = Some(pf.digest);
                        wb.biff8_source_file_sharing = wb.file_sharing.clone();
                        for (ordinal, sheet) in wb.sheets.iter_mut().enumerate() {
                            sheet.biff8_origin = Some((pf.digest, ordinal));
                            sheet.biff8_source_rich = sheet.rich.clone();
                        }
                        diag.push(
                            None,
                            "Workbook",
                            "BIFF8 原包写回",
                            "已保留原文件。普通工作表中可修改单元格、添加工作表、创建常用布局的数据透视表和编辑批注。未保护工作表支持增删整行、整列。".into(),
                            false,
                        );
                        if is_preserved_biff_reference_warning(&wb, &diag)
                            && wb.sheets.iter().any(|s| s.has_formulas())
                        {
                            diag.open_formula_cache.offline_biff_inputs =
                                biff_reference_cache::covered_biff_reference_inputs(&mut wb, &pf.wb_stream);
                        }
                    }
                    Err(e) => {
                        diag.biff8_relocatable = false;
                        diag.push(None, "Workbook", "原格式写回受限", e.to_string(), true);
                    }
                }
            }
            if wb.biff8_source.is_none()
                && wb.office_source.is_none()
                && is_xls_ext
            {
                let mut source = if let Some(handle) = bg_retain.take() {
                    handle
                        .join()
                        .map_err(|_| anyhow::anyhow!("保留 XLS 工作簿基准副本线程异常退出"))??
                } else if let Some(ab) = raw_arc.take() {
                    retain_package(path, ab.as_slice())?
                } else {
                    retain_package(path, std::fs::File::open(path)?)?
                };
                anyhow::ensure!(source.wait_digest() == Some(pf.digest), "打开期间 XLS 原件已变化，请重新打开");
                source.ooxml_template = false;
                wb.package_revision.set(Some(source));
            } else if let Some(handle) = bg_retain.take() {
                let _ = handle.join();
            }
            wb.load_incomplete = diag.has_fatal();
            if let Some(digest) = wb.biff8_source
                && fast_formulas_complete
            {
                biff8::cache_baseline(digest, &wb, &diag, cells_complete);
            }
            return Ok((wb, diag));
        }
    }

    if !biff
        && path.extension().is_some_and(|e| e.eq_ignore_ascii_case("xls"))
        && let Some((wb, diag)) =
            crate::xls_pseudo::try_load_pseudo_xls_with_control(path, ctrl.clone())?
    {
        return Ok((wb, diag));
    }

    let source_digest = biff.then(|| binary::native::digest(path)).transpose()?;
    let (mut wb, mut diag) = load_rust(path, ctrl.clone())?;
    let inspection = biff.then(|| crate::office_compat::inspect(path));
    let opaque = inspection.as_ref().is_some_and(Result::is_err);
    if office_enabled && crate::office_compat::format(path).is_some_and(|f| f != 56) {
        match office::load(path,&wb,ctrl) {
            Ok(result) => return Ok(result),
            Err(e) if is_load_cancelled_err(&e) => return Err(e),
            Err(e) => {
                if diag.has_fatal() {
                    if let Some(first)=diag.problems.first_mut(){first.detail.push_str(&format!(" 本机转换未完成：{e}"));}
                } else if crate::office_compat::format(path)!=Some(56) || !crate::xls_write::lossy_features(&wb).is_empty() {
                    diag.push(None,"","原生转换未完成",e.to_string(),true);
                }
            }
        }
    }
    if let Some(Err(e)) = inspection {
        diag.push(None, "Workbook", "原生部件未完整建模", e.to_string(), true);
    }
    if biff {
        wb.biff8_unmodeled_objects = collect_biff8_unmodeled_objects(&wb, &diag);
    }
    if let Some(digest) = source_digest {
        anyhow::ensure!(binary::native::digest(path)? == digest, "打开期间来源已变化，请重新打开");
        if (opaque || wb.has_vba || diag.has_fatal()) && biff8::known_diagnostics(&diag) {
            match biff8::check_source(path) {
                Ok(()) => {
                    wb.biff8_source = Some(digest);
                    wb.biff8_source_file_sharing = wb.file_sharing.clone();
                    for (ordinal, sheet) in wb.sheets.iter_mut().enumerate() {
                        sheet.biff8_origin = Some((digest, ordinal));
                        sheet.biff8_source_rich = sheet.rich.clone();
                    }
                    diag.biff8_relocatable = cfb::open(path).ok().is_some_and(|mut cf| {
                        crate::biff8_cfb::check_relocatable_cfb(&mut cf, None, None, None).is_ok()
                    });
                    diag.push(None, "Workbook", "BIFF8 原包写回",
                        "已保留原文件。普通工作表中可原位修改数值、布尔值、错误值、任意长度文本、清空单元格，并支持未保护工作表的整行增删；其他复杂编辑请另存副本。".into(), false);
                }
                Err(e) => {
                    diag.biff8_relocatable = false;
                    diag.push(None, "Workbook", "原格式写回受限", e.to_string(), true);
                }
            }
        }
    }
    if let Some(expected) = source_digest
        && wb.biff8_source.is_none() && wb.office_source.is_none()
        && path.extension().is_some_and(|e| e.eq_ignore_ascii_case("xls"))
    {
        let mut source = retain_package(path, std::fs::File::open(path)?)?;
        anyhow::ensure!(source.wait_digest() == Some(expected), "打开期间 XLS 原件已变化，请重新打开");
        source.ooxml_template = false;
        wb.package_revision.set(Some(source));
    }
    wb.load_incomplete=diag.has_fatal();
    Ok((wb,diag))
}

fn load_rust(path:&Path,ctrl:Option<std::sync::Arc<LoadControl>>)->Result<(Workbook,LoadDiag)> {
    load_rust_inner(path, ctrl, None)
}

/// Read-only model load for verification/reopen checks whose workbook is compared and dropped.
/// Skips the open-time retained copy + SHA-256 of the package: the result never becomes an
/// editable document, so it needs no compare-and-replace digest or Save As template.
fn load_rust_unretained(path: &Path) -> Result<(Workbook, LoadDiag)> {
    load_rust_inner_opts(path, None, None, false)
}

fn load_rust_inner<'a>(
    path: &Path,
    ctrl: Option<std::sync::Arc<LoadControl>>,
    preopened: Option<(
        &'a std::sync::Arc<sheets::ArchiveBytes<'static>>,
        zip::ZipArchive<std::io::Cursor<&'a [u8]>>,
        Option<[u8; 32]>,
    )>,
) -> Result<(Workbook, LoadDiag)> {
    load_rust_inner_opts(path, ctrl, preopened, true)
}

fn load_rust_inner_opts<'a>(
    path: &Path,
    ctrl: Option<std::sync::Arc<LoadControl>>,
    preopened: Option<(
        &'a std::sync::Arc<sheets::ArchiveBytes<'static>>,
        zip::ZipArchive<std::io::Cursor<&'a [u8]>>,
        Option<[u8; 32]>,
    )>,
    retain: bool,
) -> Result<(Workbook, LoadDiag)> {
    set_load_kind(LOAD_KIND_UNKNOWN);
    if ctrl.as_ref().is_some_and(|c| c.is_cancelled()) {
        anyhow::bail!(LOAD_CANCELLED_ERR);
    }
    if injected(&INJECT_WORKER_PANIC, path) {
        panic!("注入：主加载线程 panic");
    }
    let mut diag = LoadDiag::default();
    let owned_archive_bytes: Option<std::sync::Arc<sheets::ArchiveBytes<'static>>>;
    let is_ooxml: bool;
    let is_cfb: bool;
    let biff_vba: bool;
    let (mut shared_zip, package_stamp): (
        Option<zip::ZipArchive<std::io::Cursor<&[u8]>>>,
        Option<[u8; 32]>,
    );
    let archive_bytes_ref: Option<&std::sync::Arc<sheets::ArchiveBytes<'static>>>;
    if let Some((ab, z, s)) = preopened {
        owned_archive_bytes = None;
        archive_bytes_ref = Some(ab);
        is_ooxml = true;
        is_cfb = false;
        biff_vba = false;
        shared_zip = Some(z);
        package_stamp = s;
    } else {
        if is_password_encrypted(path) {
            return Err(crate::crypto::OpenDenied::PasswordRequired.into());
        }
        // .xls：先让 calamine 读（它对真实 Excel 文件最稳），读不了再走内置 BIFF 读取器
        //（我们自己写出的容器就属于后一种）。
        owned_archive_bytes = sheets::ArchiveBytes::try_open_ooxml(path)?.map(std::sync::Arc::new);
        is_ooxml = owned_archive_bytes.is_some();
        is_cfb = !is_ooxml && crate::crypto::has_magic(path, &[0xD0, 0xCF, 0x11, 0xE0]);
        if is_cfb && crate::crypto::biff::uses_default_password(path) {
            let plain = crate::crypto::decrypt(path, crate::crypto::biff::DEFAULT_PASSWORD)?;
            let scratch = private_workbook_dir()?;
            let tmp = scratch
                .path()
                .join("default_plain")
                .with_extension(path.extension().unwrap_or_default());
            std::fs::write(&tmp, &plain)?;
            let (mut wb, diag) = load_rust_inner_opts(&tmp, ctrl, None, retain)?;
            wb.path = Some(path.to_path_buf());
            return Ok((wb, diag));
        }
        biff_vba = if is_cfb {
            crate::xls_read::has_vba_project(path).context("无法核验 .xls 宏工程目录")?
        } else {
            false
        };
        archive_bytes_ref = owned_archive_bytes.as_ref();
        (shared_zip, package_stamp) = match archive_bytes_ref {
            Some(ab) => {
                let (z, s) = sheets::open_bytes_stamped(ab.as_slice(), true)?;
                (Some(z), s)
            }
            None => (None, None),
        };
    }
    if let Some(zip) = &shared_zip
        && zip.index_for_name("xl/workbook.bin").is_some()
        && zip.index_for_name("xl/workbook.xml").is_none()
    {
        let has_vba = zip.index_for_name("xl/vbaProject.bin").is_some();
        drop(shared_zip);
        drop(owned_archive_bytes);
        return binary::load_xlsb(path, has_vba, ctrl.as_deref());
    }
    // Async retain directly from the shared read-only `ArchiveBytes` (zero Vec copy, zero
    // sync `join()` blocking before returning `Workbook`). On early error return, dropping
    // `pending_retain` cancels the background retain and unmaps the source immediately.
    let pending_retain = if retain
        && let Some(ab) = archive_bytes_ref
        && shared_zip
            .as_ref()
            .is_some_and(|zip| zip.index_for_name("xl/workbook.xml").is_some())
    {
        Some(retain_package_async_open(path, std::sync::Arc::clone(ab))?)
    } else {
        None
    };
    let (
        zip_has_vba,
        zip_has_xlinks,
        zip_has_drawing,
        zip_has_table,
        zip_has_chart,
        zip_has_comments,
        zip_has_styles,
        zip_has_theme,
        zip_has_custom_props,
        zip_has_sheet_rels,
    ) = if let Some(zip) = shared_zip.as_ref() {
        let (
            mut vba,
            mut xlinks,
            mut drawing,
            mut table,
            mut chart,
            mut comments,
            mut styles,
            mut theme,
            mut custom_props,
            mut sheet_rels,
        ) = (false, false, false, false, false, false, false, false, false, false);
        for name in zip.file_names().flatten() {
            if name == "xl/vbaProject.bin" {
                vba = true;
            } else if name.eq_ignore_ascii_case("xl/styles.xml") {
                styles = true;
            } else if name == "docProps/custom.xml" || name == "xl/sheetcore/sources.xml" {
                custom_props = true;
            } else if name.starts_with("xl/theme/")
                || name.to_ascii_lowercase().starts_with("xl/theme/")
                || name.to_ascii_lowercase().starts_with("theme/")
            {
                theme = true;
            } else if name.contains("worksheets/_rels/") {
                sheet_rels = true;
            } else if name.contains("externalLink") {
                xlinks = true;
            } else if name.contains("drawing") {
                drawing = true;
            } else if name.contains("tables/table") {
                table = true;
            } else if name.contains("charts/chart") || name.to_ascii_lowercase().contains("chart") {
                chart = true;
            } else if name.contains("comments") || name.contains("threadedComment") {
                comments = true;
            }
        }
        (
            vba,
            xlinks,
            drawing,
            table,
            chart,
            comments,
            styles,
            theme,
            custom_props,
            sheet_rels,
        )
    } else {
        (false, false, false, false, false, false, false, false, false, false)
    };
    let (may_have_charts, may_have_comments) = if let Some(zip) = shared_zip.as_mut() {
        let small_zip = zip.len() <= 30;
        let need_ct = zip_has_sheet_rels
            && !small_zip
            && (!(zip_has_chart || zip_has_drawing) || !zip_has_comments);
        let ct_bytes = if need_ct {
            zip.by_name("[Content_Types].xml").ok().and_then(|mut e| {
                crate::fixups::read_zip_entry_limited(&mut e, crate::fixups::MAX_META_PART_BYTES)
                    .ok()
            })
        } else {
            None
        };
        let ct_has = |needle: &[u8]| -> bool {
            ct_bytes.as_ref().is_none_or(|b| {
                b.windows(needle.len())
                    .any(|w| w.iter().zip(needle).all(|(&x, &y)| x.to_ascii_lowercase() == y))
            })
        };
        (
            zip_has_chart
                || zip_has_drawing
                || (zip_has_sheet_rels && (small_zip || ct_has(b"chart") || ct_has(b"drawing"))),
            zip_has_comments || (zip_has_sheet_rels && (small_zip || ct_has(b"comment"))),
        )
    } else {
        (false, false)
    };
    let sheets::WorkbookMetadata { xml: workbook_xml, targets, header } = shared_zip.as_mut()
        .map(sheets::workbook_metadata).transpose()
        .with_context(|| format!("无法打开 {} 的工作簿元数据和样式", path.display()))?
        .unwrap_or_default();
    // An arbitrary sheet and its table definition can both be non-standard
    // paths. ZIP index lookup only, not a worksheet XML scan.
    let zip_has_table = zip_has_table
        || (!zip_has_sheet_rels
            && shared_zip.as_ref().is_some_and(|zip| {
                targets.values().any(|part| {
                    zip.index_for_name(&crate::package_rels::part_for(part))
                        .is_some()
                })
            }));
    let sst_part = if let Some(h) = &header {
        h.sst_part.clone()
    } else if let Some(zip) = &mut shared_zip {
        let part = crate::package_rels::shared_strings_part(zip)?;
        // The compatibility reader assumes the conventional dictionary.
        anyhow::ensure!(&*part == crate::package_rels::SST_PART, "无法核对工作簿的共享字符串索引");
        part
    } else {
        crate::package_rels::SST_PART.into()
    };
    let mut reader = if header.is_none() {
        match open_workbook_auto(path) {
            Ok(reader) => Some(reader),
            Err(e) => {
                if !crate::crypto::has_magic(path, &[0xD0, 0xCF, 0x11, 0xE0]) {
                    return Err(e).with_context(|| format!("无法打开 {}", path.display()));
                }
                eprintln!("[load] calamine 打不开，改用内置 BIFF 读取器：{e}");
                set_load_kind(LOAD_KIND_BIFF_BUILTIN);
                if let Some(stream) = crate::cfb::read_workbook_stream_file(path) {
                    let mut wb = crate::xls_read::load_from_stream(path, &stream)?;
                    wb.has_vba = biff_vba;
                    apply_xls_meta_fallback(path, &stream, &mut wb);
                    binary::diagnose_biff(&stream, &mut diag);
                    wb.load_incomplete = diag.has_fatal();
                    return Ok((wb, diag));
                }
                let mut wb = crate::xls_read::load(path)?;
                if let Ok(bytes) = std::fs::read(path) {
                    if let Ok(cf) = crate::cfb::Compound::open(bytes) {
                        if let Some(stream) = cf.stream_by_path("Workbook").or_else(|| cf.stream_by_path("Book")) {
                            apply_xls_meta_fallback(path, &stream, &mut wb);
                            binary::diagnose_biff(&stream, &mut diag);
                            wb.load_incomplete = diag.has_fatal();
                        }
                    }
                }
                return Ok((wb, diag));
            }
        }
    } else {
        None
    };
    let names = match &header {
        Some(header) => header.names.clone(),
        None => reader.as_ref().unwrap().sheet_names(),
    };

    let (mut defined_names, mut hidden_names) =
        crate::patch::defined_names_with_hidden_xml(&workbook_xml);
    let multi_select_names = crate::excel_multiselect::markers(&workbook_xml);
    let manual_hidden = crate::patch::manual_hidden_intervals_from_names(&defined_names);
    defined_names.retain(|(name, _, _)| name != crate::patch::MANUAL_HIDDEN_NAME);
    hidden_names.retain(|(name, _)| !name.eq_ignore_ascii_case(crate::patch::MANUAL_HIDDEN_NAME));
    let has_source_names = defined_names.iter().any(|(n, _, _)| n.starts_with("_sc_src_"))
        || workbook_xml.contains("_sc_src_");
    let (calc_iterate, calc_max_iterations, calc_max_change) =
        crate::patch::calc_iteration_xml(&workbook_xml).unwrap_or((false, 100, 0.001));
    let loaded_sources = if is_ooxml
        && (zip_has_custom_props
            || has_source_names
            || shared_zip
                .as_mut()
                .is_some_and(crate::external::has_source_parts))
    {
        shared_zip
            .as_mut()
            .map(|zip| crate::external::read_sources_from_zip(zip, &defined_names))
            .unwrap_or_else(|| crate::external::read_sources(path))
    } else {
        Vec::new()
    };
    let mut wb = Workbook {
        cell_images: Default::default(),
        cell_image_catalog: Default::default(),
        retired_cell_images: Default::default(),
        cell_images_dirty: false,
        save_compaction: Default::default(),
        dropped_pic_anchors: Default::default(),
        load_incomplete: false,
        names: defined_names,
        hidden_names,
        // 数据源存在 `docProps/custom.xml` 或旧版 `_sc_src_*` 名称里，按需读出来重建
        sources: loaded_sources,
        links_removed: false,
        links: if is_ooxml && (zip_has_xlinks || workbook_xml.contains("externalReference")) {
            shared_zip
                .as_mut()
                .map(|zip| crate::xlinks::read_from_workbook(zip, &workbook_xml))
                .unwrap_or_else(|| crate::xlinks::read(path))
        } else {
            Vec::new()
        },
        names_dirty: false,
        pivot_shifts: Vec::new(),
        committed_shifts: Default::default(),
        pivot_cache_base: Default::default(),
        pivot_session: Default::default(),
        has_vba: zip_has_vba || biff_vba,
        compatibility_version: crate::patch::compatibility_version_xml(&workbook_xml),
        date_system: if crate::patch::date1904_xml(&workbook_xml) {
            crate::model::DateSystem::D1904
        } else {
            crate::model::DateSystem::D1900
        },
        pivot_calc_fields: Vec::new(),
        pivots: Vec::new(),
        external_pivots: Vec::new(),
        retired_external_pivots: Vec::new(),
        pivots_removed_parts: Vec::new(),
        calc_manual: crate::patch::calc_manual_xml(&workbook_xml),
        precision_as_displayed: crate::patch::precision_as_displayed_xml(&workbook_xml),
        // calcPr/@iterate / maxIterations / maxChange（缺省 = 关闭 / 100 / 0.001）
        calc_iterate,
        calc_max_iterations,
        calc_max_change,
        calc_pending: false,
        calc_pending_sheets: std::collections::BTreeSet::new(),
        runtime_cycle_cells: std::collections::HashSet::new(),
        runtime_cycle_cells_valid: false,
        recalc_cell_revs: Vec::new(),
        sheets: Vec::new(),
        path: Some(path.to_path_buf()),
        draft_title: None,
        base_package: None,
        decrypted: None,
        encryption: None,
        source_encryption: None,
        host_has_open_password: false,
        package_revision: Default::default(),
        xlsb_source: None,
        xlsb_baseline: None,
        biff8_source: None,
        biff8_row_ops: Vec::new(),
        biff8_unmodeled_objects: Vec::new(),
        biff8_source_file_sharing: None,
        document_signature_source: None,
        office_source:None,
        protection: crate::protection::parse_workbook_tag(&workbook_xml),
        file_sharing: crate::file_sharing::FileSharing::parse(&workbook_xml),
        protection_dirty: false,
        file_sharing_dirty: false,
        dirty: false,
        styles: crate::style::StyleTable::new(),
        chart_edits: Vec::new(),
        audit: crate::audit::WorkbookAudit::default(),
        active_sheet: None,
        active_sheet_dirty: false,
        coord_epoch: 0,
    };

    set_load_kind(if is_ooxml { LOAD_KIND_OOXML } else { LOAD_KIND_BIFF_CALAMINE });

    let prof_load = std::env::var("SC_LOAD_PROF").is_ok();
    let t_all_load = std::time::Instant::now();
    let drawing_cache = DrawingXmlCache::new();
    // 图片、表格对象和批注从独立部件读取，复用内存 mmap `shared_zip` 与工作表 XML 流式解析并行。
    let need_side = is_ooxml
        && (zip_has_drawing
            || zip_has_table
            || zip_has_comments
            || zip_has_sheet_rels
            || injected(&INJECT_SIDE_PANIC, path));
    let t_all = std::time::Instant::now();
    // 仅在未能走单遍 quick-xml 快速头解析（header.is_none()）时才回退多遍旧解析路径。
    // F24：回退路径同样优先单遍解析 `xl/styles.xml`（只解压一次、只解析一次），
    // 仅在样式表 XML 畸形无法通过严格流式解析时回退至容错旧解析并复用已解压文本。
    let (fallback_parsed, theme_book, ext_book, ooxml_styles, fallback_dxfs, fallback_dxf_ext) =
        if let Some(h) = header.as_ref() {
            (
                None,
                crate::style_theme::ThemeBook {
                    palette: h.parsed_styles.theme_palette.clone(),
                    ..Default::default()
                },
                crate::style_ext::StyleExt::default(),
                Vec::new(),
                Vec::new(),
                false,
            )
        } else if is_ooxml {
            let styles_xml = if zip_has_styles {
                shared_zip
                    .as_mut()
                    .and_then(|zip| read_zip_text(zip, "xl/styles.xml").ok())
                    .unwrap_or_default()
            } else {
                String::new()
            };
            let theme_xml = if zip_has_theme {
                shared_zip
                    .as_mut()
                    .and_then(|zip| sheets::read_theme_xml_from_zip(zip))
            } else {
                None
            };
            if let Ok(parsed) =
                sheets::ParsedStylesBook::parse_xml(&styles_xml, theme_xml.as_deref())
            {
                let theme_book = crate::style_theme::ThemeBook {
                    palette: parsed.theme_palette.clone(),
                    ..Default::default()
                };
                let dxfs = parsed.dxfs.clone();
                let dxf_ext = parsed.dxf_ext;
                (
                    Some(parsed),
                    theme_book,
                    crate::style_ext::StyleExt::default(),
                    Vec::new(),
                    dxfs,
                    dxf_ext,
                )
            } else {
                let theme_book = if zip_has_styles || zip_has_theme {
                    let reuse_styles = (!styles_xml.is_empty()).then_some(styles_xml.as_str());
                    shared_zip
                        .as_mut()
                        .map(|zip| {
                            crate::style_theme::load_from_zip_with_preloaded(
                                zip,
                                &[],
                                theme_xml.as_deref(),
                                reuse_styles,
                            )
                        })
                        .unwrap_or_else(|| crate::style_theme::load(path, &[]))
                } else {
                    Default::default()
                };
                let ext_book = if !styles_xml.is_empty() {
                    crate::style_ext::parse(&styles_xml)
                } else {
                    Default::default()
                };
                let ooxml_styles = if let Some(calamine::Sheets::Xlsx(xr)) = &mut reader {
                    names
                        .iter()
                        .find_map(|n| xr.worksheet_cells_reader(n).ok().map(|cr| cr.styles().to_vec()))
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
                let dxfs = crate::cf::parse_dxfs_with_theme(&styles_xml, &theme_book);
                let dxf_ext = crate::cf::dxfs_unsupported(&styles_xml);
                (None, theme_book, ext_book, ooxml_styles, dxfs, dxf_ext)
            }
        } else {
            (
                None,
                crate::style_theme::ThemeBook::default(),
                crate::style_ext::StyleExt::default(),
                Vec::new(),
                Vec::new(),
                false,
            )
        };
    if let Some(parsed) = &fallback_parsed {
        wb.styles.set_implicit_display_font(&parsed.resolve_xf(0).0);
    } else if let Some(xf) = ooxml_styles.first() {
        wb.styles.set_implicit_display_font(&convert_style(xf));
    }
    let mut style_ids = std::collections::HashMap::<u16, u16>::new();
    let page_names = crate::page::all_page_names(&workbook_xml);
    let states = crate::patch::sheet_visibility_xml(&workbook_xml);
    let workbook_active_tab = crate::patch::workbook_active_tab_xml(&workbook_xml);
    let declaration = cache_declaration(&workbook_xml);
    let mut recalc_on_load = declaration == CacheDeclaration::Recalculate;
    // The fallback reader does not expose per-formula calculation flags.
    diag.open_formula_cache.declared_current =
        header.is_some() && declaration == CacheDeclaration::Current;
    drop(workbook_xml);
    let mut clean_fast_meta_outer: std::collections::HashMap<
        String,
        (
            Option<std::sync::Arc<str>>,
            Option<std::sync::Arc<[std::sync::Arc<str>]>>,
            Option<std::sync::Arc<crate::store::CellStyles>>,
            bool,
        ),
    > = std::collections::HashMap::new();
    let mut canonical_style_xfs: Option<std::collections::HashMap<u16, u16>> = None;
    let mut layouts = std::collections::HashMap::new();
    let (sheet_res, side_res) = std::thread::scope(|s| {
        let side_handle = need_side.then(|| {
            let side_zip = shared_zip.as_ref().cloned();
            let targets_ref = &targets;
            let cache_ref = &drawing_cache;
            s.spawn(move || {
                if injected(&INJECT_SIDE_PANIC, path) {
                    panic!("注入：旁路扫描线程 panic");
                }
                if let Some(mut zip) = side_zip {
                    (
                        if zip_has_drawing || zip_has_sheet_rels {
                            crate::pic::load_from_zip(&mut zip, targets_ref, Some(cache_ref))
                        } else {
                            Default::default()
                        },
                        if zip_has_table || zip_has_sheet_rels {
                            crate::table::load_with_filter_xml_from_zip(&mut zip, targets_ref)
                        } else {
                            Default::default()
                        },
                        if zip_has_comments || zip_has_sheet_rels {
                            crate::notes::load_notes_from_zip(&mut zip, targets_ref).unwrap_or_default()
                        } else {
                            Default::default()
                        },
                    )
                } else {
                    (
                        if zip_has_drawing || zip_has_sheet_rels { crate::pic::load(path) } else { Default::default() },
                        if zip_has_table || zip_has_sheet_rels { crate::table::load_with_filter_xml(path) } else { Default::default() },
                        if zip_has_comments || zip_has_sheet_rels {
                            crate::notes::load_notes(path).unwrap_or_default()
                        } else {
                            Default::default()
                        },
                    )
                }
            })
        });
        let sheet_res: Result<()> = (|| {
            if let Some(header) = &header {
                let style_lookup = sheets::StyleLookup::new(
                    std::mem::replace(&mut wb.styles, crate::style::StyleTable::new()),
                    std::mem::take(&mut style_ids),
                    &header.parsed_styles,
                );
                let loaded_res = sheets::worksheets(
                    Some(&drawing_cache),
                    shared_zip.as_mut().unwrap(),
                    header,
                    &targets,
                    &style_lookup,
                    &header.parsed_styles.dxfs,
                    header.parsed_styles.dxf_ext,
                    zip_has_drawing || zip_has_sheet_rels,
                    ctrl.as_deref(),
                );
                if let Some(c) = ctrl.as_deref() {
                    c.set_stage(LOAD_STAGE_FINISHING);
                }
                let (styles_back, ids_back, canon_back) = style_lookup.into_inner();
                wb.styles = styles_back;
                style_ids = ids_back;
                canonical_style_xfs = Some(canon_back);
                let loaded = loaded_res?;
                for mut part in loaded {
                    recalc_on_load |= part.full_calc_on_load;
                    diag.take_sheet_diagnostics(wb.sheets.len(), &mut part);
                    clean_fast_meta_outer.insert(
                        part.sheet.name.clone(),
                        (
                            part.clean_shell.take(),
                            part.sst_arcs.take(),
                            Some(std::sync::Arc::new(std::mem::take(
                                &mut part.non_canonical_xfs,
                            ))),
                            part.long_numbers,
                        ),
                    );
                    if let Some(layout) = part.layout {
                        layouts.insert(part.sheet.name.clone(), layout);
                    }
                    if let Some((area, rows, cols, areas)) =
                        page_names.get(&(wb.sheets.len() as u32))
                    {
                        part.sheet.page.print_area = *area;
                        part.sheet.page.print_area_union.clone_from(areas);
                        part.sheet.page.title_rows = *rows;
                        part.sheet.page.title_cols = *cols;
                    }
                    part.sheet.loading = false;
                    part.sheet.edited = false;
                    wb.sheets.push(part.sheet);
                }
            } else if let Some(reader) = &mut reader {
                let mut intern_xf = |idx: u16, styles: &mut crate::style::StyleTable| {
                    *style_ids.entry(idx).or_insert_with(|| {
                        if let Some(parsed) = &fallback_parsed {
                            return parsed.intern_xf(styles, idx);
                        }
                        let mut cs = ooxml_styles.get(idx as usize).map(convert_style)
                            .unwrap_or_else(|| crate::style::CellStyle { size: 11.0, color: [0, 0, 0], ..Default::default() });
                        let xf = theme_book.xfs.get(idx as usize);
                        let resolved = theme_book.resolved.get(idx as usize);
                        crate::style_theme::apply_resolved(&mut cs, xf, resolved, &theme_book.palette);
                        cs.diagonal = ext_book.xf_border.get(idx as usize)
                            .and_then(|id| ext_book.diags.get(*id as usize)).cloned().flatten();
                        let id = styles.intern(cs);
                        if let Some(xf) = xf {
                            styles.set_theme(id, *xf);
                        }
                        crate::style_ext::attach(styles, &ext_book, id, idx);
                        id
                    })
                };
                for name in &names {
                    let t_sheet = std::time::Instant::now();
                    let mut sheet = Sheet::new_blank(name.clone());
                    sheet.source_part = targets.get(name).cloned();
                    sheet.loading = true;
                    if let calamine::Sheets::Xlsx(book) = reader {
                        if let Err(err) = load_xlsx_cells(book, &mut sheet, wb.date_system) {
                            diag.push(Some(name), sheet.source_part.as_deref().unwrap_or("xl/worksheets"),
                                "稀疏单元格数据和公式", format!("{err:#}"), true);
                        }
                    } else {
                        load_legacy_sheet(reader, &mut sheet, &mut wb.styles, wb.date_system, &mut diag);
                    }
                    if let (Some(zip), Some(part)) = (shared_zip.as_mut(), targets.get(name)) {
                        match read_zip_text(zip, part) {
                            Ok(xml) => {
                                let shell = crate::style_theme::visit_cell_styles(&xml, |r, c, xf| {
                                    let id = intern_xf(xf, &mut wb.styles);
                                    sheet.styles.insert(crate::CellRef::new(r, c), id);
                                });
                                match shell {
                                    Ok((shell, implicit_coordinates)) => {
                                        sheet.source_needs_dom_repair |= implicit_coordinates;
                                        layouts.insert(name.clone(), crate::merges::sheet_layout_with_theme(&shell, &fallback_dxfs, fallback_dxf_ext, &theme_book));
                                        sheet.page = crate::page::parse_page_setup(&shell);
                                        let loaded_draw = crate::textbox::load_from_sheet_with_theme_from_zip(
                                            zip,
                                            Some(&drawing_cache),
                                            part,
                                            &shell,
                                            &theme_book.palette,
                                        );
                                        sheet.textboxes = loaded_draw.textboxes;
                                        sheet.display_shapes = loaded_draw.display_shapes;
                                        sheet.foreign_anchors = loaded_draw.foreign_anchors;
                                        sheet.hyperlinks = crate::hyperlinks::load_sheet_from_zip(zip, part, &shell).into();
                                        if shell.contains("sparkline") {
                                            sheet.sparklines = crate::sparkline::parse_sheet(&shell);
                                            sheet.sparklines.sort_by_key(|s| (s.c, s.r));
                                        }
                                    }
                                    Err(e) => diag.push(Some(name), part, "单元格样式和版面", format!("{e:#}"), true),
                                }
                                if xml.contains("array") {
                                    sheet.arrays = crate::arr::scan_xml(&xml).into_iter().map(|a| (
                                        crate::model::CellRef::new(a.anchor.0, a.anchor.1), a.range,
                                    )).collect();
                                }
                                if xml.contains("inlineStr") && (xml.contains("<r>") || xml.contains("<r ")) {
                                    sheet.rich = crate::richtext::inline_cells(&xml).into();
                                }
                            }
                            Err(e) if e.downcast_ref::<std::io::Error>().is_some() => {
                                return Err(e).with_context(|| format!("工作表「{name}」的文件数据损坏或无法完整读取（{part}）"));
                            }
                            Err(e) => diag.push(Some(name), part, "工作表属性和样式", format!("{e:#}"), true),
                        }
                        if let Some((a, r, c, areas)) = page_names.get(&(wb.sheets.len() as u32)) {
                            sheet.page.print_area = *a;
                            sheet.page.print_area_union.clone_from(areas);
                            sheet.page.title_rows = *r;
                            sheet.page.title_cols = *c;
                        }
                    }
                    sheet.loading = false;
                    sheet.edited = false;
                    if prof_load {
                        eprintln!("[load] {:<16} {:>7} 格  {:.2}s", sheet.name, sheet.len(), t_sheet.elapsed().as_secs_f64());
                    }
                    wb.sheets.push(sheet);
                }
            }
            Ok(())
        })();
        let t_side = std::time::Instant::now();
        let side_res = side_handle.map(|h| h.join());
        if prof_load {
            eprintln!("[load] 旁路扫描等待 {:.2}s", t_side.elapsed().as_secs_f64());
        }
        (sheet_res, side_res)
    });
    sheet_res?;
    if prof_load {
        eprintln!("[load] 逐表读取合计 {:.2}s", t_all.elapsed().as_secs_f64());
    }

    let (pics, mut tables, side_notes) = match side_res {
        Some(Ok(v)) => v,
        Some(Err(_)) => {
            diag.push(None, "xl/worksheets（版面扫描）", "图片/表格",
                "旁路扫描线程异常退出，这些结构没有加载".into(), true);
            Default::default()
        }
        None => Default::default(),
    };

    if wb.sheets.is_empty() {
        wb.sheets.push(Sheet::new_blank("Sheet1"));
    }
    // 图片：drawing → pic → media
    {
        for sheet in wb.sheets.iter_mut() {
            if let Some(list) = pics.get(&sheet.name) {
                sheet.pictures = list.iter().map(|(pic, _)| pic.clone()).collect();
            }
        }
    }
    // 表格对象（ListObject）：独立的 tableN.xml 部件
    {
        for sheet in wb.sheets.iter_mut() {
            if let Some(list) = tables.remove(&sheet.name) {
                let dxfs = header.as_ref().map_or(&fallback_dxfs[..], |h| &h.parsed_styles.dxfs[..]);
                let layout = layouts.entry(sheet.name.clone()).or_default();
                let single = list.len() == 1;
                for (mut table, xml) in list {
                    table.filter = crate::table::parse_filter(&table, xml.as_deref(), dxfs);
                    // Older clients use the worksheet slot for a lone table. Keep that
                    // representation only when there is no worksheet filter to displace.
                    if single && layout.filter.is_none() {
                        layout.filter = table.filter.take().map(|f| *f);
                    } else if layout.filter.as_ref().is_some_and(|f| Some(f.range) == table.filter_range()) {
                        table.filter = None;
                    }
                    sheet.tables.push(table);
                }
            }
        }
    }
    if is_cfb {
        if let Some(xls_stream) = crate::cfb::read_workbook_stream_file(path) {
            crate::xls_read::validate_biff8_for_fallback(&xls_stream)?;
            binary::diagnose_biff(&xls_stream, &mut diag);
            apply_xls_meta_stream(&xls_stream, &mut wb);
            wb.calc_manual = crate::xls_read::read_calc_manual_stream(&xls_stream);
            wb.precision_as_displayed = crate::xls_read::precision_as_displayed(&xls_stream);
            crate::xls_read::apply_iteration_settings(&xls_stream, &mut wb);
            if crate::xls_read::read_date1904(&xls_stream) {
                wb.date_system = crate::model::DateSystem::D1904;
            }
        }
    }

    // 还原工作表布局和合并区域
    {
        let wb_sheets = &mut wb.sheets;
        let wb_styles = &mut wb.styles;
        let mut loaded_style_id = |idx: u16, styles: &mut crate::style::StyleTable| {
            *style_ids.entry(idx).or_insert_with(|| {
                if let Some(h) = &header {
                    h.parsed_styles.intern_xf(styles, idx)
                } else if let Some(parsed) = &fallback_parsed {
                    parsed.intern_xf(styles, idx)
                } else {
                    let mut cs = ooxml_styles.get(idx as usize).map(convert_style)
                        .unwrap_or_else(|| crate::style::CellStyle { size: 11.0, color: [0, 0, 0], ..Default::default() });
                    let xf = theme_book.xfs.get(idx as usize);
                    let resolved = theme_book.resolved.get(idx as usize);
                    crate::style_theme::apply_resolved(&mut cs, xf, resolved, &theme_book.palette);
                    cs.diagonal = ext_book.xf_border.get(idx as usize)
                        .and_then(|id| ext_book.diags.get(*id as usize)).cloned().flatten();
                    let id = styles.intern(cs);
                    if let Some(xf) = xf {
                        styles.set_theme(id, *xf);
                    }
                    crate::style_ext::attach(styles, &ext_book, id, idx);
                    id
                }
            })
        };
        let xf_zero = header
            .as_ref()
            .map(|h| h.parsed_styles.resolve_xf(0).0)
            .or_else(|| fallback_parsed.as_ref().map(|p| p.resolve_xf(0).0))
            .or_else(|| ooxml_styles.first().map(convert_style));
        let custom_zero = is_ooxml && xf_zero.as_ref().is_some_and(custom_value_default);
        for sheet in wb_sheets.iter_mut() {
            if custom_zero {
                sheet.apply_loaded_xf_zero(loaded_style_id(0, wb_styles), true);
            }
            if let Some(lay) = layouts.get(&sheet.name) {
                sheet.source_needs_dom_repair |= lay.invalid_column_bounds;
                // .xls 没有 XML 版面，合并区来自 apply_xls_meta，别被空值覆盖
                if !lay.merges.is_empty() || !is_cfb {
                    sheet.merges = lay.merges.clone();
                }
                if let Some(w) = lay.col_default {
                    sheet.cols.set_default(w);
                }
                // 整表默认行高（sheetFormatPr）：不读会让每行都差 1px，打印越往下越偏
                if let Some(h) = lay.row_default {
                    sheet.rows.set_default(h);
                }
                sheet.cols.set_many(lay.col_widths.iter().map(|(c, w)| (*c, *w)));
                sheet.rows.set_many(lay.row_heights.iter().map(|(r, h)| (*r, *h)));
                if !lay.auto_row_heights.is_empty() {
                    sheet.auto_row_heights = lay
                        .auto_row_heights
                        .iter()
                        .copied()
                        .filter(|r| sheet.rows.custom_size_at(*r).is_some())
                        .collect();
                }
                if !lay.hidden_cols.is_empty() {
                    sheet.hidden_cols = lay.hidden_cols.iter().copied().collect();
                }
                if !lay.hidden_rows.is_empty() {
                    sheet.hidden_rows_user = lay.hidden_rows.iter().copied().collect();
                }
                for (r, lv) in lay.row_levels.iter() {
                    sheet.row_levels.insert(*r, *lv);
                }
                for (r, c) in lay.ignored_errors.iter() {
                    sheet.ignored_errors.insert((*r, *c));
                }
                if lay.scenario_settings.has_source() || !lay.scenarios.is_empty() {
                    sheet.scenarios = lay.scenarios.clone();
                    sheet.scenario_settings = lay.scenario_settings.clone();
                }
                if let Some((below, right, symbols)) = lay.outline_pr {
                    sheet.outline_summary_below = below;
                    sheet.outline_summary_right = right;
                    sheet.outline_symbols = symbols;
                }
                for (c, lv) in lay.col_levels.iter() {
                    sheet.col_levels.insert(*c, *lv);
                }
                for &(pos, xf) in &lay.col_xfs {
                    if let Ok(xf) = u16::try_from(xf) {
                        let id = loaded_style_id(xf, wb_styles);
                        if id != 0 {
                            sheet.set_col_style_loaded(pos, id);
                        }
                    }
                }
                for &(pos, xf) in &lay.row_xfs {
                    if let Ok(xf) = u16::try_from(xf) {
                        let id = loaded_style_id(xf, wb_styles);
                        if id != 0 {
                            sheet.set_row_style_loaded(pos, id);
                        }
                    }
                }
                if is_ooxml
                    && !custom_zero
                    && (!sheet.row_styles.is_empty() || !sheet.col_styles.is_empty())
                {
                    sheet.apply_loaded_xf_zero(loaded_style_id(0, wb_styles), false);
                }
                sheets::finish_rich_sources(
                    sheet,
                    wb_styles,
                    header
                        .as_ref()
                        .map(|h| &h.parsed_styles)
                        .or(fallback_parsed.as_ref()),
                );
                sheet.tab_color = lay.tab_color;
                sheet.protection = lay.protection.clone();
                sheet.protected_ranges = lay.protected_ranges.clone();
                if let Some(z) = lay.zoom_scale {
                    sheet.zoom_scale = z;
                }
                if let Some(g) = lay.show_gridlines {
                    sheet.show_gridlines = g;
                }
                if let Some(h) = lay.show_headings {
                    sheet.show_headings = h;
                }
                if lay.active_cell.is_some() {
                    sheet.open_active_cell = lay.active_cell;
                }
                if lay.top_left_cell.is_some() {
                    sheet.open_top_left = lay.top_left_cell;
                }
                sheet.cf.blocks = lay.cf.clone();
                sheet.cf.dxfs = lay.dxfs.clone();
                sheet.cf.unknown_ext = lay.cf_ext;
                sheet.cf.dxf_unsupported = lay.dxf_ext;
                sheet.dv = lay.dv.clone();
                sheet.freeze = lay.freeze;
                // 布局同时包含工作表筛选或上面从表格部件补入的筛选。
                if lay.filter.is_some() {
                    sheet.filter = lay.filter.clone();
                }
            }
        }
    }
    for si in 0..wb.sheets.len() {
        if layouts.contains_key(&wb.sheets[si].name) {
            restore_hidden_rows_in_workbook(&mut wb, si, manual_hidden.as_ref());
        }
        if let Some(list) = pics.get(&wb.sheets[si].name) {
            crate::pic::restore_frames(&mut wb.sheets[si], list);
        }
        crate::pic::reconcile_sheet_pictures(&mut wb.sheets[si]);
    }

    if prof_load {
        eprintln!("[load] 总计 {:.2}s", t_all_load.elapsed().as_secs_f64());
    }

    // 批注：OOXML 由并发旁路线程读取；BIFF/ODS 在此读取
    if is_ooxml {
        if !side_notes.is_empty() {
            for sheet in wb.sheets.iter_mut() {
                if let Some(list) = side_notes.get(&sheet.name) {
                    for n in list.iter() {
                        sheet.notes.insert(crate::model::CellRef::new(n.r, n.c), n.clone());
                    }
                }
            }
        }
        if may_have_comments {
            let threads_res = if let Some(zip) = shared_zip.as_mut() {
                crate::notes::load_threaded_comments_from_zip(zip, &targets)
            } else {
                crate::notes::load_threaded_comments(path)
            };
            if let Ok(all_threads) = threads_res {
                for sheet in wb.sheets.iter_mut() {
                    if let Some(list) = all_threads.get(&sheet.name) {
                        for tc in list {
                            sheet
                                .threads
                                .insert(crate::model::CellRef::new(tc.r, tc.c), tc.clone());
                        }
                    }
                }
            }
        }
    } else if let Ok(all) = crate::notes::load_notes(path) {
        for sheet in wb.sheets.iter_mut() {
            if let Some(list) = all.get(&sheet.name) {
                for n in list.iter() {
                    sheet.notes.insert(crate::model::CellRef::new(n.r, n.c), n.clone());
                }
            }
        }
    }

    if is_ooxml {
        // Excel 写在 sharedStrings.xml 里的富文本：按整段文字回填
        if header.is_none()
            && let Some(xml) = shared_zip
                .as_mut()
                .and_then(|zip| read_zip_text(zip, &sst_part).ok())
                .or_else(|| {
                    crate::fixups::read_part_file(path, &sst_part)
                        .and_then(|b| patch_xml_text(&b, &sst_part).ok().map(|s| s.into_owned()))
                })
        {
            let table = if xml.contains("<r>") || xml.contains("<r ") { crate::richtext::sst_runs(&xml) } else { Vec::new() };
            if !table.is_empty() {
                let mut map: std::collections::HashMap<String, Vec<crate::richtext::RichRun>> =
                    std::collections::HashMap::new();
                for (text, runs) in table {
                    if runs.iter().any(|r| !r.is_plain()) {
                        map.entry(text).or_insert(runs);
                    }
                }
                if !map.is_empty() {
                    for sheet in wb.sheets.iter_mut() {
                        let hits: Vec<(u32, u32, Vec<crate::richtext::RichRun>)> = sheet
                            .iter()
                            .filter_map(|(cref, cell)| {
                                if let crate::model::Value::Text(t) = &cell.value {
                                    map.get(t.as_ref())
                                        .map(|r| (cref.row, cref.col, r.clone()))
                                } else {
                                    None
                                }
                            })
                            .collect();
                        for (r, c, runs) in hits {
                            sheet.rich.insert((r, c), runs);
                        }
                    }
                }
            }
        }
        // 工作表可见性（workbook.xml 的 state="hidden"）
        let delta_styles = match canonical_style_xfs {
            Some(canon) => delta::StyleMap::with_canonical(&style_ids, canon, &wb.styles),
            None => delta::StyleMap::new(&style_ids, &wb.styles),
        };
        for sheet in wb.sheets.iter_mut() {
            if let Some(&vis) = states.get(&sheet.name) {
                sheet.hidden = vis != crate::model::SheetVisibility::Visible;
                sheet.very_hidden = vis == crate::model::SheetVisibility::VeryHidden;
            }
            sheet.saved_cells = Some(sheet.cell_version().clone());
            if let (Some(zip), Some(part)) = (shared_zip.as_mut(), sheet.source_part.as_deref()) {
                sheet.source_cells = SourceCells::capture_for_save(zip, part, sheet, &sst_part, false, None);
                if let Some(source) = &mut sheet.source_cells {
                    source.set_style_map(delta_styles.clone());
                    if let Some((cs, sa, ncx, long)) = clean_fast_meta_outer.remove(&sheet.name) {
                        source.set_clean_fast_meta(cs, sa, ncx);
                        source.set_long_numbers(long);
                    } else {
                        // 兼容读取不看原文的位数，按有长数字处理。
                        source.set_long_numbers(true);
                    }
                }
            }
        }
        wb.active_sheet = workbook_active_tab
            .filter(|&idx| wb.sheets.get(idx).is_some_and(|s| !s.hidden))
            .or_else(|| {
                if workbook_active_tab.is_none() {
                    wb.sheets.iter().enumerate().find_map(|(idx, s)| {
                        (!s.hidden && layouts.get(&s.name).is_some_and(|l| l.tab_selected))
                            .then_some(idx)
                    })
                } else {
                    None
                }
            });
        // 图表与透视表/嵌入图片/审计均只读工作簿与内存 mmap ZIP，并发重叠以缩短打开延迟
        let (charts_res, defs, zip_extras) = std::thread::scope(|s| {
            let charts_handle = may_have_charts.then(|| {
                let charts_zip = shared_zip.as_ref().cloned();
                let targets_ref = &targets;
                let cache_ref = &drawing_cache;
                let sheets_ref = &wb.sheets;
                let styles_ref = &wb.styles;
                let theme_ref = &theme_book;
                let ds = wb.date_system;
                s.spawn(move || match charts_zip {
                    Some(mut zip) => crate::charts::load_charts_all_from_zip(
                        &mut zip,
                        targets_ref,
                        Some(cache_ref),
                        sheets_ref,
                        Some(styles_ref),
                        Some(theme_ref),
                        ds,
                    ),
                    None => crate::charts::load_charts_all_in(path, sheets_ref, Some(styles_ref), ds),
                })
            });
            let defs = pivot_definitions_with_zip(shared_zip.as_mut(), path);
            let zip_extras = shared_zip.as_mut().map(|zip| {
                let (pivots, external_pivots) =
                    crate::pivot_parse::load_all_from_zip_with_cache(zip, &wb, Some(&drawing_cache));
                let cell_images = crate::cell_images::read(zip);
                let audit = crate::audit::read_from_zip(zip);
                (pivots, external_pivots, cell_images, audit)
            });
            let charts_res = match charts_handle {
                Some(h) => match h.join() {
                    Ok(res) => res,
                    Err(_) => Err(anyhow::anyhow!("图表加载线程异常退出")),
                },
                None => Ok(Default::default()),
            };
            (charts_res, defs, zip_extras)
        });
        match charts_res {
            Ok(all) => {
                for (idx, sheet) in wb.sheets.iter_mut().enumerate() {
                    if let Some(list) = all.get(&(idx as u32)) {
                        sheet.charts = list.clone();
                    }
                }
            }
            Err(e) => diag.push(None, "xl/charts", "全部图表", format!("{e:#}"), true),
        }
        wb.pivot_cache_base = std::sync::Arc::new(crate::model::PivotCacheBase {
            definitions: defs,
            sheets: wb.sheets.iter().map(|s| (s.identity, s.name.clone())).collect(),
        });
        if let Some((pivots, external_pivots, cell_images_res, audit)) = zip_extras {
            wb.pivots = pivots;
            wb.external_pivots = external_pivots;
            match cell_images_res {
                Ok(assets) => {
                    wb.cell_image_catalog = assets.keys().cloned().collect();
                    wb.cell_images = assets;
                }
                Err(err) => diag.push(
                    None,
                    "xl/cellimages.xml",
                    "单元格嵌入图片",
                    format!("{err:#}"),
                    true,
                ),
            }
            wb.audit = audit;
            if let Some(log) = wb.audit.log.as_ref().cloned() {
                log.bind_workbook_sheets(&mut wb);
            }
        }
        if std::env::var("SC_LOAD_PROF").is_ok() {
            eprintln!("[load] 总计 {:.2}s", t_all_load.elapsed().as_secs_f64());
        }
    }
    #[cfg(test)]
    LAST_DRAWING_DECOMPRESS_COUNT.with(|c| c.set(drawing_cache.decompressed_count()));
    drop(drawing_cache);
    crate::excel_multiselect::restore(&mut wb, &multi_select_names);
    wb.load_incomplete = diag.has_fatal();
    crate::implicit_cells::mark_loaded(&mut wb, true);
    if let Some(retained) = pending_retain {
        wb.package_revision.set(Some(retained));
        wb.package_revision.sheet_origins = SheetOrigins::loaded(&wb);
    }
    mark_uncalculated_import(&mut wb, recalc_on_load);
    if let Some(stamp) = package_stamp {
        if header.is_some()
            && let (Some(zip), Some(ab)) = (shared_zip.as_ref(), archive_bytes_ref)
        {
            anyhow::ensure!(
                sheets::bytes_package_stamp(zip, ab.as_slice()) == stamp,
                "读取期间工作簿已被替换，请重新打开"
            );
            drop(shared_zip);
            drop(owned_archive_bytes);
        } else {
            drop(shared_zip);
            drop(owned_archive_bytes);
            anyhow::ensure!(
                sheets::package_stamp(path)? == stamp,
                "读取期间工作簿已被替换，请重新打开"
            );
        }
    } else {
        drop(shared_zip);
        drop(owned_archive_bytes);
    }
    Ok((wb, diag))
}

/// Excel stores a single hidden bit per row, shared by all ListObjects and
/// manual hiding. Our own marker also remembers manually hidden rows that
/// overlap filtered rows. Without it, subtract the union of all criteria.
fn restore_hidden_rows_in_workbook(
    wb: &mut Workbook,
    sheet_idx: usize,
    manual: Option<&std::collections::HashMap<String, Vec<(u32, u32)>>>,
) {
    use crate::layout::HiddenIndices;
    // Another program may have shown rows again and kept the marker it does not know. Only rows
    // that are hidden in the sheet itself still count as hidden by hand.
    let in_file = wb.sheets[sheet_idx].hidden_rows_user.intervals();
    let saved = manual
        .and_then(|m| m.get(&wb.sheets[sheet_idx].name))
        .map(|marked| subtract_intervals(in_file, &subtract_intervals(in_file, marked)))
        .unwrap_or_default();
    // Rows still hidden by a stale table filter look the same as Advanced Filter rows,
    // so only the saved marker may claim them.
    let saved_adv = manual.is_some_and(|m| {
        m.contains_key(&crate::patch::adv_filter_marker_key(&wb.sheets[sheet_idx].name))
    });
    let has_active = wb.sheets[sheet_idx].filters().any(|f| f.has_any_active());
    if has_active {
        let fast_plain = manual.is_some()
            && saved.is_empty()
            && !wb.sheets[sheet_idx].hidden_rows_user.is_empty()
            && wb.sheets[sheet_idx].tables.is_empty()
            && wb.sheets[sheet_idx].filter.is_some();
        if fast_plain {
            let sheet = &mut wb.sheets[sheet_idx];
            if let Some(f) = &sheet.filter {
                // The plain worksheet fast path can reuse the saved row mask.
                let (top, _, bottom, _) = f.range;
                sheet.hidden_rows = HiddenIndices::from_intervals(clip_intervals(
                    sheet.hidden_rows_user.intervals(),
                    top.saturating_add(1),
                    bottom,
                ));
            }
        } else {
            let mut filtered = wb.filtered_rows_for_sheet(sheet_idx);
            let sheet = &mut wb.sheets[sheet_idx];
            if manual.is_some() && !sheet.hidden_rows_user.is_empty() {
                // Preserve any extra in-place Advanced Filter rows outside manual hidden rows
                // when coexisting with active ListObject table filters.
                let residual = subtract_intervals(sheet.hidden_rows_user.intervals(), &saved);
                if !residual.is_empty() {
                    let mut ivs = filtered.intervals().to_vec();
                    ivs.extend(residual);
                    filtered = HiddenIndices::from_intervals(ivs);
                }
            }
            sheet.hidden_rows = filtered;
        }
        let sheet = &mut wb.sheets[sheet_idx];
        if manual.is_none() && !sheet.hidden_rows_user.is_empty() && !sheet.hidden_rows.is_empty() {
            sheet.hidden_rows_user = HiddenIndices::from_intervals(subtract_intervals(
                sheet.hidden_rows_user.intervals(),
                sheet.hidden_rows.intervals(),
            ));
        }
    } else if manual.is_some() && !wb.sheets[sheet_idx].hidden_rows_user.is_empty() {
        // In-place Advanced Filter hides rows without an active `<autoFilter>` node while
        // `MANUAL_HIDDEN_NAME` records the exact manual hidden set; keep residual XML-hidden
        // rows as filter-hidden so they are never wiped on reopen.
        let sheet = &mut wb.sheets[sheet_idx];
        let residual = subtract_intervals(sheet.hidden_rows_user.intervals(), &saved);
        if !residual.is_empty() {
            sheet.hidden_rows = HiddenIndices::from_intervals(residual);
        }
    }
    if manual.is_some() {
        wb.sheets[sheet_idx].hidden_rows_user = HiddenIndices::from_intervals(saved);
    }
    wb.sync_in_place_advanced_filter_flag(sheet_idx);
    let sheet = &mut wb.sheets[sheet_idx];
    if saved_adv && sheet.ordinary_filter().is_none() && !sheet.hidden_rows.is_empty() {
        sheet.in_place_advanced_filter = true;
    }
}

fn clip_intervals(a: &[(u32, u32)], lo: u32, hi: u32) -> Vec<(u32, u32)> {
    if lo > hi {
        return Vec::new();
    }
    let mut out = Vec::new();
    for &(s, e) in a {
        if e < lo {
            continue;
        }
        if s > hi {
            break;
        }
        out.push((s.max(lo), e.min(hi)));
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CacheDeclaration {
    Unknown,
    Current,
    Recalculate,
}

fn cache_declaration(workbook_xml: &str) -> CacheDeclaration {
    let Ok(doc) = roxmltree::Document::parse(workbook_xml) else {
        return CacheDeclaration::Unknown;
    };
    let root = doc.root_element();
    let mut properties = root.children().filter(|n| {
        n.is_element() && n.tag_name().name() == "calcPr"
            && n.tag_name().namespace() == root.tag_name().namespace()
    });
    let Some(calc) = properties.next() else { return CacheDeclaration::Unknown };
    let attr = |key| calc.unqualified_attr(key).map(str::trim);
    if properties.next().is_some()
        || ["fullCalcOnLoad", "forceFullCalc"].iter()
            .any(|key| !matches!(attr(*key), None | Some("false" | "0")))
        || !matches!(attr("calcCompleted"), None | Some("true" | "1"))
    {
        return CacheDeclaration::Recalculate;
    }
    match attr("calcId").map(str::parse::<u32>) {
        Some(Ok(0)) => CacheDeclaration::Recalculate,
        Some(Ok(_)) => CacheDeclaration::Current,
        None if attr("calcCompleted").is_some() => CacheDeclaration::Current,
        _ => CacheDeclaration::Unknown,
    }
}

fn mark_uncalculated_import(wb: &mut Workbook, full: bool) {
    if wb.calc_manual || !wb.sheets.iter().any(Sheet::has_formulas) {
        return;
    }
    if full
        || wb
            .sheets
            .iter()
            .any(|s| s.formula_cells().any(|(_, c)| c.value().as_ref().is_empty()))
    {
        // A dependent formula on another sheet may also carry an obsolete value.
        wb.calc_pending_sheets.extend(wb.sheets.iter().enumerate()
            .filter(|(_, s)| s.has_formulas()).map(|(si, _)| si));
        wb.calc_pending = true;
    }
}

fn subtract_intervals(a: &[(u32, u32)], b: &[(u32, u32)]) -> Vec<(u32, u32)> {
    if a.is_empty() || b.is_empty() {
        return a.to_vec();
    }
    let mut out = Vec::with_capacity(a.len());
    let mut j = 0usize;
    for &(mut s, e) in a {
        while j < b.len() && b[j].1 < s {
            j += 1;
        }
        let mut cur_ok = true;
        let mut k = j;
        while k < b.len() && b[k].0 <= e {
            let (bs, be) = b[k];
            if bs > s {
                out.push((s, bs - 1));
            }
            if be >= e {
                cur_ok = false;
                break;
            }
            s = be + 1;
            k += 1;
        }
        if cur_ok && s <= e {
            out.push((s, e));
        }
    }
    out
}

fn pivot_definitions(path: &Path) -> Vec<(String, Vec<u8>)> {
    pivot_definitions_with_zip::<std::fs::File>(None, path)
}

fn pivot_definitions_with_zip<R: std::io::Read + std::io::Seek>(
    shared_zip: Option<&mut zip::ZipArchive<R>>,
    path: &Path,
) -> Vec<(String, Vec<u8>)> {
    if let Some(zip) = shared_zip {
        let names: Vec<String> = zip
            .file_names()
            .flatten()
            .filter(|name| name.contains("pivotCacheDefinition") && name.ends_with(".xml"))
            .map(|n| n.into_owned())
            .collect();
        let mut out = Vec::with_capacity(names.len());
        for name in names {
            // F04：超过解压上限的缓存定义直接跳过（与 fixups::read_part_file 一致），不裸读
            if let Some(body) = crate::fixups::read_zip_part_limited(
                zip,
                &name,
                crate::fixups::MAX_SHEET_PART_BYTES,
            ) {
                out.push((name, body));
            }
        }
        return out;
    }
    crate::fixups::parts(path)
        .into_iter()
        .filter(|name| name.contains("pivotCacheDefinition") && name.ends_with(".xml"))
        .filter_map(|name| crate::fixups::read_part_file(path, &name).map(|body| (name, body)))
        .collect()
}

/// Sparse formula count across all sheets, visiting only pages flagged `may_have_formula`.
pub fn workbook_formula_count(wb: &Workbook) -> usize {
    wb.sheets.iter().map(|s| s.formula_cells().count()).sum()
}

/// Build a lightweight formula-only skeleton workbook using sparse `formula_cells()`
/// instead of scanning millions of data cells.
pub fn formula_skeleton(wb: &Workbook) -> Workbook {
    let mut sk = Workbook::new_blank();
    sk.cell_images = wb.cell_images.clone();
    sk.cell_image_catalog = wb.cell_image_catalog.clone();
    sk.calc_manual = wb.calc_manual;
    sk.precision_as_displayed = wb.precision_as_displayed;
    sk.calc_pending = wb.calc_pending;
    sk.calc_iterate = wb.calc_iterate;
    sk.load_incomplete = wb.load_incomplete;
    sk.sheets.clear();
    for sh in &wb.sheets {
        let mut s = Sheet::new(sh.name.clone());
        for (cref, view) in sh.formula_cells() {
            if let Some(fr) = view.formula_ref() {
                match fr {
                    crate::store::FormulaRef::Arc(f) => {
                        s.set(
                            cref.row,
                            cref.col,
                            crate::model::Cell {
                                value: view.value().into_owned(),
                                formula: Some(f.clone()),
                            },
                        );
                    }
                    crate::store::FormulaRef::Shared { .. } => {
                        s.set(cref.row, cref.col, view.to_cell());
                    }
                }
            }
        }
        s.spilled = sh.spilled.clone();
        s.spill_shapes = sh.spill_shapes.clone();
        s.declared_dynamic_formulas = sh.declared_dynamic_formulas.clone();
        s.arrays = sh.arrays.clone();
        s.tables = sh.tables.clone();
        sk.sheets.push(s);
    }
    sk.names = wb.names.clone();
    sk.links = wb
        .links
        .iter()
        .map(|l| crate::xlinks::ExternalBook {
            index: l.index,
            part: l.part.clone(),
            target: l.target.clone(),
            abs: l.abs.clone(),
            sheets: l.sheets.clone(),
            defined_names: l.defined_names.clone(),
            cache: crate::xlinks::ExternalCache::default(),
            refreshed: l.refreshed,
        })
        .collect();
    sk
}

#[derive(Clone, Debug, Default)]
struct Biff8LayoutSnapshot {
    rows: crate::layout::Axis,
    cols: crate::layout::Axis,
    auto_row_heights: crate::layout::HiddenIndices,
    hidden_rows: crate::layout::HiddenIndices,
    hidden_rows_user: crate::layout::HiddenIndices,
    hidden_cols: crate::layout::HiddenIndices,
    row_levels: crate::model::CellMetadata<u32, u8>,
    col_levels: crate::model::CellMetadata<u32, u8>,
}

impl Biff8LayoutSnapshot {
    fn capture(sh: &Sheet) -> Self {
        Self {
            rows: sh.rows.clone(),
            cols: sh.cols.clone(),
            auto_row_heights: sh.auto_row_heights.clone(),
            hidden_rows: sh.hidden_rows.clone(),
            hidden_rows_user: sh.hidden_rows_user.clone(),
            hidden_cols: sh.hidden_cols.clone(),
            row_levels: sh.row_levels.clone(),
            col_levels: sh.col_levels.clone(),
        }
    }

    fn matches(&self, sh: &Sheet) -> bool {
        self.rows == sh.rows
            && self.cols == sh.cols
            && self.auto_row_heights == sh.auto_row_heights
            && self.hidden_rows == sh.hidden_rows
            && self.hidden_rows_user == sh.hidden_rows_user
            && self.hidden_cols == sh.hidden_cols
            && self.row_levels == sh.row_levels
            && self.col_levels == sh.col_levels
    }
}

/// Exact per-subsystem committed state snapshots captured only for dirty subsystems on a BIFF8
/// save snapshot. During `SaveReceipt::apply_to`, a dirty flag is cleared ONLY if the live
/// workbook's current state for that subsystem still matches what was actually committed to disk.
#[derive(Clone, Debug, Default)]
struct Biff8SheetDirtySnapshot {
    name: String,
    styles: Option<crate::store::CellStyles>,
    styles_dirty: bool,
    row_styles: Option<crate::model::AxisStyles>,
    col_styles: Option<crate::model::AxisStyles>,
    style_edits: crate::model::CellJournal,
    merges: Option<crate::merges::Merges>,
    cf: Option<crate::cf::CfSheet>,
    dv: Option<Vec<crate::dv::DataValidation>>,
    notes: Option<crate::model::CellMetadata<crate::model::CellRef, crate::notes::Note>>,
    threads: Option<crate::model::CellMetadata<crate::model::CellRef, crate::notes::ThreadedComment>>,
    rich: Option<crate::model::CellMetadata<(u32, u32), Vec<crate::richtext::RichRun>>>,
    ignored_errors: Option<crate::model::CellSet<(u32, u32)>>,
    freeze: Option<Option<(u32, u32)>>,
    layout: Option<Biff8LayoutSnapshot>,
    outline_pr: Option<(bool, bool, bool)>,
    filter: Option<(
        Option<crate::sort_filter::Filter>,
        Vec<Option<Box<crate::sort_filter::Filter>>>,
    )>,
    page: Option<crate::page::PageSetup>,
    tables: Option<Vec<crate::table::Table>>,
    hyperlinks: Option<crate::model::CellMetadata<(u32, u32), crate::hyperlinks::Hyperlink>>,
    hidden: Option<(bool, bool)>,
    charts: Option<(crate::model::SharedList<crate::charts::Chart>, Vec<(String, String)>)>,
    sparklines: Option<Vec<crate::sparkline::Sparkline>>,
    foreign_anchors: Option<Vec<crate::textbox::ForeignAnchor>>,
    pictures: Option<Vec<crate::pic::Picture>>,
    textboxes: Option<Vec<crate::textbox::TextBox>>,
    protected_ranges: Option<Vec<crate::protection::ProtectedRange>>,
    scenarios: Option<(
        Vec<crate::scenarios::Scenario>,
        crate::scenarios::ScenarioSettings,
    )>,
}

impl Biff8SheetDirtySnapshot {
    fn capture(sh: &Sheet) -> Self {
        Self {
            name: sh.name.clone(),
            styles: (sh.styles_dirty || !sh.style_edits.is_empty()).then(|| sh.styles.clone()),
            styles_dirty: sh.styles_dirty,
            row_styles: sh.row_styles_dirty.then(|| sh.row_styles.clone()),
            col_styles: sh.col_styles_dirty.then(|| sh.col_styles.clone()),
            style_edits: sh.style_edits.clone(),
            merges: sh.merges_dirty.then(|| sh.merges.clone()),
            cf: sh.cf_dirty.then(|| sh.cf.clone()),
            dv: sh.dv_dirty.then(|| sh.dv.clone()),
            notes: sh.notes_dirty.then(|| sh.notes.clone()),
            threads: sh.threads_dirty.then(|| sh.threads.clone()),
            rich: sh.rich_dirty.then(|| sh.rich.clone()),
            ignored_errors: sh.ignored_errors_dirty.then(|| sh.ignored_errors.clone()),
            freeze: sh.freeze_dirty.then_some(sh.freeze),
            layout: sh.layout_dirty.then(|| Biff8LayoutSnapshot::capture(sh)),
            outline_pr: sh.outline_pr_dirty.then_some((
                sh.outline_summary_below,
                sh.outline_summary_right,
                sh.outline_symbols,
            )),
            filter: sh.filter_dirty.then(|| {
                (
                    sh.filter.clone(),
                    sh.tables.iter().map(|t| t.filter.clone()).collect(),
                )
            }),
            page: sh.page_dirty.then(|| sh.page.clone()),
            tables: sh.tables_dirty.then(|| sh.tables.clone()),
            hyperlinks: sh.hyperlinks_dirty.then(|| sh.hyperlinks.clone()),
            hidden: sh.hidden_dirty.then_some((sh.hidden, sh.very_hidden)),
            charts: sh
                .charts_dirty
                .then(|| (sh.charts.clone(), sh.deleted_charts.clone())),
            sparklines: sh.sparklines_dirty.then(|| sh.sparklines.clone()),
            foreign_anchors: sh
                .foreign_anchors_dirty
                .then(|| sh.foreign_anchors.clone()),
            pictures: sh.pictures_dirty.then(|| sh.pictures.clone()),
            textboxes: sh.textboxes_dirty.then(|| sh.textboxes.clone()),
            protected_ranges: sh
                .protected_ranges_dirty
                .then(|| sh.protected_ranges.clone()),
            scenarios: sh
                .scenarios_dirty
                .then(|| (sh.scenarios.clone(), sh.scenario_settings.clone())),
        }
    }
}

#[inline]
fn reconcile_biff8_dirty_flag(
    live_dirty: &mut bool,
    committed_matches: Option<bool>,
    any_post_snapshot_dirty: &mut bool,
) {
    match committed_matches {
        Some(true) => *live_dirty = false,
        Some(false) => {
            *live_dirty = true;
            *any_post_snapshot_dirty = true;
        }
        None => {
            if *live_dirty {
                *any_post_snapshot_dirty = true;
            }
        }
    }
}

/// Exact per-subsystem committed state snapshots captured only for dirty subsystems on an OOXML
/// save snapshot. During `SaveReceipt::adopt_document_disposing_old`, a dirty flag is cleared ONLY
/// if the live workbook's current state for that subsystem still matches what was committed to disk.
#[derive(Clone, Debug, Default)]
struct SavedComments {
    notes: Option<crate::model::CellMetadata<crate::model::CellRef, crate::notes::Note>>,
    threads: Option<crate::model::CellMetadata<crate::model::CellRef, crate::notes::ThreadedComment>>,
}

impl SavedComments {
    fn capture(sh: &Sheet) -> Self {
        Self {
            notes: sh.notes_dirty.then(|| sh.notes.clone()),
            threads: sh.threads_dirty.then(|| sh.threads.clone()),
        }
    }

    fn reconcile(&self, sheet: &mut Sheet) {
        if self.notes.as_ref().is_some_and(|s| *s == sheet.notes) {
            sheet.notes_dirty = false;
        }
        if self.threads.as_ref().is_some_and(|s| *s == sheet.threads) {
            sheet.threads_dirty = false;
        }
    }
}

#[derive(Clone, Debug, Default)]
struct OoxmlSheetDirtySnapshot {
    styles_dirty: bool,
    row_styles_dirty: bool,
    col_styles_dirty: bool,
    rich_dirty: bool,
    style_edits: crate::model::CellJournal,
    declared_dynamic_formulas: crate::model::CellSet<crate::model::CellRef>,
    merges: Option<crate::merges::Merges>,
    cf: Option<crate::cf::CfSheet>,
    dv: Option<Vec<crate::dv::DataValidation>>,
    comments: SavedComments,
    ignored_errors: Option<crate::model::CellSet<(u32, u32)>>,
    freeze: Option<Option<(u32, u32)>>,
    layout: Option<Biff8LayoutSnapshot>,
    filter: Option<(
        Option<crate::sort_filter::Filter>,
        Vec<Option<Box<crate::sort_filter::Filter>>>,
        crate::layout::HiddenIndices,
    )>,
    page: Option<crate::page::PageSetup>,
    tables: Option<Vec<crate::table::Table>>,
    hyperlinks: Option<crate::model::CellMetadata<(u32, u32), crate::hyperlinks::Hyperlink>>,
    hidden: Option<(bool, bool)>,
    sparklines: Option<Vec<crate::sparkline::Sparkline>>,
    foreign_anchors: Option<Vec<crate::textbox::ForeignAnchor>>,
    pictures: Option<Vec<crate::pic::Picture>>,
    textboxes: Option<Vec<crate::textbox::TextBox>>,
    protection: Option<Option<crate::protection::SheetProtection>>,
    protected_ranges: Option<Vec<crate::protection::ProtectedRange>>,
    scenarios: Option<(
        Vec<crate::scenarios::Scenario>,
        crate::scenarios::ScenarioSettings,
    )>,
    tab_color: Option<Option<[u8; 3]>>,
    outline_pr: Option<(bool, bool, bool)>,
    view: Option<(u16, bool, bool)>,
}

impl OoxmlSheetDirtySnapshot {
    fn capture(sh: &Sheet) -> Self {
        Self {
            styles_dirty: sh.styles_dirty,
            row_styles_dirty: sh.row_styles_dirty,
            col_styles_dirty: sh.col_styles_dirty,
            rich_dirty: sh.rich_dirty,
            style_edits: sh.style_edits.clone(),
            declared_dynamic_formulas: sh.declared_dynamic_formulas.clone(),
            merges: sh.merges_dirty.then(|| sh.merges.clone()),
            cf: sh.cf_dirty.then(|| sh.cf.clone()),
            dv: sh.dv_dirty.then(|| sh.dv.clone()),
            comments: SavedComments::capture(sh),
            ignored_errors: sh.ignored_errors_dirty.then(|| sh.ignored_errors.clone()),
            freeze: sh.freeze_dirty.then_some(sh.freeze),
            layout: sh.layout_dirty.then(|| Biff8LayoutSnapshot::capture(sh)),
            filter: sh.filter_dirty.then(|| {
                (
                    sh.filter.clone(),
                    sh.tables.iter().map(|t| t.filter.clone()).collect(),
                    sh.hidden_rows.clone(),
                )
            }),
            page: sh.page_dirty.then(|| sh.page.clone()),
            tables: sh.tables_dirty.then(|| sh.tables.clone()),
            hyperlinks: sh.hyperlinks_dirty.then(|| sh.hyperlinks.clone()),
            hidden: sh.hidden_dirty.then_some((sh.hidden, sh.very_hidden)),
            sparklines: sh.sparklines_dirty.then(|| sh.sparklines.clone()),
            foreign_anchors: sh
                .foreign_anchors_dirty
                .then(|| sh.foreign_anchors.clone()),
            pictures: sh.pictures_dirty.then(|| sh.pictures.clone()),
            textboxes: sh.textboxes_dirty.then(|| sh.textboxes.clone()),
            protection: sh.protect_dirty.then(|| sh.protection.clone()),
            protected_ranges: sh
                .protected_ranges_dirty
                .then(|| sh.protected_ranges.clone()),
            scenarios: sh
                .scenarios_dirty
                .then(|| (sh.scenarios.clone(), sh.scenario_settings.clone())),
            tab_color: sh.tab_color_dirty.then_some(sh.tab_color),
            outline_pr: sh.outline_pr_dirty.then_some((
                sh.outline_summary_below,
                sh.outline_summary_right,
                sh.outline_symbols,
            )),
            view: sh
                .view_dirty
                .then_some((sh.zoom_scale, sh.show_gridlines, sh.show_headings)),
        }
    }
}

#[inline]
fn style_table_id_unchanged(
    saved: &crate::style::StyleTable,
    live: &crate::style::StyleTable,
    unchanged_prefix: usize,
    id: u16,
) -> bool {
    let idx = usize::from(id);
    if idx < unchanged_prefix {
        return true;
    }
    idx < saved.len()
        && idx < live.len()
        && saved.get(id) == live.get(id)
        && saved.theme_of(id) == live.theme_of(id)
        && saved.pattern_of(id) == live.pattern_of(id)
        && saved.diag_of(id) == live.diag_of(id)
        && saved.quote_of(id) == live.quote_of(id)
}

/// Metadata produced by one successfully replaced OOXML package. It can be
/// applied to a newer live document without resetting edits made during save.
#[derive(Debug, Default)]
pub struct SaveReceipt {
    /// True when sheet cell changes were applied by the verified source-package delta writer.
    pub used_cell_delta: bool,
    sheets: std::collections::HashMap<u64, SavedSheet>,
    sheet_origins: std::sync::Arc<SheetOrigins>,
    xls_columns: Option<std::sync::Arc<crate::xls_layout::ColumnOrigins>>,
    ooxml_committed_style_table: Option<crate::style::StyleTable>,
    ooxml_committed_names: Option<(
        Vec<(String, Option<usize>, String)>,
        std::collections::BTreeSet<(String, Option<usize>)>,
    )>,
    ooxml_committed_protection: Option<(
        Option<crate::protection::WorkbookProtection>,
        Option<crate::file_sharing::FileSharing>,
    )>,
    ooxml_committed_file_sharing: Option<Option<crate::file_sharing::FileSharing>>,
    ooxml_committed_active_sheet: Option<Option<usize>>,
    ooxml_committed_pivots: Vec<SavedPivot>,
    ooxml_committed_removed_pivots: Vec<String>,
    source_encryption: Option<crate::crypto::EncryptionSettings>,
    package_revision: Option<crate::model::PackageSource>,
    xlsb_source: Option<[u8;32]>,
    xlsb_baseline: Option<std::sync::Arc<crate::model::XlsbBaseline>>,
    biff8_source: Option<[u8;32]>,
    /// Paths of external links rewritten because the file moved to another folder.
    biff8_link_moves: Vec<biff8::links::LinkMove>,
    biff8_unmodeled_objects: Vec<String>,
    biff8_source_file_sharing: Option<crate::file_sharing::FileSharing>,
    biff8_committed_row_ops: Vec<crate::model::BiffRowOp>,
    biff8_committed_pivot_shifts: Vec<(String, u8, u32, u32, bool)>,
    ooxml_committed_shifts: crate::model::CommittedShifts,
    biff8_committed_pivots: Vec<crate::pivot_sync::PortablePivotModel>,
    biff8_committed_names: Option<(
        Vec<(String, Option<usize>, String)>,
        std::collections::BTreeSet<(String, Option<usize>)>,
    )>,
    biff8_committed_active_sheet: Option<Option<usize>>,
    biff8_committed_sheet_dirty: Vec<(u64, Biff8SheetDirtySnapshot)>,
    document_signature_source: Option<[u8;32]>,
    office_source: Option<std::sync::Arc<crate::office_compat::Source>>,
    committed_charts: std::collections::HashMap<u64, (Vec<SavedChart>, Vec<(String, String)>)>,
    /// 本次落盘的防篡改审计日志快照（后台保存完成后回写至活动工作簿）
    pub committed_audit: Option<std::sync::Arc<crate::audit::AuditLog>>,
    /// 本次落盘的目标格式不支持或主动剥离了审计日志（如另存为旧版 `.xls`），回写时须清空内存审计态
    pub cleared_audit: bool,
    ooxml_committed_compaction: crate::workbook_slim::SaveCompactionFlags,
    committed_gallery: Option<SavedGallery>,
}

/// The WPS gallery has its own identity, independent of native rich-value slots.
/// Shared buffers stay alive through the save; a new allocation is a new edit.
/// This avoids hashing or rereading media on the UI thread.
#[derive(Debug)]
struct SavedGallery {
    rebuilt: bool,
    assets: crate::cell_images::Assets,
    catalog: std::collections::BTreeSet<String>,
    retired: std::collections::BTreeSet<String>,
}

impl SavedGallery {
    fn capture(wb: &Workbook) -> Option<Self> {
        (wb.cell_images_dirty || !wb.retired_cell_images.is_empty()).then(|| Self {
            rebuilt: wb.cell_images_dirty,
            assets: wb.cell_images.clone(),
            catalog: wb.cell_image_catalog.clone(),
            retired: wb.retired_cell_images.clone(),
        })
    }

    fn matches_assets(&self, wb: &Workbook) -> bool {
        self.catalog == wb.cell_image_catalog
            && self.assets.len() == wb.cell_images.len()
            && self
                .assets
                .iter()
                .zip(&wb.cell_images)
                .all(|((key, a), (id, b))| {
                    key == id
                        && a.ext == b.ext
                        && a.alt == b.alt
                        && a.width == b.width
                        && a.height == b.height
                        && std::sync::Arc::ptr_eq(&a.data, &b.data)
                })
    }

    fn acknowledge(&self, wb: &mut Workbook) {
        // The package has already removed these exact IDs. A later retirement
        // is a separate operation, even when the two sets overlap. A restored
        // ID or a replacement image still needs to be written to that package.
        let mut unchanged = self.matches_assets(wb);
        if self.retired == wb.retired_cell_images {
            wb.retired_cell_images.clear();
        } else {
            for id in &self.retired {
                if !wb.retired_cell_images.remove(id) {
                    unchanged = false;
                }
            }
        }
        if unchanged {
            if self.rebuilt {
                wb.cell_images_dirty = false;
            }
        } else {
            wb.cell_images_dirty |= self.rebuilt;
            wb.dirty = true;
        }
    }
}

#[derive(Debug)]
struct SavedSheet {
    part: String,
    source_needs_dom_repair: bool,
    cells: crate::store::CellVersion,
    source_cells: Option<SourceCells>,
    cleared: crate::model::CellJournal,
    dirty: OoxmlSheetDirtySnapshot,
}

#[derive(Debug, Clone)]
struct SavedPivot {
    id: u64,
    table_part: String,
    cache_part: String,
    content_sig: u64,
}

#[derive(Debug)]
struct SavedChart {
    uid: u64,
    part: String,
    drawing: String,
    anchor: (u32, u32, u32, u32),
    placement: crate::charts::ChartPlacement,
    lock_aspect: bool,
    rotation: i32,
    picture_depth: usize,
    ref_fixes: Vec<(String, String)>,
    created: Option<(crate::charts::Chart, String, String)>,
    saved_content: Option<crate::charts::Chart>,
}

/// Return the original saved index for each current chart. Resolve all
/// established owners before any legacy zero-UID positional match. In
/// particular a newly inserted copy at index 0 cannot claim the saved
/// part of the chart now at index 1. Both receipts use the same mapping.
fn chart_save_owners(saved: &[SavedChart], live: &[crate::charts::Chart]) -> Vec<Option<usize>> {
    use std::collections::HashMap;
    let mut by_part = HashMap::new();
    let mut by_uid = HashMap::new();
    let mut created_parts = HashMap::new();
    for (i, old) in saved.iter().enumerate() {
        if !old.part.is_empty() {
            by_part.insert(old.part.as_str(), i);
        } else if let Some((_, part, _)) = &old.created {
            if old.uid != 0 {
                by_uid.insert(old.uid, i);
            }
            if !part.is_empty() {
                created_parts.insert(part.as_str(), i);
            }
        }
    }
    let mut reserved = vec![false; saved.len()];
    let mut owners = vec![None; live.len()];
    for (i, chart) in live.iter().enumerate() {
        // This runs both before and after adopt_document. The latter sees
        // the persisted part already bound to the matching UID.
        let stable = by_uid.get(&chart.uid.raw()).copied().filter(|&j| {
            !reserved[j]
                && (chart.part.is_empty()
                    || saved[j]
                        .created
                        .as_ref()
                        .is_some_and(|(_, part, _)| *part == chart.part))
        });
        let matched = stable.or_else(|| by_part.remove(chart.part.as_str()));
        if let Some(j) = matched {
            reserved[j] = true;
            owners[i] = Some(j);
        }
    }
    for (i, chart) in live.iter().enumerate() {
        if owners[i].is_none()
            && let Some(&j) = created_parts.get(chart.part.as_str())
            && !reserved[j]
            && (saved[j].uid == 0 || chart.uid.raw() == 0)
        {
            owners[i] = Some(j);
            reserved[j] = true;
        }
    }
    for (i, (old, chart)) in saved.iter().zip(live).enumerate() {
        if owners[i].is_none()
            && !reserved[i]
            && old.part.is_empty()
            && chart.part.is_empty()
            && (old.uid == 0 || chart.uid.raw() == 0)
        {
            owners[i] = Some(i);
        }
    }
    owners
}

fn chart_content_matches(live: &crate::charts::Chart, saved: &crate::charts::Chart) -> bool {
    live.same_saved_content(saved)
}

struct RestoreFile(Option<std::path::PathBuf>);
impl Drop for RestoreFile {
    fn drop(&mut self) {
        if let Some(path) = &self.0 { let _ = std::fs::remove_file(path); }
    }
}

/// Previous `SourceCells` and `BasePackage` baselines displaced by adopting a newer `SaveReceipt`.
/// Callers may move this onto a background disposal worker to avoid dropping large `Store` /
/// `StyleMap` snapshots or blocking on `BasePackage::drop` (`wait_ready` + temp cleanup) on the UI thread.
pub struct RetiredSaveBaselines {
    sources: Vec<SourceCells>,
    package_template: Option<crate::model::PackageSource>,
    package_current: Option<crate::model::PackageSource>,
    base_package: Option<std::sync::Arc<crate::model::BasePackage>>,
    xlsb_baseline: Option<std::sync::Arc<crate::model::XlsbBaseline>>,
}

impl RetiredSaveBaselines {
    pub fn is_empty(&self) -> bool {
        self.sources.is_empty()
            && self.package_template.is_none()
            && self.package_current.is_none()
            && self.base_package.is_none()
            && self.xlsb_baseline.is_none()
    }
}

impl SaveReceipt {
    pub(crate) fn set_source_encryption(&mut self, settings: Option<crate::crypto::EncryptionSettings>) {
        self.source_encryption = settings;
    }

    pub(crate) fn clear_biff8_source(&mut self) {
        self.biff8_source = None;
        self.biff8_source_file_sharing = None;
        self.biff8_unmodeled_objects.clear();
    }

    pub(crate) fn set_document_signature_source(&mut self, digest: [u8;32]) {
        self.package_revision = None;
        self.document_signature_source = Some(digest);
        if self.xlsb_source.is_some() {
            self.xlsb_source = Some(digest);
            self.xlsb_baseline = None;
        }
        if self.biff8_source.is_some() { self.biff8_source = Some(digest); }
        if let Some(source) = self.office_source.as_mut() {
            std::sync::Arc::make_mut(source).original_digest = digest;
        }
    }

    pub fn biff8_source(&self) -> Option<[u8; 32]> {
        self.biff8_source
    }

    pub fn biff8_committed_row_ops(&self) -> &[crate::model::BiffRowOp] {
        &self.biff8_committed_row_ops
    }

    pub fn apply_to(&self, wb: &mut Workbook) {
        let _ = self.apply_to_disposing_old(wb);
    }

    fn apply_to_disposing_old(
        &self,
        wb: &mut Workbook,
    ) -> (
        Option<crate::model::PackageSource>,
        Option<crate::model::PackageSource>,
        Option<std::sync::Arc<crate::model::XlsbBaseline>>,
    ) {
        wb.source_encryption.clone_from(&self.source_encryption);
        let sheet_origins = self.sheet_origins.adopting(wb, &self.sheets);
        let (package_template, package_current) = wb.package_revision.replace(self.package_revision.clone());
        wb.package_revision.sheet_origins = sheet_origins;
        wb.package_revision.xls_columns.clone_from(&self.xls_columns);
        wb.committed_shifts.clone_from(&self.ooxml_committed_shifts);
        wb.xlsb_source = self.xlsb_source;
        let displaced_xlsb_baseline =
            std::mem::replace(&mut wb.xlsb_baseline, self.xlsb_baseline.clone());
        wb.biff8_source = self.biff8_source;
        if self.biff8_source.is_some() {
            wb.biff8_unmodeled_objects.clone_from(&self.biff8_unmodeled_objects);
            wb.biff8_source_file_sharing
                .clone_from(&self.biff8_source_file_sharing);
        } else {
            wb.biff8_unmodeled_objects.clear();
            wb.biff8_source_file_sharing = None;
        }
        if let Some(digest) = self.biff8_source {
            // The acknowledged tab order belongs to the captured generation,
            // even if the user moved or renamed sheets while saving.
            let mut tabs_changed = self.biff8_committed_sheet_dirty.len() != wb.sheets.len();
            for (ordinal, (id, snapshot)) in self.biff8_committed_sheet_dirty.iter().enumerate() {
                if let Some((current, sh)) = wb.sheets.iter_mut().enumerate().find(|(_, sh)| sh.identity == *id) {
                    sh.biff8_origin = Some((digest, ordinal));
                    if self.biff8_committed_pivots.is_empty() { sh.biff8_imports = None; }
                    tabs_changed |= ordinal != current || sh.name != snapshot.name;
                } else {
                    tabs_changed = true;
                }
            }
            // The live journals follow tab moves and renames. Match the
            // captured generation by identity before draining its prefix.
            let mut rows = self.biff8_committed_row_ops.clone();
            let mut shifts = self.biff8_committed_pivot_shifts.clone();
            if tabs_changed {
                rows.retain_mut(|op| {
                    let i = op.sheet_index_mut();
                    let Some((id, _)) = self.biff8_committed_sheet_dirty.get(*i) else { return true; };
                    let Some(current) = wb.sheets.iter().position(|sh| sh.identity == *id) else { return false; };
                    *i = current;
                    true
                });
                shifts.retain_mut(|(name, ..)| {
                    let Some((id, _)) = self.biff8_committed_sheet_dirty.iter()
                        .find(|(_, snap)| snap.name == *name) else { return true; };
                    let Some(sh) = wb.sheets.iter().find(|sh| sh.identity == *id) else { return false; };
                    name.clone_from(&sh.name);
                    true
                });
            }
            let row_ops_prefix_matched = crate::model::rebase_biff8_row_ops(&mut wb.biff8_row_ops, &rows);
            let pivot_prefix_matched = crate::model::rebase_pivot_shifts(&mut wb.pivot_shifts, &shifts);

            if row_ops_prefix_matched
                && pivot_prefix_matched
                && wb.biff8_row_ops.is_empty()
                && wb.pivot_shifts.is_empty()
            {
                let biff8_sharing_same = crate::file_sharing::FileSharing::same_option_policy(
                    &wb.file_sharing,
                    &self.biff8_source_file_sharing,
                );
                if biff8_sharing_same {
                    wb.file_sharing_dirty = false;
                }
                let mut any_post_snapshot_dirty = wb.protection_dirty
                    || (wb.file_sharing_dirty && !biff8_sharing_same)
                    || tabs_changed
                    || !wb.pivots.iter()
                        .map(|p| crate::pivot_sync::PortablePivotModel::from_model(p, wb))
                        .eq(self.biff8_committed_pivots.iter().cloned());
                reconcile_biff8_dirty_flag(
                    &mut wb.names_dirty,
                    self.biff8_committed_names
                        .as_ref()
                        .map(|(names, hidden)| wb.names == *names && wb.hidden_names == *hidden),
                    &mut any_post_snapshot_dirty,
                );
                reconcile_biff8_dirty_flag(
                    &mut wb.active_sheet_dirty,
                    self.biff8_committed_active_sheet
                        .map(|saved| wb.active_sheet == saved),
                    &mut any_post_snapshot_dirty,
                );
                for (ordinal, (identity, committed)) in self.biff8_committed_sheet_dirty.iter().enumerate() {
                    let Some(sh) = wb.sheets.iter_mut().find(|s| s.identity == *identity) else {
                        any_post_snapshot_dirty = true;
                        continue;
                    };
                    let styles_same = committed
                        .styles
                        .as_ref()
                        .map(|saved| sh.styles == *saved);
                    reconcile_biff8_dirty_flag(
                        &mut sh.styles_dirty,
                        committed.styles_dirty.then(|| styles_same.unwrap_or(false)),
                        &mut any_post_snapshot_dirty,
                    );
                    reconcile_biff8_dirty_flag(
                        &mut sh.row_styles_dirty,
                        committed.row_styles.as_ref().map(|s| sh.row_styles == *s),
                        &mut any_post_snapshot_dirty,
                    );
                    reconcile_biff8_dirty_flag(
                        &mut sh.col_styles_dirty,
                        committed.col_styles.as_ref().map(|s| sh.col_styles == *s),
                        &mut any_post_snapshot_dirty,
                    );
                    if !committed.style_edits.is_empty() {
                        if styles_same == Some(true) {
                            sh.style_edits.subtract(&committed.style_edits);
                        } else if let Some(saved_styles) = committed.styles.as_ref() {
                            let mut keep_concurrent: Vec<crate::model::CellRef> = Vec::new();
                            for key in sh
                                .styles
                                .changed_keys(saved_styles)
                                .chain(saved_styles.changed_keys(&sh.styles))
                            {
                                if sh.style_edits.contains(&key)
                                    && committed.style_edits.contains(&key)
                                {
                                    keep_concurrent.push(key);
                                }
                            }
                            sh.style_edits.subtract(&committed.style_edits);
                            for key in keep_concurrent {
                                sh.style_edits.insert(key);
                            }
                        }
                    }
                    if !sh.style_edits.is_empty() {
                        any_post_snapshot_dirty = true;
                    }
                    reconcile_biff8_dirty_flag(
                        &mut sh.merges_dirty,
                        committed.merges.as_ref().map(|s| {
                            s.revision() == sh.merges.revision()
                                || s.as_slice() == sh.merges.as_slice()
                        }),
                        &mut any_post_snapshot_dirty,
                    );
                    reconcile_biff8_dirty_flag(
                        &mut sh.cf_dirty,
                        committed.cf.as_ref().map(|s| sh.cf == *s),
                        &mut any_post_snapshot_dirty,
                    );
                    reconcile_biff8_dirty_flag(
                        &mut sh.dv_dirty,
                        committed.dv.as_ref().map(|s| sh.dv == *s),
                        &mut any_post_snapshot_dirty,
                    );
                    reconcile_biff8_dirty_flag(
                        &mut sh.notes_dirty,
                        committed.notes.as_ref().map(|s| sh.notes == *s),
                        &mut any_post_snapshot_dirty,
                    );
                    reconcile_biff8_dirty_flag(
                        &mut sh.threads_dirty,
                        committed.threads.as_ref().map(|s| sh.threads == *s),
                        &mut any_post_snapshot_dirty,
                    );
                    if let Some(rich) = &committed.rich {
                        sh.biff8_source_rich = rich.clone();
                    }
                    reconcile_biff8_dirty_flag(
                        &mut sh.rich_dirty,
                        committed.rich.as_ref().map(|s| sh.rich == *s),
                        &mut any_post_snapshot_dirty,
                    );
                    reconcile_biff8_dirty_flag(
                        &mut sh.ignored_errors_dirty,
                        committed
                            .ignored_errors
                            .as_ref()
                            .map(|s| sh.ignored_errors == *s),
                        &mut any_post_snapshot_dirty,
                    );
                    reconcile_biff8_dirty_flag(
                        &mut sh.freeze_dirty,
                        committed.freeze.map(|s| sh.freeze == s),
                        &mut any_post_snapshot_dirty,
                    );
                    let layout_matches = committed.layout.as_ref().map(|s| s.matches(sh));
                    // The native writer verified this sheet's shifted tail against the
                    // source. With no later structural operations, the coordinates still
                    // match. Retire only unchanged levels, even if in-grid groups changed.
                    if let Some(saved) = &committed.layout
                        && saved.col_levels.keys().any(|&c| c > u32::from(u8::MAX))
                        && self.biff8_committed_row_ops.iter().any(|op| {
                            matches!(op, crate::model::BiffRowOp::InsertCols { sheet_idx, .. } if *sheet_idx == ordinal)
                        })
                    {
                        sh.col_levels.retain(|&c, level| {
                            c <= u32::from(u8::MAX) || saved.col_levels.get(&c).copied() != Some(*level)
                        });
                    }
                    reconcile_biff8_dirty_flag(
                        &mut sh.layout_dirty,
                        layout_matches,
                        &mut any_post_snapshot_dirty,
                    );
                    reconcile_biff8_dirty_flag(
                        &mut sh.filter_dirty,
                        committed.filter.as_ref().map(|(sf, tfs)| {
                            sh.filter == *sf
                                && sh.tables.len() == tfs.len()
                                && sh
                                    .tables
                                    .iter()
                                    .zip(tfs.iter())
                                    .all(|(t, tf)| t.filter == *tf)
                        }),
                        &mut any_post_snapshot_dirty,
                    );
                    reconcile_biff8_dirty_flag(
                        &mut sh.page_dirty,
                        committed.page.as_ref().map(|s| sh.page == *s),
                        &mut any_post_snapshot_dirty,
                    );
                    reconcile_biff8_dirty_flag(
                        &mut sh.tables_dirty,
                        committed.tables.as_ref().map(|s| sh.tables == *s),
                        &mut any_post_snapshot_dirty,
                    );
                    reconcile_biff8_dirty_flag(
                        &mut sh.hyperlinks_dirty,
                        committed.hyperlinks.as_ref().map(|s| sh.hyperlinks == *s),
                        &mut any_post_snapshot_dirty,
                    );
                    reconcile_biff8_dirty_flag(
                        &mut sh.hidden_dirty,
                        committed
                            .hidden
                            .map(|(h, vh)| sh.hidden == h && sh.very_hidden == vh),
                        &mut any_post_snapshot_dirty,
                    );
                    reconcile_biff8_dirty_flag(
                        &mut sh.charts_dirty,
                        committed.charts.as_ref().map(|(cs, del)| {
                            cs.as_slice() == sh.charts.as_slice() && *del == sh.deleted_charts
                        }),
                        &mut any_post_snapshot_dirty,
                    );
                    reconcile_biff8_dirty_flag(
                        &mut sh.sparklines_dirty,
                        committed.sparklines.as_ref().map(|s| sh.sparklines == *s),
                        &mut any_post_snapshot_dirty,
                    );
                    reconcile_biff8_dirty_flag(
                        &mut sh.foreign_anchors_dirty,
                        committed
                            .foreign_anchors
                            .as_ref()
                            .map(|s| sh.foreign_anchors == *s),
                        &mut any_post_snapshot_dirty,
                    );
                    reconcile_biff8_dirty_flag(
                        &mut sh.pictures_dirty,
                        committed.pictures.as_ref().map(|s| sh.pictures == *s),
                        &mut any_post_snapshot_dirty,
                    );
                    reconcile_biff8_dirty_flag(
                        &mut sh.textboxes_dirty,
                        committed.textboxes.as_ref().map(|s| sh.textboxes == *s),
                        &mut any_post_snapshot_dirty,
                    );
                    reconcile_biff8_dirty_flag(
                        &mut sh.protected_ranges_dirty,
                        committed
                            .protected_ranges
                            .as_ref()
                            .map(|s| sh.protected_ranges == *s),
                        &mut any_post_snapshot_dirty,
                    );
                    reconcile_biff8_dirty_flag(
                        &mut sh.scenarios_dirty,
                        committed.scenarios.as_ref().map(|(sc, cfg)| {
                            sh.scenarios == *sc && sh.scenario_settings == *cfg
                        }),
                        &mut any_post_snapshot_dirty,
                    );
                    let outline = (sh.outline_summary_below, sh.outline_summary_right, sh.outline_symbols);
                    reconcile_biff8_dirty_flag(
                        &mut sh.outline_pr_dirty,
                        committed.outline_pr.map(|saved| saved == outline),
                        &mut any_post_snapshot_dirty,
                    );
                    if sh.tab_color_dirty || sh.protect_dirty || sh.view_dirty {
                        any_post_snapshot_dirty = true;
                    }
                }
                if any_post_snapshot_dirty {
                    wb.dirty = true;
                }
            } else {
                // Post-snapshot structural ops remain uncommitted against the new disk baseline:
                // keep the workbook dirty and do NOT clear live structural dirty flags.
                wb.dirty = true;
            }
        } else {
            wb.biff8_row_ops.clear();
        }
        wb.document_signature_source=self.document_signature_source;
        wb.office_source.clone_from(&self.office_source);
        let mut any_charts_still_dirty = false;
        for sheet in &mut wb.sheets {
            if let Some(saved) = self.sheets.get(&sheet.identity) {
                sheet.source_part = Some(saved.part.clone());
            }
            if let Some((saved, saved_deleted)) = self.committed_charts.get(&sheet.identity) {
                let mut dirty = saved.len() != sheet.charts.len();
                let owners = chart_save_owners(saved, &sheet.charts);
                let mut matched_saved = vec![false; saved.len()];
                for (index, chart) in sheet.charts.iter_mut().enumerate() {
                    // A second undo may have restored the old owner before the
                    // receipt arrived. Do not assign the replacement by index.
                    if wb.package_revision.sheet_origins.chart_reassigned(sheet.identity, chart)
                        && !saved.iter().any(|old| old.part == chart.part)
                    {
                        SheetOrigins::detach_chart(chart);
                        dirty = true;
                        continue;
                    }
                    let Some(saved_index) = owners[index] else {
                        dirty = true;
                        continue;
                    };
                    let baseline = &saved[saved_index];
                    matched_saved[saved_index] = true;
                    if let Some((original, part, drawing)) = &baseline.created {
                        // 新图表已落盘生成真实 OOXML 部件：即使后台保存期间又发生内容编辑，
                        // 也必须回填 part/drawing，避免下次保存重复插入第二张图；
                        // 若期间有新编辑，保留 content_dirty=true 令下次保存原地覆盖该部件。
                        let content_same = chart_content_matches(chart, original);
                        chart.part.clone_from(part);
                        chart.drawing.clone_from(drawing);
                        chart.content_dirty = !content_same;
                        if !content_same {
                            dirty = true;
                        }
                        chart.uid.adopted();
                    } else if let Some(saved) = baseline.saved_content.as_ref() {
                        // Undo before receipt may have cleared the previous content_dirty flag.
                        // The receipt is authoritative for the disk version, never for live values.
                        chart.content_dirty = !chart_content_matches(chart, saved);
                        chart.uid.adopted();
                    }
                    if chart.ref_fixes.starts_with(&baseline.ref_fixes) {
                        chart.ref_fixes.drain(..baseline.ref_fixes.len());
                    }
                    // A drawing-only edit can leave the chart XML and content_dirty unchanged.
                    dirty |= saved_index != index
                        || baseline.anchor != chart.anchor
                        || baseline.placement != chart.placement
                        || baseline.lock_aspect != chart.lock_aspect
                        || baseline.rotation != chart.rotation
                        || baseline.picture_depth != chart.picture_depth
                        || (baseline.created.is_none() && baseline.drawing != chart.drawing)
                        || !chart.ref_fixes.is_empty()
                        || chart.content_dirty;
                }
                sheet.deleted_charts.retain(|item| !saved_deleted.contains(item));
                // 首次后台保存期间被用户删除的新图表：由于保存前其 part 为空，删除动作尚未登记到 deleted_charts；
                // 现已落盘为 (drawing, part)，必须补登 deleted_charts 以便下次保存彻底清除，避免重开复活。
                for (saved_index, baseline) in saved.iter().enumerate() {
                    if matched_saved[saved_index] {
                        continue;
                    }
                    if let Some((_, part, drawing)) = &baseline.created
                        && !drawing.is_empty()
                        && !part.is_empty()
                    {
                        let pair = (drawing.clone(), part.clone());
                        if !sheet.deleted_charts.contains(&pair) {
                            sheet.deleted_charts.push(pair);
                        }
                        dirty = true;
                    }
                }
                dirty |= !sheet.deleted_charts.is_empty();
                sheet.charts_dirty = dirty;
                any_charts_still_dirty |= dirty;
            }
        }
        let mut any_pivots_still_dirty = false;
        if !wb.sheets.is_empty()
            && (!self.ooxml_committed_pivots.is_empty()
                || !self.ooxml_committed_removed_pivots.is_empty())
        {
            let live_sigs: Vec<u64> = wb
                .pivots
                .iter()
                .map(|p| crate::pivot_parts2::pivot_content_sig(p, wb))
                .collect();
            for sp in &self.ooxml_committed_pivots {
                if let Some((idx, live)) = wb
                    .pivots
                    .iter_mut()
                    .enumerate()
                    .find(|(_, p)| p.id == sp.id)
                {
                    live.imported_part = Some(sp.table_part.clone());
                    live.imported_cache = Some(sp.cache_part.clone());
                    if live_sigs[idx] == sp.content_sig {
                        live.modified = false;
                    } else {
                        live.modified = true;
                        any_pivots_still_dirty = true;
                    }
                } else {
                    // 后台保存期间该透视表已被并发删除：补登待移除部件，确保下次保存彻底剥离
                    if !wb.pivots_removed_parts.contains(&sp.table_part) {
                        wb.pivots_removed_parts.push(sp.table_part.clone());
                    }
                    any_pivots_still_dirty = true;
                }
            }
            if !self.ooxml_committed_removed_pivots.is_empty() {
                let mut pending: std::collections::HashMap<&str, usize> =
                    std::collections::HashMap::new();
                for part in &self.ooxml_committed_removed_pivots {
                    *pending.entry(part.as_str()).or_insert(0) += 1;
                }
                wb.pivots_removed_parts.retain(|part| {
                    if let Some(cnt) = pending.get_mut(part.as_str())
                        && *cnt > 0
                    {
                        *cnt -= 1;
                        false
                    } else {
                        true
                    }
                });
                // A saved deletion stripped the actual source definition. A later
                // peer's stale removal list must never make it restorable again.
                wb.retired_external_pivots.retain(|(p, _)| !pending.contains_key(p.part.as_str()));
            }
            let any_live_rebuild = wb.pivots.iter().any(|p| {
                let source_exists = wb.sheets.iter().any(|s| {
                    p.source_sheet_id == Some(s.identity)
                        || s.name.eq_ignore_ascii_case(&p.source_sheet)
                });
                source_exists && p.needs_rebuild(wb)
            });
            if !wb.pivots_removed_parts.is_empty() || any_live_rebuild {
                any_pivots_still_dirty = true;
            }
        }
        if any_charts_still_dirty || any_pivots_still_dirty {
            wb.dirty = true;
        }
        if self.biff8_source.is_none() && self.xlsb_source.is_none() && !self.sheets.is_empty() {
            if self.ooxml_committed_compaction.styles {
                wb.save_compaction.styles = false;
            }
            if self.ooxml_committed_compaction.sheets {
                wb.save_compaction.sheets = false;
            }
            if let Some(saved) = &self.committed_gallery {
                saved.acknowledge(wb);
            }
            if self.ooxml_committed_compaction.media
                && !wb.cell_images_dirty
                && wb.retired_cell_images.is_empty()
            {
                wb.save_compaction.media = false;
            }
            if wb.cell_images_dirty || !wb.retired_cell_images.is_empty() {
                wb.dirty = true;
            }
        }
        (package_template, package_current, displaced_xlsb_baseline)
    }

    /// Build a portable [`crate::sync::OoxmlChartSaveReceipt`] describing newly persisted
    /// chart `(part, drawing)` assignments and purged `deleted_charts` entries from this
    /// save so collaborative peers converge without duplicating or resurrecting charts.
    pub fn ooxml_chart_save_receipt(
        &self,
        wb: &Workbook,
    ) -> Option<crate::sync::OoxmlChartSaveReceipt> {
        let mut assigned_parts = Vec::new();
        let mut cleared_deleted = Vec::new();
        for sheet in &wb.sheets {
            let Some((saved, saved_deleted)) = self.committed_charts.get(&sheet.identity) else {
                continue;
            };
            for (idx, saved_idx) in chart_save_owners(saved, &sheet.charts)
                .into_iter()
                .enumerate()
            {
                let Some((_, part, drawing)) = saved_idx.and_then(|i| saved[i].created.as_ref())
                else {
                    continue;
                };
                if !part.is_empty() && !drawing.is_empty() {
                    assigned_parts.push((sheet.name.clone(), idx, part.clone(), drawing.clone()));
                }
            }
            for (drawing, part) in saved_deleted {
                if !drawing.is_empty() && !part.is_empty() {
                    cleared_deleted.push((sheet.name.clone(), drawing.clone(), part.clone()));
                }
            }
        }
        let receipt = crate::sync::OoxmlChartSaveReceipt {
            assigned_parts,
            cleared_deleted,
        };
        (!receipt.is_empty() && receipt.is_valid()).then_some(receipt)
    }

    /// Adopt a completed save as the document's new source file. Exports and
    /// stale in-flight snapshots must not retire the live document's journals.
    pub fn adopt_document(&self, wb: &mut Workbook, target: &Path, calculation_matches: bool) {
        let _ = self.adopt_document_disposing_old(wb, target, calculation_matches);
    }

    /// Adopt a completed save while returning any replaced `SourceCells` and `BasePackage`
    /// baselines so the UI thread can hand them to an off-thread disposal worker.
    pub fn adopt_document_disposing_old(
        &self,
        wb: &mut Workbook,
        target: &Path,
        calculation_matches: bool,
    ) -> RetiredSaveBaselines {
        let (package_template, package_current, retired_xlsb_baseline) =
            self.apply_to_disposing_old(wb);
        if !wb.links.is_empty()
            && wb.biff8_source.is_none()
            && wb.xlsb_source.is_none()
            && let Some(old_path) = wb.path.as_deref()
            && !same_file(old_path, target)
        {
            let old = old_path.to_owned();
            crate::xlinks::rebase_links_between_paths(&mut wb.links, &old, target);
        }
        biff8::links::adopt_link_moves(&mut wb.links, &self.biff8_link_moves);
        wb.path = Some(target.to_owned());
        wb.draft_title = None;
        let retired_base_package = wb.base_package.take();
        if self.cleared_audit {
            wb.audit.log = None;
            wb.audit.stripped_marker = None;
            wb.audit.parse_error = None;
            wb.audit.strip_on_save = false;
            for sh in &mut wb.sheets {
                sh.audit_sheet_idx = None;
            }
        } else if let Some(committed) = &self.committed_audit {
            let live_seq = wb.audit.log.as_ref().map(|l| l.head_seq()).unwrap_or(0);
            if committed.head_seq() >= live_seq {
                wb.audit.log = Some(committed.clone());
                wb.audit.stripped_marker = None;
                wb.audit.parse_error = None;
                wb.audit.strip_on_save = false;
                committed.bind_workbook_sheets(wb);
            }
        }
        if !self.sheets.is_empty() {
            if let Some((saved_names, saved_hidden)) = &self.ooxml_committed_names
                && wb.names == *saved_names
                && wb.hidden_names == *saved_hidden
            {
                wb.names_dirty = false;
            }
            if let Some((saved_prot, saved_sharing)) = &self.ooxml_committed_protection
                && wb.protection == *saved_prot
                && crate::file_sharing::FileSharing::same_policy_opt(
                    wb.file_sharing.as_ref(),
                    saved_sharing.as_ref(),
                )
            {
                wb.protection_dirty = false;
            }
            if let Some(saved_sharing) = &self.ooxml_committed_file_sharing
                && crate::file_sharing::FileSharing::same_option_policy(
                    &wb.file_sharing,
                    saved_sharing,
                )
            {
                wb.file_sharing_dirty = false;
            }
            if let Some(saved_active) = self.ooxml_committed_active_sheet
                && wb.active_sheet == saved_active
            {
                wb.active_sheet_dirty = false;
            }
        } else if self.biff8_source.is_some() {
            if let Some(saved_active) = self.biff8_committed_active_sheet
                && wb.active_sheet == saved_active
            {
                wb.active_sheet_dirty = false;
            }
        } else {
            wb.active_sheet_dirty = false;
        }
        let style_check = self.ooxml_committed_style_table.as_ref().map(|saved_table| {
            let prefix = saved_table.unchanged_prefix_len(&wb.styles);
            let all_unchanged = prefix >= saved_table.len();
            (saved_table, prefix, all_unchanged)
        });
        let mut any_post_snapshot_dirty = !self.sheets.is_empty()
            && (wb.names_dirty || wb.protection_dirty || wb.file_sharing_dirty);
        let mut retired = Vec::new();
        let wb_styles = &wb.styles;
        for sheet in &mut wb.sheets {
            let Some(saved) = self.sheets.get(&sheet.identity) else {
                if !self.sheets.is_empty() {
                    any_post_snapshot_dirty = true;
                }
                continue;
            };
            sheet.saved_cells = Some(saved.cells.clone());
            if let Some(old_source) =
                std::mem::replace(&mut sheet.source_cells, saved.source_cells.clone())
            {
                retired.push(old_source);
            }
            sheet.source_needs_dom_repair = saved.source_needs_dom_repair;

            // Prune `sheet.cleared` safely even when concurrent post-snapshot edits changed
            // `cell_version`: `saved.cleared` was already filtered against `saved.source_cells.store`
            // on the background save worker, so UI adoption only needs O(1) `Arc::ptr_eq` / O(pages)
            // bitmask subtraction instead of O(cleared_cells) synchronous store lookups.
            let cells_match = sheet.cell_version() == &saved.cells;
            if !saved.cleared.is_empty() {
                sheet.cleared.subtract(&saved.cleared);
            }

            // Reconcile every per-sheet metadata dirty flag independently of other sheets,
            // `wb.dirty`, `calculation_matches`, and concurrent cell edits on this sheet.
            let dirty = &saved.dirty;
            if let (Some(src), Some((saved_table, unchanged_prefix, all_unchanged))) =
                (&saved.source_cells, style_check)
            {
                let row_styles_same = src.row_styles == sheet.row_styles
                    && (all_unchanged
                        || sheet.row_styles.span_style_ids().all(|sid| {
                            style_table_id_unchanged(saved_table, wb_styles, unchanged_prefix, sid)
                        }));
                if dirty.row_styles_dirty && row_styles_same {
                    sheet.row_styles_dirty = false;
                }
                let col_styles_same = src.col_styles == sheet.col_styles
                    && (all_unchanged
                        || sheet.col_styles.span_style_ids().all(|sid| {
                            style_table_id_unchanged(saved_table, wb_styles, unchanged_prefix, sid)
                        }));
                if dirty.col_styles_dirty && col_styles_same {
                    sheet.col_styles_dirty = false;
                }
                let cell_styles_same = src.styles == sheet.styles
                    && (all_unchanged
                        || sheet.styles.iter().all(|(_, &sid)| {
                            style_table_id_unchanged(saved_table, wb_styles, unchanged_prefix, sid)
                        }));
                if !dirty.style_edits.is_empty() {
                    if cell_styles_same {
                        sheet.style_edits.subtract(&dirty.style_edits);
                    } else if all_unchanged {
                        // Fast O(pages + concurrent_edits) reconciliation: only cells whose
                        // `CellStyles` entry changed between snapshot (`src.styles`) and live
                        // (`sheet.styles`) need to remain in `sheet.style_edits`.
                        let mut keep_concurrent: Vec<crate::model::CellRef> = Vec::new();
                        for key in sheet
                            .styles
                            .changed_keys(&src.styles)
                            .chain(src.styles.changed_keys(&sheet.styles))
                        {
                            if sheet.style_edits.contains(&key)
                                && dirty.style_edits.contains(&key)
                            {
                                keep_concurrent.push(key);
                            }
                        }
                        sheet.style_edits.subtract(&dirty.style_edits);
                        for key in keep_concurrent {
                            sheet.style_edits.insert(key);
                        }
                    } else if sheet.style_edits.rects().is_empty() {
                        let saved_styles = &src.styles;
                        let live_styles = &sheet.styles;
                        sheet.style_edits.retain(|key| {
                            if !dirty.style_edits.contains(key) {
                                return true;
                            }
                            let saved_sid = saved_styles.get(key).copied();
                            let live_sid = live_styles.get(key).copied();
                            if saved_sid != live_sid {
                                return true;
                            }
                            if let Some(sid) = live_sid
                                && !style_table_id_unchanged(
                                    saved_table,
                                    wb_styles,
                                    unchanged_prefix,
                                    sid,
                                )
                            {
                                return true;
                            }
                            false
                        });
                    } else {
                        let saved_styles = &src.styles;
                        let live_styles = &sheet.styles;
                        let mut keep_rects: Vec<(u32, u32, u32, u32)> = Vec::new();
                        let mut keep_keys: Vec<crate::model::CellRef> = Vec::new();
                        for key in live_styles
                            .changed_keys(saved_styles)
                            .chain(saved_styles.changed_keys(live_styles))
                        {
                            if sheet.style_edits.contains(&key)
                                && dirty.style_edits.contains(&key)
                            {
                                keep_keys.push(key);
                            }
                        }
                        live_styles.visit_rect_style_runs(
                            (0, 0, crate::sync::MAX_ROWS - 1, crate::sync::MAX_COLS - 1),
                            |col, r1, r2, sid| {
                                if !style_table_id_unchanged(
                                    saved_table,
                                    wb_styles,
                                    unchanged_prefix,
                                    sid,
                                ) {
                                    for &(sr1, sc1, sr2, sc2) in sheet.style_edits.rects() {
                                        if col >= sc1 && col <= sc2 {
                                            let lo = r1.max(sr1);
                                            let hi = r2.min(sr2);
                                            if lo <= hi {
                                                for &(dr1, dc1, dr2, dc2) in
                                                    dirty.style_edits.rects()
                                                {
                                                    if col >= dc1 && col <= dc2 {
                                                        let ilo = lo.max(dr1);
                                                        let ihi = hi.min(dr2);
                                                        if ilo <= ihi {
                                                            keep_rects.push((ilo, col, ihi, col));
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    if !sheet.style_edits.page_masks().is_empty()
                                        || !dirty.style_edits.page_masks().is_empty()
                                    {
                                        let mut p = r1 / crate::store::PAGE_ROWS;
                                        let p_end = r2 / crate::store::PAGE_ROWS;
                                        while p <= p_end {
                                            if sheet
                                                .style_edits
                                                .page_masks()
                                                .contains_key(&(p, col))
                                                || dirty
                                                    .style_edits
                                                    .page_masks()
                                                    .contains_key(&(p, col))
                                            {
                                                let pr1 = (p * crate::store::PAGE_ROWS).max(r1);
                                                let pr2 =
                                                    ((p + 1) * crate::store::PAGE_ROWS - 1).min(r2);
                                                for row in pr1..=pr2 {
                                                    let key =
                                                        crate::model::CellRef::new(row, col);
                                                    if sheet.style_edits.contains(&key)
                                                        && dirty.style_edits.contains(&key)
                                                    {
                                                        keep_keys.push(key);
                                                    }
                                                }
                                            }
                                            p += 1;
                                        }
                                    }
                                }
                                std::ops::ControlFlow::Continue(())
                            },
                        );
                        sheet.style_edits.subtract(&dirty.style_edits);
                        for (r1, c1, r2, c2) in keep_rects {
                            sheet.style_edits.insert_rect(r1, c1, r2, c2);
                        }
                        for key in keep_keys {
                            sheet.style_edits.insert(key);
                        }
                    }
                }
                if dirty.styles_dirty
                    && cell_styles_same
                    && !sheet.row_styles_dirty
                    && !sheet.col_styles_dirty
                    && sheet.style_edits.is_empty()
                {
                    sheet.styles_dirty = false;
                }
            }

            if dirty.rich_dirty
                && saved
                    .source_cells
                    .as_ref()
                    .is_some_and(|src| src.rich == sheet.rich)
            {
                sheet.rich_dirty = false;
            }
            if dirty.merges.as_ref().is_some_and(|s| {
                s.revision() == sheet.merges.revision() || s.as_slice() == sheet.merges.as_slice()
            }) {
                sheet.merges_dirty = false;
            }
            dirty.comments.reconcile(sheet);
            if dirty.cf.as_ref().is_some_and(|s| *s == sheet.cf) {
                sheet.cf_dirty = false;
            }
            if dirty.dv.as_ref().is_some_and(|s| *s == sheet.dv) {
                sheet.dv_dirty = false;
            }
            if dirty.freeze.is_some_and(|s| s == sheet.freeze) {
                sheet.freeze_dirty = false;
            }
            if dirty.filter.as_ref().is_some_and(|(sf, tfs, hr)| {
                sheet.filter == *sf
                    && sheet.hidden_rows == *hr
                    && sheet.tables.len() == tfs.len()
                    && sheet
                        .tables
                        .iter()
                        .zip(tfs.iter())
                        .all(|(t, tf)| t.filter == *tf)
            }) {
                sheet.filter_dirty = false;
            }
            if dirty.page.as_ref().is_some_and(|s| *s == sheet.page) {
                sheet.page_dirty = false;
            }
            if dirty.layout.as_ref().is_some_and(|s| s.matches(sheet)) {
                sheet.layout_dirty = false;
            }
            if dirty.tables.as_ref().is_some_and(|s| *s == sheet.tables) {
                sheet.tables_dirty = false;
            }
            if dirty
                .hyperlinks
                .as_ref()
                .is_some_and(|s| *s == sheet.hyperlinks)
            {
                sheet.hyperlinks_dirty = false;
            }
            if dirty.pictures.as_ref().is_some_and(|s| *s == sheet.pictures) {
                sheet.pictures_dirty = false;
            }
            if dirty
                .textboxes
                .as_ref()
                .is_some_and(|s| *s == sheet.textboxes)
            {
                sheet.textboxes_dirty = false;
            }
            if dirty
                .foreign_anchors
                .as_ref()
                .is_some_and(|s| *s == sheet.foreign_anchors)
            {
                sheet.foreign_anchors_dirty = false;
            }
            if dirty
                .sparklines
                .as_ref()
                .is_some_and(|s| *s == sheet.sparklines)
            {
                sheet.sparklines_dirty = false;
            }
            if dirty
                .protection
                .as_ref()
                .is_some_and(|s| *s == sheet.protection)
            {
                sheet.protect_dirty = false;
            }
            if dirty
                .protected_ranges
                .as_ref()
                .is_some_and(|s| *s == sheet.protected_ranges)
            {
                sheet.protected_ranges_dirty = false;
            }
            if dirty
                .view
                .is_some_and(|v| v == (sheet.zoom_scale, sheet.show_gridlines, sheet.show_headings))
            {
                sheet.view_dirty = false;
            }
            if dirty.tab_color.is_some_and(|c| c == sheet.tab_color) {
                sheet.tab_color_dirty = false;
            }
            if dirty.outline_pr.is_some_and(|o| {
                o == (
                    sheet.outline_summary_below,
                    sheet.outline_summary_right,
                    sheet.outline_symbols,
                )
            }) {
                sheet.outline_pr_dirty = false;
            }
            if dirty
                .scenarios
                .as_ref()
                .is_some_and(|(sc, cfg)| sheet.scenarios == *sc && sheet.scenario_settings == *cfg)
            {
                sheet.scenarios_dirty = false;
            }
            if dirty
                .ignored_errors
                .as_ref()
                .is_some_and(|s| *s == sheet.ignored_errors)
            {
                sheet.ignored_errors_dirty = false;
            }
            if dirty
                .hidden
                .is_some_and(|(h, vh)| sheet.hidden == h && sheet.very_hidden == vh)
            {
                sheet.hidden_dirty = false;
            }

            let cell_state_matches = cells_match
                && sheet.cleared.is_empty()
                && !sheet.styles_dirty
                && !sheet.row_styles_dirty
                && !sheet.col_styles_dirty
                && sheet.style_edits.is_empty()
                && !sheet.rich_dirty
                && saved.source_cells.as_ref().is_some_and(|src| {
                    src.arrays.as_ref() == &sheet.arrays
                        && src.rich_vm == sheet.rich_vm
                        && src.spilled == sheet.spilled
                        && src.spill_shapes == sheet.saved_spill_shapes()
                        && dirty.declared_dynamic_formulas == sheet.declared_dynamic_formulas
                });
            if cell_state_matches && (calculation_matches || !sheet.has_pending_sheet_metadata()) {
                sheet.edited = false;
            }
            if !cell_state_matches || sheet.has_pending_sheet_metadata() {
                any_post_snapshot_dirty = true;
            }
        }
        if any_post_snapshot_dirty {
            wb.dirty = true;
        }
        RetiredSaveBaselines {
            sources: retired,
            package_template,
            package_current,
            base_package: retired_base_package,
            xlsb_baseline: retired_xlsb_baseline,
        }
    }
}

#[derive(Default)]
struct CellWrite {
    styles: Option<delta::SavedStyles>,
    used_delta: bool,
    cell_xfs_preserved: bool,
    created_charts: std::collections::HashMap<(u64, usize), (String, String)>,
    committed_pivots: Vec<SavedPivot>,
    committed_removed_pivots: Vec<String>,
    trusted_parts: std::collections::HashMap<String, (u32, u64)>,
    style_xf_updates: std::collections::HashMap<
        u64,
        std::collections::HashMap<crate::model::CellRef, Option<u16>>,
    >,
    rebuilt_non_canonical_xfs:
        std::collections::HashMap<u64, std::sync::Arc<crate::store::CellStyles>>,
    updated_clean_shells: std::collections::HashMap<u64, ((u32, u64), std::sync::Arc<str>)>,
}

// Reconstruct only unambiguous raw XF numbers from the committed style part via the
// single-pass quick-xml style parser without building a synthetic ZIP or inflating sheets.
fn committed_style_map<R: std::io::Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    wb: &Workbook,
) -> Option<std::sync::Arc<delta::StyleMap>> {
    let parsed = sheets::parse_styles_from_zip(zip).ok()?;
    let mut ids = std::collections::HashMap::with_capacity(parsed.xf_count());
    let mut defaults = std::collections::HashMap::new();
    for index in 0..parsed.xf_count() {
        let raw = u16::try_from(index).ok()?;
        let (mut cell, xf, pattern_owned, quoted) = parsed.resolve_xf(index);
        let pattern = pattern_owned.as_ref();
        let matching_id = |candidate: &crate::style::CellStyle| {
            wb.styles
                .find_style_with_ext(candidate, xf, pattern, quoted)
        };
        if let Some(id) = matching_id(&cell) {
            ids.insert(raw, id);
        }
        let bottom = cell.valign == 3;
        let calibri = cell.font == "Calibri";
        let mut origin = |candidate: &crate::style::CellStyle| {
            if let Some(id) = matching_id(candidate) {
                defaults
                    .entry(id)
                    .and_modify(|v| {
                        if *v != Some(raw) {
                            *v = None;
                        }
                    })
                    .or_insert(Some(raw));
            }
        };
        if bottom {
            cell.valign = 0;
            origin(&cell);
        }
        if calibri {
            cell.font.clear();
            origin(&cell);
            if bottom {
                cell.valign = 3;
                origin(&cell);
            }
        }
    }
    Some(delta::StyleMap::recovered(&ids, defaults, &wb.styles))
}

fn package_receipt(path: &Path, wb: &Workbook, write: CellWrite) -> Result<SaveReceipt> {
    let mut zip = zip::ZipArchive::new(std::fs::File::open(path)?)?;
    package_receipt_from_zip(&mut zip, wb, write)
}

fn package_receipt_from_zip<R: std::io::Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    wb: &Workbook,
    write: CellWrite,
) -> Result<SaveReceipt> {
    let book = read_zip_text(zip,"xl/workbook.xml")?;
    let rels = read_zip_text(zip,"xl/_rels/workbook.xml.rels")?;
    let targets = crate::patch::sheet_targets_xml(Some(&book),Some(&rels));
    let sst_part = crate::package_rels::shared_strings(zip, &crate::package_rels::list(&rels))?;
    let rebuilt = std::cell::OnceCell::new();
    let unstyled_map = std::cell::OnceCell::new();
    let any_style_dirty = wb.sheets.iter().any(|s| {
        s.styles_dirty || s.row_styles_dirty || s.col_styles_dirty || !s.style_edits.is_empty()
    });
    let sheets = wb.sheets.iter().map(|sheet| {
        let part = targets.get(&sheet.name)
            .with_context(|| format!("已保存文件缺少工作表: {}", sheet.name))?;
        let source_cells = delta::SourceCells::capture_for_save(
            zip,
            part,
            sheet,
            &sst_part,
            write.cell_xfs_preserved,
            write.updated_clean_shells.get(&sheet.identity),
        )
        .map(|mut source| {
            if let Some(styles) = &write.styles {
                styles.attach_if_compatible(&mut source, write.cell_xfs_preserved);
            } else if sheet.source_part.is_none()
                && sheet.styles.is_empty()
                && sheet.row_styles.is_empty()
                && sheet.col_styles.is_empty()
            {
                // No user XF was assigned when this sheet was created. On
                // its next save, font edits must still prove the raw cell XF
                // is zero and the original font properties match the model.
                source.set_style_map(
                    unstyled_map
                        .get_or_init(|| {
                            delta::StyleMap::new(
                                &Default::default(),
                                &crate::style::StyleTable::new(),
                            )
                        })
                        .clone(),
                );
            }
            if !source.has_style_map()
                && let Some(map) = rebuilt.get_or_init(|| committed_style_map(zip, wb))
            {
                source.set_style_map(map.clone());
            }
            source.reconcile_non_canonical_xfs(
                sheet,
                &wb.styles,
                write.used_delta,
                write.cell_xfs_preserved,
                write.style_xf_updates.get(&sheet.identity),
                write.rebuilt_non_canonical_xfs.get(&sheet.identity),
            );
            source
        });
        // Pre-filter `cleared` against the saved store on the background save worker so
        // `adopt_document_disposing_old` on the UI thread can always use O(1) `Arc::ptr_eq` /
        // O(pages) bitmask subtraction without synchronous per-cell store lookups.
        let cleared = if sheet.cleared.is_empty() {
            sheet.cleared.clone()
        } else if let Some(src) = &source_cells {
            if sheet
                .cleared
                .iter()
                .any(|key| src.store.contains(key.row, key.col))
            {
                let mut filtered = sheet.cleared.clone();
                filtered.retain(|key| !src.store.contains(key.row, key.col));
                filtered
            } else {
                sheet.cleared.clone()
            }
        } else {
            sheet.cleared.clone()
        };
        Ok((sheet.identity, SavedSheet {
            part: part.clone(),
            source_needs_dom_repair: sheet.source_needs_dom_repair &&
                (write.used_delta || !(sheet.row_styles_dirty || sheet.col_styles_dirty)),
            source_cells,
            cells: sheet.cell_version().clone(),
            cleared,
            dirty: OoxmlSheetDirtySnapshot::capture(sheet),
        }))
    }).collect::<Result<_>>()?;
    Ok(SaveReceipt {
        used_cell_delta: write.used_delta,
        sheet_origins: SheetOrigins::saved(wb, &sheets, zip, &write.created_charts),
        xls_columns: None,
        sheets,
        ooxml_committed_style_table: any_style_dirty.then(|| wb.styles.clone()),
        ooxml_committed_names: wb
            .names_dirty
            .then(|| (wb.names.clone(), wb.hidden_names.clone())),
        ooxml_committed_protection: wb
            .protection_dirty
            .then(|| (wb.protection.clone(), wb.file_sharing.clone())),
        ooxml_committed_file_sharing: (wb.file_sharing_dirty || wb.protection_dirty)
            .then(|| wb.file_sharing.clone()),
        ooxml_committed_active_sheet: wb.active_sheet_dirty.then_some(wb.active_sheet),
        ooxml_committed_pivots: write.committed_pivots,
        ooxml_committed_removed_pivots: write.committed_removed_pivots,
        source_encryption: wb.encryption.clone(),
        package_revision:None,
        xlsb_source:None,
        xlsb_baseline: None,
        biff8_source:None,
        biff8_link_moves: Vec::new(),
        biff8_unmodeled_objects: Vec::new(),
        biff8_source_file_sharing: None,
        biff8_committed_row_ops: Vec::new(),
        biff8_committed_pivot_shifts: Vec::new(),
        ooxml_committed_shifts: crate::model::CommittedShifts::capture(wb),
        biff8_committed_pivots: Vec::new(),
        biff8_committed_names: None,
        biff8_committed_active_sheet: None,
        biff8_committed_sheet_dirty: Vec::new(),
        document_signature_source:None,
        office_source:None,
        committed_audit: if wb.audit.strip_on_save { None } else { wb.audit.log.clone() },
        cleared_audit: wb.audit.strip_on_save,
        ooxml_committed_compaction: wb.save_compaction,
        committed_gallery: SavedGallery::capture(wb),
        committed_charts: wb.sheets.iter().filter(|s| s.charts_dirty || !s.deleted_charts.is_empty() || write.created_charts.keys().any(|(id, _)| *id == s.identity)).map(|sheet| {
            let charts = sheet.charts.iter().enumerate().map(|(i, chart)| {
                let created = write.created_charts.get(&(sheet.identity, i)).map(|(part, drawing)| (chart.clone(), part.clone(), drawing.clone()));
                let saved_content = (created.is_none() && chart.content_dirty).then(|| chart.clone());
                SavedChart {
                    uid: chart.uid.raw(),
                    part: chart.part.clone(), drawing: chart.drawing.clone(),
                    anchor: chart.anchor,
                    placement: chart.placement,
                    lock_aspect: chart.lock_aspect,
                    rotation: chart.rotation,
                    picture_depth: chart.picture_depth,
                    ref_fixes: chart.ref_fixes.clone(),
                    created,
                    saved_content,
                }
            }).collect();
            (sheet.identity, (charts, sheet.deleted_charts.clone()))
        }).collect(),
    })
}

/// 写回 xlsx。文件已存在时先读入，以保留样式、列宽等未改动的部分。

/// 按最终目标扩展名保存 XLS/XLSX/XLSM：先写同目录的临时文件，再 rename 覆盖目标。
///
/// 网盘（SMB）上直接写目标路径，断网或对方锁定会留下半截文件；
/// 同一卷内 rename 是原子的，别人要么看到旧文件、要么看到完整的新文件。
/// 最终产物完整性门禁（C13）：临时文件必须先通过校验，才允许 rename 覆盖原文件。
///
/// 覆盖：ZIP 能打开、每个条目 CRC 读通、必需部件齐全、[Content_Types].xml 声明的部件全在、
/// workbook.xml.rels 里的工作表目标全在、这几个关键 XML 良构。XLS 走对应的 CFB 读取路径。
pub fn verify_saved_package(path: &Path) -> Result<()> {
    verify_saved_package_against(path, None, None).map(|_| ())
}

fn collect_trusted_signatures(wb: &Workbook) -> std::collections::HashMap<String, (u32, u64)> {
    let mut trusted = std::collections::HashMap::new();
    if wb.load_incomplete {
        return trusted;
    }
    for sheet in &wb.sheets {
        if let (Some(part), Some(src)) = (&sheet.source_part, &sheet.source_cells) {
            // Only trust a worksheet's baseline signature when none of its XML-altering flags changed.
            let untouched_sheet = !sheet.cell_data_needs_save()
                && !sheet.styles_dirty
                && !sheet.row_styles_dirty
                && !sheet.col_styles_dirty
                && sheet.style_edits.is_empty()
                && !sheet.merges_dirty
                && !sheet.notes_dirty
                && !sheet.rich_dirty
                && !sheet.layout_dirty
                && !sheet.freeze_dirty
                && !sheet.filter_dirty
                && !sheet.page_dirty
                && !sheet.cf_dirty
                && !sheet.dv_dirty
                && !sheet.charts_dirty
                && !sheet.tables_dirty
                && !sheet.protect_dirty
                && !sheet.protected_ranges_dirty
                && !sheet.view_dirty
                && !sheet.tab_color_dirty
                && !sheet.outline_pr_dirty
                && !sheet.scenarios_dirty
                && !sheet.ignored_errors_dirty
                && !sheet.sparklines_dirty
                && !sheet.textboxes_dirty
                && !sheet.foreign_anchors_dirty
                && !sheet.pictures_dirty
                && !sheet.hyperlinks_dirty
                && !sheet.threads_dirty
                && sheet.deleted_charts.is_empty();
            let (sheet_sig, sst_sig, style_sig) = src.trusted_signatures();
            if untouched_sheet {
                trusted.insert(part.clone(), sheet_sig);
            }
            if let Some(sst_sig) = sst_sig {
                trusted.insert(src.sst_part.to_string(), sst_sig);
            }
            if let Some(style_sig) = style_sig {
                trusted.insert("xl/styles.xml".to_owned(), style_sig);
            }
        }
    }
    trusted
}

/// A trusted directory is a statement about what was meant to be written.
/// Stored images can be checked against the *actual* bytes while the save
/// already copies them to the retained baseline. No per-image buffer or
/// second read of large packages is required.
struct StoredImage {
    name: String,
    start: u64,
    end: u64,
    expected: u32,
}

#[derive(Default)]
struct StoredImages {
    // Reverse file order, so the next image is the last entry.
    remaining: Vec<StoredImage>,
    offset: u64,
    checksum: Option<flate2::Crc>,
}

impl StoredImages {
    fn update(&mut self, chunk: &[u8]) -> Result<()> {
        if self.remaining.is_empty() {
            return Ok(());
        }
        let end = self.offset + chunk.len() as u64;
        while let Some(image) = self.remaining.last() {
            if image.start >= end {
                break;
            }
            let from = image.start.saturating_sub(self.offset) as usize;
            let to = (image.end.min(end) - self.offset) as usize;
            let crc = self.checksum.get_or_insert_with(flate2::Crc::new);
            crc.update(&chunk[from..to]);
            if image.end > end {
                break;
            }
            anyhow::ensure!(
                crc.sum() == image.expected,
                "保存产物条目损坏：{}",
                image.name
            );
            self.remaining.pop();
            self.checksum = None;
        }
        self.offset = end;
        Ok(())
    }

    fn finish(&self) -> Result<()> {
        if let Some(image) = self.remaining.last() {
            anyhow::bail!("保存产物条目被截断：{}", image.name);
        }
        Ok(())
    }
}

fn verify_saved_package_against(
    path: &Path,
    trusted: Option<&std::collections::HashMap<String, (u32, u64)>>,
    expected_biff: Option<&Workbook>,
) -> Result<Option<Vec<u8>>> {
    verify_staged_package(path, trusted, expected_biff, None)
}

fn verify_staged_package(
    path: &Path,
    trusted: Option<&std::collections::HashMap<String, (u32, u64)>>,
    expected_biff: Option<&Workbook>,
    media: Option<&mut StoredImages>,
) -> Result<Option<Vec<u8>>> {
    use std::io::{Read, Seek};
    // 不能靠扩展名判断类型：调用方传进来的常常是临时文件（.~a.xls.saving-1234），
    // 它的扩展名是 saving-1234。按文件头判断才可靠。
    let mut head = [0u8; 8];
    let mut file = std::fs::File::open(path).with_context(|| format!("打开保存产物失败：{}", path.display()))?;
    let n = file.read(&mut head).with_context(|| format!("读取保存产物失败：{}", path.display()))?;
    if n < 8 {
        anyhow::bail!("保存产物只有 {n} 字节，明显被截断");
    }
    let is_zip = head.starts_with(b"PK\x03\x04") || head.starts_with(b"PK\x05\x06") || head.starts_with(b"PK\x07\x08");
    let is_cfb = head == [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];
    if is_cfb {
        // 两种合法情况：加了打开密码的 OOXML（CFB 里装 EncryptionInfo + EncryptedPackage），或老的 .xls（BIFF）。
        // 单次顺序读盘 + 内存 CFB 解析 + 零分配结构化 BIFF8 校验，避免双重无缓冲 512B 随机 syscall 与整簿重建。
        let meta_len = file.metadata().map(|m| m.len()).unwrap_or(0);
        let verify_stream = |wb_stream: &[u8]| -> Result<()> {
            if let Some(expected) = expected_biff.filter(|b| biff_text_io::has_resources(b)) {
                let mut off = 0usize;
                let mut seen_eof = false;
                while off < wb_stream.len() {
                    if seen_eof && wb_stream[off..].iter().all(|&b| b == 0) {
                        break;
                    }
                    if off + 4 > wb_stream.len() {
                        anyhow::bail!("保存产物 XLS BIFF 记录头被截断（偏移 {off}）");
                    }
                    let rec_id = u16::from_le_bytes([wb_stream[off], wb_stream[off + 1]]);
                    let rec_len = u16::from_le_bytes([wb_stream[off + 2], wb_stream[off + 3]]) as usize;
                    if rec_len > 8224 {
                        anyhow::bail!("保存产物 XLS 含超长 BIFF 记录（{rec_len} > 8224 字节）");
                    }
                    if off + 4 + rec_len > wb_stream.len() {
                        anyhow::bail!("保存产物 XLS BIFF 记录体被截断（偏移 {off}，长度 {rec_len}）");
                    }
                    seen_eof = rec_id == 0x000A;
                    off += 4 + rec_len;
                }
                let reopened = crate::xls_read::read_biff8_character_fonts(path, wb_stream)?;
                biff_text_io::verify(expected, &reopened)?;
            } else {
                crate::xls_read::verify_biff8_stream(wb_stream)?;
            }
            Ok(())
        };

        if meta_len <= 64 * 1024 * 1024 {
            drop(file);
            let bytes = std::fs::read(path)
                .with_context(|| format!("读取保存产物失败：{}", path.display()))?;
            if let Some(c) = crate::cfb::parse_biff_container_bytes(&bytes) {
                if c.has_encrypted_package
                    && let Ok(mut cf) = cfb::CompoundFile::open(std::io::Cursor::new(&bytes))
                    && cf.exists("EncryptedPackage")
                    && cf.exists("EncryptionInfo")
                {
                    let pkg_len = cf.open_stream("EncryptedPackage").map(|s| s.len()).unwrap_or(0);
                    let info_len = cf.open_stream("EncryptionInfo").map(|s| s.len()).unwrap_or(0);
                    if pkg_len >= 8 && info_len >= 8 {
                        return Ok(Some(bytes));
                    }
                    anyhow::bail!("保存产物加密流长度异常（EncryptionInfo={info_len}, EncryptedPackage={pkg_len}）");
                }
                verify_stream(&c.stream)?;
                return Ok(Some(bytes));
            }
            if let Ok(mut cf) = cfb::CompoundFile::open(std::io::Cursor::new(&bytes)) {
                if cf.exists("EncryptedPackage") && cf.exists("EncryptionInfo") {
                    let pkg_len = cf.open_stream("EncryptedPackage").map(|s| s.len()).unwrap_or(0);
                    let info_len = cf.open_stream("EncryptionInfo").map(|s| s.len()).unwrap_or(0);
                    if pkg_len >= 8 && info_len >= 8 {
                        return Ok(Some(bytes));
                    }
                    anyhow::bail!("保存产物加密流长度异常（EncryptionInfo={info_len}, EncryptedPackage={pkg_len}）");
                }
                let stream_name = if cf.exists("Workbook") {
                    Some("Workbook")
                } else if cf.exists("Book") {
                    Some("Book")
                } else {
                    None
                };
                if let Some(sname) = stream_name {
                    let mut wb_stream = Vec::new();
                    cf.open_stream(sname)?.read_to_end(&mut wb_stream)?;
                    verify_stream(&wb_stream)?;
                    return Ok(Some(bytes));
                }
            }
        } else {
            file.rewind()?;
            let mut reader = std::io::BufReader::with_capacity(64 * 1024, file);
            if let Ok(mut cf) = cfb::CompoundFile::open(&mut reader) {
                if cf.exists("EncryptedPackage") && cf.exists("EncryptionInfo") {
                    let pkg_len = cf.open_stream("EncryptedPackage").map(|s| s.len()).unwrap_or(0);
                    let info_len = cf.open_stream("EncryptionInfo").map(|s| s.len()).unwrap_or(0);
                    if pkg_len >= 8 && info_len >= 8 {
                        return Ok(None);
                    }
                    anyhow::bail!("保存产物加密流长度异常（EncryptionInfo={info_len}, EncryptedPackage={pkg_len}）");
                }
                let stream_name = if cf.exists("Workbook") {
                    Some("Workbook")
                } else if cf.exists("Book") {
                    Some("Book")
                } else {
                    None
                };
                if let Some(sname) = stream_name {
                    let mut wb_stream = Vec::new();
                    cf.open_stream(sname)?.read_to_end(&mut wb_stream)?;
                    verify_stream(&wb_stream)?;
                    return Ok(None);
                }
            }
        }
        if crate::xls_read::load(path).is_ok() {
            return Ok(None);
        }
        let bytes = std::fs::read(path).with_context(|| format!("读取保存产物失败：{}", path.display()))?;
        let compound = crate::cfb::Compound::open(bytes).context("保存产物是 CFB 容器但打不开")?;
        let names: Vec<String> = compound
            .names()
            .into_iter()
            .map(|n| n.split('[').next().unwrap_or(&n).to_string())
            .collect();
        if names.iter().any(|n| n.eq_ignore_ascii_case("EncryptedPackage"))
            && names.iter().any(|n| n.eq_ignore_ascii_case("EncryptionInfo"))
        {
            return Ok(None); // 加密容器：内容无法在不解密的前提下深查，结构与流都在即视为完整
        }
        anyhow::bail!("保存产物是 CFB 容器，但既不是可读的 XLS，也不含 EncryptedPackage（流：{names:?}）");
    }
    if !is_zip {
        anyhow::bail!("保存产物开头不是 ZIP/CFB 签名，格式无法识别");
    }
    file.rewind()?;
    verify_saved_zip_reader_with_path(
        std::io::BufReader::with_capacity(64 * 1024, file),
        trusted,
        Some(path),
        media,
    )?;
    Ok(None)
}

fn drain_zip_entry_checked(entry: &mut impl std::io::Read, buf: &mut [u8]) -> std::io::Result<()> {
    loop {
        match entry.read(buf) {
            Ok(0) => return Ok(()),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

fn verify_untrusted_sequential<R: std::io::Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    items: &[(usize, String, u64)],
) -> Result<()> {
    let mut buf = vec![0u8; 256 * 1024];
    for (entry_idx, name, _) in items {
        let mut e = zip
            .by_index(*entry_idx)
            .with_context(|| format!("读取保存产物第 {entry_idx} 个条目失败"))?;
        drain_zip_entry_checked(&mut e, &mut buf)
            .with_context(|| format!("保存产物条目损坏：{name}"))?;
    }
    Ok(())
}

fn verify_saved_zip_reader<R: std::io::Read + std::io::Seek>(
    reader: R,
    trusted: Option<&std::collections::HashMap<String, (u32, u64)>>,
) -> Result<()> {
    verify_saved_zip_reader_with_path(reader, trusted, None, None)
}

fn verify_saved_zip_reader_with_path<R: std::io::Read + std::io::Seek>(
    reader: R,
    trusted: Option<&std::collections::HashMap<String, (u32, u64)>>,
    parallel_path: Option<&Path>,
    mut media: Option<&mut StoredImages>,
) -> Result<()> {
    let mut zip = zip::ZipArchive::new(reader).context("保存产物不是有效的 ZIP（中央目录缺失或文件被截断）")?;
    const CRITICAL_XML: [&str; 4] = ["[Content_Types].xml", "_rels/.rels", "xl/workbook.xml", "xl/_rels/workbook.xml.rels"];
    let mut critical = std::collections::HashMap::new();
    for part in CRITICAL_XML {
        anyhow::ensure!(zip.index_for_name(part).is_some(), "保存产物缺少必需部件 {part}");
        let body = read_zip_text(&mut zip,part)?;
        check_single_root(part,&body)?;
        critical.insert(part,body);
    }
    use crate::fixups::TYPES_NS;
    let types = crate::fixups::types_document(&critical["[Content_Types].xml"])?;
    let declarations = types.root_element();
    let mut worksheets = std::collections::HashSet::new();
    let mut declared_sheets = std::collections::HashSet::new();
    let mut folded = None;
    for entry in declarations.children().filter(|n| n.has_tag_name((TYPES_NS, "Override"))) {
        let part = entry.unqualified_attr("PartName").and_then(|p| p.strip_prefix('/'))
            .filter(|p| !p.is_empty()).context("工作簿部件声明缺少有效 PartName")?;
        // 普通工作簿只查 ZIP 自带索引。大小写或 URI 转义不同才建立兼容索引。
        if zip.index_for_name(part).is_none() {
            let names = folded.get_or_insert_with(|| (0..zip.len())
                .filter_map(|i| zip.name_for_index(i)?.ok().map(|n| n.trim_start_matches('/').to_ascii_lowercase()))
                .collect());
            anyhow::ensure!(crate::fixups::contains_declared_part(names, part),
                "[Content_Types].xml 声明了不存在的部件 /{part}");
        }
        if entry.unqualified_attr("ContentType") == Some("application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml") {
            worksheets.insert(part.to_owned());
            declared_sheets.insert(part.to_ascii_lowercase());
        }
    }
    let links = crate::package_rels::parse(&critical["xl/_rels/workbook.xml.rels"])?;
    for rel in &links {
        if rel.is("worksheet") && let Some(part) = rel.part(crate::package_rels::WORKBOOK) {
            worksheets.insert(part);
        }
    }
    let mut seen_critical = std::collections::HashSet::new();
    let mut untrusted_other: Vec<(usize, String, u64)> = Vec::new();
    let mut inline_drain_buf: Option<Vec<u8>> = None;
    for i in 0..zip.len() {
        let name = zip
            .name_for_index(i)
            .with_context(|| format!("读取保存产物第 {i} 个条目名失败"))??
            .into_owned();
        if critical.contains_key(name.as_str()) {
            anyhow::ensure!(seen_critical.insert(name.clone()), "保存产物关键部件重复：{name}");
            continue;
        }
        if let Some(trusted_map) = trusted {
            if let Some(&want_sig) = trusted_map.get(&name) {
                let raw = zip
                    .by_index_raw(i)
                    .with_context(|| format!("读取保存产物第 {i} 个条目头失败"))?;
                let stored_image = raw.compression() == zip::CompressionMethod::Stored
                    && (name.starts_with("xl/media/")
                        || crate::patch::is_precompressed_part(&name));
                if stored_image {
                    anyhow::ensure!(
                        (raw.crc32(), raw.size()) == want_sig
                            && raw.size() == raw.compressed_size(),
                        "保存产物条目信息不符：{name}"
                    );
                    if let Some(checks) = media.as_deref_mut() {
                        let start = raw
                            .data_start()
                            .with_context(|| format!("找不到保存产物条目：{name}"))?;
                        let end = start
                            .checked_add(raw.size())
                            .context("保存产物条目位置超出范围")?;
                        if start != end {
                            checks.remaining.push(StoredImage {
                                name,
                                start,
                                end,
                                expected: want_sig.0,
                            });
                            continue;
                        }
                    }
                    // Without a subsequent retain pass, drain and verify the entry below.
                } else if (raw.crc32(), raw.size()) == want_sig
                    && (raw.size() == 0 || raw.compressed_size() > 0)
                {
                    continue;
                }
            }
        }
        if worksheets.contains(&name) {
            let mut e = zip
                .by_index(i)
                .with_context(|| format!("读取保存产物第 {i} 个条目失败"))?;
            delta::stream::xml_input_as_is(&mut e, &name, |source| {
                check_xml_reader(
                    &name,
                    std::io::BufReader::with_capacity(128 * 1024, source),
                    Some("worksheet"),
                )?;
                Ok(true)
            })
            .with_context(|| format!("保存产物条目损坏：{name}"))?;
        } else if parallel_path.is_some() {
            let sz = zip
                .by_index_raw(i)
                .with_context(|| format!("读取保存产物第 {i} 个条目头失败"))?
                .size();
            untrusted_other.push((i, name, sz));
        } else {
            let mut e = zip
                .by_index(i)
                .with_context(|| format!("读取保存产物第 {i} 个条目失败"))?;
            let buf = inline_drain_buf.get_or_insert_with(|| vec![0u8; 256 * 1024]);
            drain_zip_entry_checked(&mut e, buf)
                .with_context(|| format!("保存产物条目损坏：{name}"))?;
        }
    }
    if let Some(checks) = media {
        checks
            .remaining
            .sort_unstable_by_key(|image| std::cmp::Reverse(image.start));
        anyhow::ensure!(
            checks.remaining.windows(2).all(|w| w[1].end <= w[0].start),
            "保存产物中存在重叠的媒体条目"
        );
    }
    if !untrusted_other.is_empty() {
        let total_bytes: u64 = untrusted_other.iter().map(|(_, _, sz)| *sz).sum();
        let threads = if parallel_path.is_some()
            && untrusted_other.len() >= 4
            && total_bytes >= 4 * 1024 * 1024
        {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1)
                .clamp(1, 8)
                .min(untrusted_other.len())
        } else {
            1
        };
        if let Some(path) = parallel_path
            && threads > 1
        {
            let next_pos = std::sync::atomic::AtomicUsize::new(0);
            let failed = std::sync::atomic::AtomicBool::new(false);
            let first_err: std::sync::Mutex<Option<anyhow::Error>> = std::sync::Mutex::new(None);
            let items = &untrusted_other;
            std::thread::scope(|scope| {
                for _ in 0..threads {
                    scope.spawn(|| {
                        let file = match std::fs::File::open(path) {
                            Ok(f) => f,
                            Err(err) => {
                                failed.store(true, std::sync::atomic::Ordering::Release);
                                let mut g = first_err.lock().unwrap_or_else(|e| e.into_inner());
                                if g.is_none() {
                                    *g = Some(anyhow::Error::new(err).context("打开保存产物失败"));
                                }
                                return;
                            }
                        };
                        let mut wzip = match zip::ZipArchive::new(
                            std::io::BufReader::with_capacity(64 * 1024, file),
                        ) {
                            Ok(z) => z,
                            Err(err) => {
                                failed.store(true, std::sync::atomic::Ordering::Release);
                                let mut g = first_err.lock().unwrap_or_else(|e| e.into_inner());
                                if g.is_none() {
                                    *g = Some(anyhow::Error::new(err).context("打开保存产物 ZIP 失败"));
                                }
                                return;
                            }
                        };
                        let mut buf = vec![0u8; 256 * 1024];
                        loop {
                            if failed.load(std::sync::atomic::Ordering::Acquire) {
                                break;
                            }
                            let pos = next_pos.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            let Some((entry_idx, name, _)) = items.get(pos) else {
                                break;
                            };
                            let res = wzip
                                .by_index(*entry_idx)
                                .with_context(|| format!("读取保存产物第 {entry_idx} 个条目失败"))
                                .and_then(|mut e| {
                                    drain_zip_entry_checked(&mut e, &mut buf)
                                        .with_context(|| format!("保存产物条目损坏：{name}"))
                                });
                            if let Err(err) = res {
                                failed.store(true, std::sync::atomic::Ordering::Release);
                                let mut g = first_err.lock().unwrap_or_else(|e| e.into_inner());
                                if g.is_none() {
                                    *g = Some(err);
                                }
                                break;
                            }
                        }
                    });
                }
            });
            if let Some(err) = first_err.into_inner().unwrap_or_else(|e| e.into_inner()) {
                return Err(err);
            }
        } else {
            verify_untrusted_sequential(&mut zip, &untrusted_other)?;
        }
    }
    // 必需结构：Content-Types 至少要有 workbook 与 worksheet 的类型；
    // workbook.xml 至少要有一个 <sheet> 且带 name/r:id —— 空 XML、多根、只有壳子都要拦。
    anyhow::ensure!(workbook_main_declared(declarations),
        "[Content_Types].xml 里没有工作簿主部件（/xl/workbook.xml）的类型声明");
    let book = roxmltree::Document::parse(&critical["xl/workbook.xml"])?;
    let parent = crate::xml_scope::sheet_list(&book)?;
    let mut by_id = std::collections::HashMap::with_capacity(links.len());
    for link in &links {
        by_id
            .entry(link.id.as_str())
            .and_modify(|slot| *slot = None)
            .or_insert(Some(link));
    }
    let mut bound_sheets = std::collections::HashSet::new();
    let default_sheet = declarations.children().any(|n| n.has_tag_name((TYPES_NS, "Default"))
        && n.unqualified_attr("Extension").is_some_and(|e| e.eq_ignore_ascii_case("xml"))
        && n.unqualified_attr("ContentType") == Some("application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"));
    let mut sheets = 0;
    for node in crate::xml_scope::sheet_nodes(parent) {
        let name = node
            .unqualified_attr("name")
            .filter(|s| !s.is_empty())
            .context("工作表缺少名称")?;
        let rel = crate::xml_scope::sheet_rid(node)
            .and_then(|id| by_id.get(id).copied().flatten())
            .filter(|r| !r.external)
            .with_context(|| format!("工作表 {name} 缺少有效的内部关系 id"))?;
        if rel.is("worksheet") {
            anyhow::ensure!(
                rel.kind
                    .rsplit_once('/')
                    .is_some_and(|(ns, _)| crate::xml_scope::is_office_rels_ns(ns)),
                "工作表 {name} 的关系类型无效"
            );
            let part = rel
                .part(crate::package_rels::WORKBOOK)
                .context("工作表关系缺少部件目标")?;
            anyhow::ensure!(
                bound_sheets.insert(part.to_ascii_lowercase()),
                "工作表 {name} 与另一张工作表共用同一部件 {part}"
            );
            anyhow::ensure!(
                default_sheet || crate::fixups::contains_declared_part(&declared_sheets, &part),
                "工作表 {name} 的部件 {part} 缺少工作表类型声明"
            );
        } else {
            anyhow::ensure!(["chartsheet", "dialogsheet", "macrosheet", "intlmacrosheet", "xlMacrosheet", "xlIntlMacrosheet"]
                .iter().any(|kind| rel.is(kind)), "工作表 {name} 的关系指向非工作表部件");
        }
        sheets += 1;
    }
    anyhow::ensure!(sheets != 0, "workbook.xml 里没有任何 <sheet>");
    for target in links.into_iter().filter(|rel| !rel.external).map(|rel| rel.target) {
        if target.starts_with("http://") || target.starts_with("https://") || target.starts_with("mailto:") {
            continue;
        }
        // 关系目标相对 xl/workbook.xml 解析：'/xl/...' 是包内绝对路径，'../' 要真的向上走，
        // 不能像以前那样遇到 '../' 直接跳过（等于漏检）。
        let Some(resolved) = resolve_part("xl", &target) else {
            anyhow::bail!("workbook.xml.rels 的目标越出包根：{target}");
        };
        if zip.index_for_name(&resolved).is_none() {
            anyhow::bail!("workbook.xml.rels 指向不存在的部件 {target}（解析为 {resolved}）");
        }
    }
    Ok(())
}

/// 把一个关系目标解析成包内路径。`base` 是引用方所在目录（如 "xl"）。
fn resolve_part(base: &str, target: &str) -> Option<String> {
    let target = target.split('#').next().unwrap_or(target);
    let mut segs: Vec<&str> = if target.starts_with('/') {
        Vec::new()
    } else {
        base.split('/').filter(|s| !s.is_empty()).collect()
    };
    for seg in target.trim_start_matches('/').split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                segs.pop()?;
            }
            other => segs.push(other),
        }
    }
    Some(segs.join("/"))
}

/// Fast check whether a valid UTF-8 byte slice contains any character forbidden by XML 1.0 `Char`:
/// control bytes `< 0x20` other than `\t`/`\n`/`\r`, or UTF-8 encodings of `U+FFFE`/`U+FFFF`
/// (`0xEF 0xBF 0xBE` / `0xEF 0xBF 0xBF`).
#[inline]
pub(crate) fn has_illegal_xml_utf8(bytes: &[u8]) -> bool {
    #[inline(always)]
    fn is_illegal_at(bytes: &[u8], idx: usize) -> bool {
        let b = bytes[idx];
        if b < 0x20 {
            return !matches!(b, b'\t' | b'\n' | b'\r');
        }
        b == 0xEF
            && idx + 2 < bytes.len()
            && bytes[idx + 1] == 0xBF
            && (bytes[idx + 2] == 0xBE || bytes[idx + 2] == 0xBF)
    }

    let len = bytes.len();
    let mut i = 0usize;
    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::x86_64::*;
        let ptr = bytes.as_ptr();
        if len >= 16 {
            let v20 = unsafe { _mm_set1_epi8(0x20) };
            let vzero = unsafe { _mm_setzero_si128() };
            let vef = unsafe { _mm_set1_epi8(0xEF_u8 as i8) };
            while i + 16 <= len {
                let chunk = unsafe { _mm_loadu_si128(ptr.add(i) as *const __m128i) };
                let ge20 = unsafe { _mm_cmpeq_epi8(_mm_subs_epu8(v20, chunk), vzero) };
                let lt20_mask = (!(unsafe { _mm_movemask_epi8(ge20) } as u32)) & 0xFFFF;
                let ef_mask = unsafe { _mm_movemask_epi8(_mm_cmpeq_epi8(chunk, vef)) } as u32;
                let mut hit = lt20_mask | ef_mask;
                while hit != 0 {
                    let tz = hit.trailing_zeros() as usize;
                    hit &= hit - 1;
                    if is_illegal_at(bytes, i + tz) {
                        return true;
                    }
                }
                i += 16;
            }
        }
    }
    while i < len {
        if is_illegal_at(bytes, i) {
            return true;
        }
        i += 1;
    }
    false
}

#[inline]
pub(crate) fn is_legal_xml_char_codepoint(cp: u32) -> bool {
    matches!(cp, 0x09 | 0x0A | 0x0D | 0x20..=0xD7FF | 0xE000..=0xFFFD | 0x10000..=0x10FFFF)
}

fn valid_xml_reference(entity: &str) -> bool {
    match entity {
        "amp" | "lt" | "gt" | "apos" | "quot" => true,
        _ => {
            let Some(digits) = entity.strip_prefix('#') else {
                return false;
            };
            let (digits, base) = digits.strip_prefix('x').map_or((digits, 10), |d| (d, 16));
            !digits.starts_with('+')
                && u32::from_str_radix(digits, base).is_ok_and(is_legal_xml_char_codepoint)
        }
    }
}

fn check_attr_char_refs(part: &str, raw_value: &str) -> Result<()> {
    let mut rest = raw_value;
    while let Some((_, after)) = rest.split_once('&') {
        let (name, tail) = after
            .split_once(';')
            .with_context(|| format!("{part} 包含未闭合的 XML 引用"))?;
        anyhow::ensure!(
            valid_xml_reference(name),
            "{part} 包含无效 XML 引用 &{name};"
        );
        rest = tail;
    }
    Ok(())
}

struct XmlCharBufReader<R> {
    inner: R,
    validated_len: usize,
    utf8_tail: [u8; 4],
    utf8_tail_len: usize,
}

impl<R> XmlCharBufReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            validated_len: 0,
            utf8_tail: [0; 4],
            utf8_tail_len: 0,
        }
    }

    fn has_pending_utf8(&self) -> bool {
        self.utf8_tail_len != 0
    }

    fn validate_chunk(&mut self, mut bytes: &[u8]) -> std::io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        let illegal_err = || {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "包含 XML 1.0 非法控制字符或非字符",
            )
        };
        let utf8_err = || {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "包含无效 UTF-8 字节序列")
        };
        if self.utf8_tail_len > 0 {
            let need = (4 - self.utf8_tail_len).min(bytes.len());
            self.utf8_tail[self.utf8_tail_len..self.utf8_tail_len + need]
                .copy_from_slice(&bytes[..need]);
            let combined_len = self.utf8_tail_len + need;
            match std::str::from_utf8(&self.utf8_tail[..combined_len]) {
                Ok(s) => {
                    if has_illegal_xml_utf8(s.as_bytes()) {
                        return Err(illegal_err());
                    }
                    self.utf8_tail_len = 0;
                    bytes = &bytes[need..];
                }
                Err(e) => {
                    let valid = e.valid_up_to();
                    if valid >= self.utf8_tail_len {
                        if has_illegal_xml_utf8(&self.utf8_tail[..valid]) {
                            return Err(illegal_err());
                        }
                        let used = valid - self.utf8_tail_len;
                        self.utf8_tail_len = 0;
                        bytes = &bytes[used..];
                    } else if e.error_len().is_some() {
                        return Err(utf8_err());
                    } else {
                        self.utf8_tail_len = combined_len;
                        return Ok(());
                    }
                }
            }
        }
        match std::str::from_utf8(bytes) {
            Ok(s) => {
                if has_illegal_xml_utf8(s.as_bytes()) {
                    return Err(illegal_err());
                }
            }
            Err(e) => {
                if e.error_len().is_some() {
                    return Err(utf8_err());
                }
                let valid = e.valid_up_to();
                if has_illegal_xml_utf8(&bytes[..valid]) {
                    return Err(illegal_err());
                }
                let rem = &bytes[valid..];
                self.utf8_tail[..rem.len()].copy_from_slice(rem);
                self.utf8_tail_len = rem.len();
            }
        }
        Ok(())
    }
}

impl<R: std::io::BufRead> std::io::Read for XmlCharBufReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let avail = std::io::BufRead::fill_buf(self)?;
        let n = avail.len().min(buf.len());
        buf[..n].copy_from_slice(&avail[..n]);
        std::io::BufRead::consume(self, n);
        Ok(n)
    }
}

impl<R: std::io::BufRead> std::io::BufRead for XmlCharBufReader<R> {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        let buf = self.inner.fill_buf()?;
        if buf.len() > self.validated_len {
            let tail = &buf[self.validated_len..];
            // Validate newly buffered bytes without copying.
            let mut copy_tail = self.utf8_tail;
            let mut tail_len = self.utf8_tail_len;
            // Temporarily decouple borrow of `self.inner` from `&mut self` state update.
            let mut validator = XmlCharBufReader {
                inner: (),
                validated_len: 0,
                utf8_tail: copy_tail,
                utf8_tail_len: tail_len,
            };
            validator.validate_chunk(tail)?;
            copy_tail = validator.utf8_tail;
            tail_len = validator.utf8_tail_len;
            self.utf8_tail = copy_tail;
            self.utf8_tail_len = tail_len;
            self.validated_len = buf.len();
        } else if buf.is_empty() && self.utf8_tail_len != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "流末尾存在截断的 UTF-8 字节序列",
            ));
        }
        Ok(buf)
    }

    fn consume(&mut self, amt: usize) {
        self.inner.consume(amt);
        self.validated_len = self.validated_len.saturating_sub(amt);
    }
}

/// XML 必须「有且只有一个根元素」，根之后不允许再出现元素或非空白文本。
/// 自闭合根（`<a/>`）也算根；根后再来一个 `<extra/>` 或第二段文本都要拒。
fn check_single_root(part: &str, body: &str) -> Result<()> {
    check_xml_reader(part,body.as_bytes(),None)
}

fn check_xml_reader(part: &str, input: impl std::io::BufRead, expected: Option<&str>) -> Result<()> {
    let mut reader = quick_xml::Reader::from_reader(XmlCharBufReader::new(input));
    let mut buffer = Vec::new();
    reader.config_mut().check_end_names = true;
    let mut depth: i32 = 0;
    let mut roots = 0;
    let mut closed = false;
    loop {
        buffer.clear();
        match reader.read_event_into(&mut buffer) {
            Ok(quick_xml::events::Event::Start(ref tag)) => {
                for attr in tag.attributes() {
                    let attr = attr.with_context(|| format!("{part}: invalid attribute"))?;
                    if attr.value.contains('&') {
                        check_attr_char_refs(part, attr.value.as_ref())?;
                    }
                }
                if closed {
                    anyhow::bail!("{part} 在根元素之后又出现了元素（多个根）");
                }
                if depth == 0 {
                    anyhow::ensure!(expected.is_none_or(|n| n == tag.local_name().as_ref()),"{part}: wrong root element");
                    roots += 1;
                }
                depth += 1;
            }
            Ok(quick_xml::events::Event::Empty(ref tag)) => {
                for attr in tag.attributes() {
                    let attr = attr.with_context(|| format!("{part}: invalid attribute"))?;
                    if attr.value.contains('&') {
                        check_attr_char_refs(part, attr.value.as_ref())?;
                    }
                }
                if closed {
                    anyhow::bail!("{part} 在根元素之后又出现了元素（多个根）");
                }
                // 自闭合元素既不进也不出栈；在顶层时它自己就是一个根。
                if depth == 0 {
                    anyhow::ensure!(expected.is_none_or(|n| n == tag.local_name().as_ref()),"{part}: wrong root element");
                    roots += 1;
                    closed = true;
                }
            }
            Ok(quick_xml::events::Event::End(_)) => {
                depth -= 1;
                if depth == 0 {
                    closed = true;
                }
            }
            Ok(quick_xml::events::Event::Text(t)) => {
                // 根外（根之前 depth==0 且还没闭合，或根之后）只要是非空白文本就非法：
                // `text<a/>` 这种「根前面挂了内容」不能因为 closed 还是 false 就放过。
                if depth == 0 && !t.as_ref().chars().all(|c| c.is_whitespace()) {
                    anyhow::bail!("{part} 在根元素之外还有文本内容");
                }
            }
            Ok(quick_xml::events::Event::CData(c)) => {
                if depth == 0 && !c.as_ref().chars().all(|ch| ch.is_whitespace()) {
                    anyhow::bail!("{part} 在根元素之外还有 CDATA 内容");
                }
            }
            Ok(quick_xml::events::Event::GeneralRef(ref r)) => {
                anyhow::ensure!(
                    depth > 0 && valid_xml_reference(r.as_ref()),
                    "{part} 包含无效或不在根元素内的 XML 引用"
                );
            }
            Ok(quick_xml::events::Event::Eof) => break,
            Ok(_) => {}
            Err(e) => anyhow::bail!("保存产物里的 {part} 不是良构 XML：{e}"),
        }
        if depth < 0 {
            anyhow::bail!("保存产物里的 {part} 结束标签多于开始标签");
        }
    }
    if reader.get_ref().has_pending_utf8() {
        anyhow::bail!("保存产物里的 {part} 包含截断的 UTF-8 字节序列");
    }
    if roots == 0 {
        anyhow::bail!("保存产物里的 {part} 没有任何根元素（空文件？）");
    }
    if roots > 1 {
        anyhow::bail!("保存产物里的 {part} 有 {roots} 个根元素");
    }
    if depth != 0 {
        anyhow::bail!("保存产物里的 {part} 有 {depth} 个标签没闭合（产物被截断）");
    }
    if !closed {
        anyhow::bail!("保存产物里的 {part} 根元素没有闭合");
    }
    Ok(())
}

#[cfg(test)]
mod gate_tests {
    use super::check_single_root;

    // A fast positive cannot contradict full validation.
    #[test]
    fn lexical_checks_243_244_do_not_certify_mismatched_names_or_unresolved_references() {
        use super::{check_xml_reader, fresh::XmlCheckState};
        let ns = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
        let head = format!(r#"<p:worksheet xmlns:p="{ns}" xmlns:s="{ns}">"#);
        for (name, left, content, right, legal) in [
            ("ordinary", "", "<p:sheetData/>", "", true),
            (
                "aliases",
                "",
                "<s:sheetData/><p:extLst></p:extLst>",
                "",
                true,
            ),
            (
                "mismatch",
                "",
                "<s:sheetData/><p:extLst></s:extLst>",
                "",
                false,
            ),
            ("before", "&amp;", "<p:sheetData/>", "", false),
            ("after", "", "<p:sheetData/>", "&#65;", false),
            (
                "unbound",
                "",
                "<p:sheetData>&Unbound;</p:sheetData>",
                "",
                false,
            ),
            (
                "text",
                "",
                "<p:sheetData>&amp;&#65;</p:sheetData>",
                "",
                true,
            ),
            (
                "literal",
                "",
                "<p:sheetData><![CDATA[</s:extLst>&NotAReference;]]></p:sheetData>",
                "",
                true,
            ),
        ] {
            let xml = format!("{left}{head}{content}</p:worksheet>{right}");
            assert_eq!(
                roxmltree::Document::parse(&xml).is_ok(),
                legal,
                "fixture {name}"
            );
            let full = check_xml_reader("sheet1.xml", xml.as_bytes(), Some("worksheet")).is_ok();
            assert_eq!(full, legal, "full {name}");
            for cut in 0..=xml.len() {
                let mut quick = XmlCheckState::new_document();
                quick.feed(&xml.as_bytes()[..cut]);
                quick.feed(&xml.as_bytes()[cut..]);
                let certified = quick.finish_document(Some("worksheet"));
                if name == "ordinary" {
                    assert!(certified, "ordinary fast path lost at {cut}");
                }
                if certified {
                    assert!(full, "fast accepted {name}, split at {cut}");
                }
            }
        }
    }

    #[test]
    fn package_238_checks_each_worksheet_binding_even_with_the_same_sheet_count() {
        use super::{save_atomic, verify_saved_package};
        use crate::{Sheet, Workbook, fixups::read_part_file, patch::append_entry};
        let temp = tempfile::tempdir().unwrap();
        let p = temp.path().join("two.xlsx");
        let mut w = Workbook::new_blank();
        w.sheets[0].name = "One".into();
        w.sheets.push(Sheet::new("Two"));
        save_atomic(&p, &w).unwrap();
        verify_saved_package(&p).unwrap();
        let wb = "xl/workbook.xml";
        let original = String::from_utf8(read_part_file(&p, wb).unwrap()).unwrap();
        let doc = roxmltree::Document::parse(&original).unwrap();
        let rel = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
        let ns = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
        let entries: Vec<_> = doc
            .descendants()
            .filter(|s| s.has_tag_name((ns, "sheet")))
            .collect();
        assert_eq!(entries.len(), 2);
        let first_id = entries[0].attribute((rel, "id")).unwrap();
        let second_id = entries[1].attribute_node((rel, "id")).unwrap();
        assert_ne!(first_id, second_id.value());
        for which in ["reorder", "missing", "reuse"] {
            let mut candidate = original.clone();
            if which == "reorder" {
                let (l, r) = (entries[0].range(), entries[1].range());
                let reversed = format!(
                    "{}{}{}",
                    &original[r.clone()],
                    &original[l.end..r.start],
                    &original[l.clone()]
                );
                candidate.replace_range(l.start..r.end, &reversed);
            } else {
                candidate.replace_range(
                    second_id.range_value(),
                    if which == "missing" {
                        "rIdMissing"
                    } else {
                        first_id
                    },
                );
            }
            roxmltree::Document::parse(&candidate).unwrap();
            append_entry(&p, wb, candidate.as_bytes()).unwrap();
            let result = verify_saved_package(&p);
            assert_eq!(result.is_ok(), which == "reorder", "{which}: {result:?}");
        }
        append_entry(&p, wb, original.as_bytes()).unwrap();
        let rp = "xl/_rels/workbook.xml.rels";
        let clean = String::from_utf8(read_part_file(&p, rp).unwrap()).unwrap();
        let rels = roxmltree::Document::parse(&clean).unwrap();
        let pkg = "http://schemas.openxmlformats.org/package/2006/relationships";
        let rows = rels
            .root_element()
            .children()
            .filter(|s| {
                s.has_tag_name((pkg, "Relationship"))
                    && s.attributes().any(|a| {
                        a.namespace().is_none()
                            && a.name() == "Type"
                            && a.value() == format!("{rel}/worksheet")
                    })
            })
            .collect::<Vec<_>>();
        let target = |id: &str| {
            let row = rows
                .iter()
                .copied()
                .find(|s| {
                    s.attributes()
                        .any(|a| a.namespace().is_none() && a.name() == "Id" && a.value() == id)
                })
                .unwrap();
            row.attributes()
                .find(|a| a.namespace().is_none() && a.name() == "Target")
                .unwrap()
        };
        let one = target(first_id);
        let two = target(second_id.value());
        assert_ne!(one.value(), two.value());
        assert_eq!(rows.len(), 2);
        for (kind, path, ok) in [
            ("absent", "worksheets/Missing.xml", false),
            ("alias", one.value(), false),
            ("restored", two.value(), true),
        ] {
            let mut candidate = clean.clone();
            candidate.replace_range(two.range_value(), path);
            append_entry(&p, rp, candidate.as_bytes()).unwrap();
            let result = verify_saved_package(&p);
            assert_eq!(result.is_ok(), ok, "{kind}: {result:?}");
        }
    }

    #[test]
    fn speculative_243_requires_exact_names_across_fragment_boundaries() {
        use super::{check_xml_reader, fresh::XmlCheckState};
        let ns = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
        let head = format!(r#"<worksheet xmlns="{ns}" xmlns:s="{ns}"><sheetData>"#);
        for (middle, tail, legal) in [
            ("<row><c/></row>", "</sheetData></worksheet>", true),
            ("<row><c/></s:row>", "</sheetData></worksheet>", false),
            ("<row><c/>", "</s:row></sheetData></worksheet>", false),
            ("<row></row>", "</s:sheetData></worksheet>", false),
        ] {
            let mut full = XmlCheckState::new_document();
            full.feed(head.as_bytes());
            let mut chunk = XmlCheckState::new_fragment();
            chunk.feed(middle.as_bytes());
            let combined = full.merge_speculative(&chunk);
            full.feed(tail.as_bytes());
            let fast = combined && full.finish_document(Some("worksheet"));
            let xml = format!("{head}{middle}{tail}");
            let fallback = check_xml_reader("sheet1.xml", xml.as_bytes(), Some("worksheet")).is_ok();
            assert_eq!(fallback, legal);
            if legal {
                assert!(fast, "balanced simple row should stay fast");
            } else {
                assert!(!fast, "{middle}/{tail} cannot be certified as well-formed");
            }
        }
    }

    #[test]
    fn accepts_a_single_root_of_every_shape() {
        for body in ["<a></a>", "<a/>", "<a><b/></a>", "  <a>t</a>  ", "<a></a><!--c-->", "<?xml version=\"1.0\"?><a/>"] {
            check_single_root("p", body).unwrap_or_else(|e| panic!("应通过 {body}: {e}"));
        }
    }

    #[test]
    fn rejects_empty_multi_root_and_trailing_content() {
        for body in ["", "   ", "<a>", "<a></a><b></b>", "<a/><b/>", "<a></a>text", "<a></a><extra/>", "<a></a><![CDATA[x]]>", "</a>"] {
            assert!(check_single_root("p", body).is_err(), "必须拒绝 {body:?}");
        }
    }

    #[test]
    fn rejects_content_before_the_root_too() {
        // 根**之前**挂内容同样不是良构文档；旧实现只在 closed 之后检查，这四种会漏过。
        for body in [
            "text<a/>",
            "text<a></a>",
            "<![CDATA[x]]><a/>",
            "  x  <a/>",
            "<a/><b>",
        ] {
            assert!(check_single_root("p", body).is_err(), "根外内容必须拒绝 {body:?}");
        }
        // 空白与注释在根外是合法的
        for body in ["\n  <a/>\n", "<!--c--><a/>", "<?xml version=\"1.0\"?>\n<a></a>\n"] {
            check_single_root("p", body).unwrap_or_else(|e| panic!("应通过 {body:?}: {e}"));
        }
    }

    #[test]
    fn text_inside_the_root_is_fine() {
        for body in ["<a>text</a>", "<a><![CDATA[x]]></a>", "<a> <b>t</b> </a>"] {
            check_single_root("p", body).unwrap_or_else(|e| panic!("根内文本应通过 {body:?}: {e}"));
        }
    }

    #[test]
    fn h3_check_xml_reader_rejects_illegal_xml10_chars_and_char_refs() {
        use super::check_xml_reader;

        // Raw illegal XML 1.0 chars in text, attributes, comments, and >16B SSE2 paths.
        let padding = "0123456789abcdef0123456789abcdef";
        for bad in [
            format!("<a>{padding}\x00ok</a>"),
            format!("<a>{padding}\x08ok</a>"),
            format!("<a>{padding}\x0Bok</a>"),
            format!("<a>{padding}\x0Cok</a>"),
            format!("<a>{padding}\x1Fok</a>"),
            format!("<a attr=\"x\x0By\"/>"),
            format!("<a><!-- comment \x0C --></a>"),
            format!("<a>{padding}\u{FFFE}</a>"),
            format!("<a>{padding}\u{FFFF}</a>"),
        ] {
            assert!(
                check_single_root("sheet1.xml", &bad).is_err(),
                "must reject raw illegal XML 1.0 char in {bad:?}"
            );
            // Also verify streaming chunk boundaries (2-byte chunks split 3-byte U+FFFE/U+FFFF).
            let tiny = std::io::BufReader::with_capacity(2, bad.as_bytes());
            assert!(
                check_xml_reader("sheet1.xml", tiny, Some("a")).is_err(),
                "must reject chunk-split illegal XML 1.0 char in {bad:?}"
            );
        }

        // Illegal numeric character references in text and attributes.
        for bad_ref in [
            "<a>&#0;</a>",
            "<a>&#11;</a>",
            "<a>&#x0B;</a>",
            "<a>&#x0C;</a>",
            "<a>&#xFFFE;</a>",
            "<a>&#xFFFF;</a>",
            "<a>&#xD800;</a>",
            "<a v=\"ok&#x0B;bad\"/>",
            "<a v=\"ok&#12;bad\"/>",
        ] {
            assert!(
                check_single_root("sheet1.xml", bad_ref).is_err(),
                "must reject illegal numeric char ref {bad_ref:?}"
            );
        }

        // Valid UTF-8 CJK, BOM, \t/\n/\r, and legal char refs MUST pass (including split multi-byte chunks).
        let ok = "\u{feff}<?xml version=\"1.0\" encoding=\"UTF-8\"?>\r\n<worksheet a=\"\t\n\r&#9;&#10;&#13;&#x4E2D;\">财务报表&#10;正常\t\r\n</worksheet>";
        check_single_root("sheet1.xml", ok).expect("valid XML with CJK/whitespace/legal refs must pass");
        let split_bom = std::io::BufReader::with_capacity(4, ok.as_bytes());
        check_xml_reader("sheet1.xml", split_bom, Some("worksheet"))
            .expect("chunk-split valid UTF-8 CJK XML with BOM must pass");
        let ok_no_bom = ok.trim_start_matches('\u{feff}');
        let tiny_ok = std::io::BufReader::with_capacity(2, ok_no_bom.as_bytes());
        check_xml_reader("sheet1.xml", tiny_ok, Some("worksheet"))
            .expect("2-byte chunk-split valid UTF-8 CJK XML must pass");
    }

    #[test]
    fn workbook_main_content_type_accepts_default_xml_and_respects_override_precedence() {
        use super::override_is_workbook_main;

        // 标准 Override 声明
        assert!(override_is_workbook_main(
            r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
                <Default Extension="xml" ContentType="application/xml"/>
                <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
            </Types>"#
        ));
        // 合法 OPC：由 Default Extension="xml" 声明 sheet.main+xml，未另写 Override
        assert!(override_is_workbook_main(
            r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
                <Default Extension="xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
                <Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
            </Types>"#
        ));
        // 若存在显式 Override 覆盖为非 main+xml，Override 优先级高于 Default，仍应拒绝
        assert!(!override_is_workbook_main(
            r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
                <Default Extension="xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
                <Override PartName="/xl/workbook.xml" ContentType="application/xml"/>
            </Types>"#
        ));
        // 无主部件声明则拒绝
        assert!(!override_is_workbook_main(
            r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
                <Default Extension="xml" ContentType="application/xml"/>
            </Types>"#
        ));
    }
}

/// Borrow ordinary UTF-8 and transcode only worksheets which actually use UTF-16.
pub(crate) fn patch_xml_text<'a>(bytes: &'a [u8], part: &str) -> Result<std::borrow::Cow<'a,str>> {
    if sheets::utf16_encoding(bytes).is_some() {
        Ok(sheets::decode_xml_part(bytes.to_owned(),part)?.into())
    } else {
        Ok(match crate::xml_legal::clean(bytes) {
            std::borrow::Cow::Borrowed(bytes) => std::str::from_utf8(bytes)
                .with_context(|| format!("invalid XML encoding in {part}"))?
                .into(),
            std::borrow::Cow::Owned(bytes) => String::from_utf8(bytes)
                .with_context(|| format!("invalid XML encoding in {part}"))?
                .into(),
        })
    }
}

/// Decode a capped header prefix of an XML part (UTF-8 or UTF-16LE/BE), trimming any code point
/// or UTF-16 surrogate pair split across the prefix read cap.
pub(crate) fn patch_xml_prefix<'a>(bytes: &'a [u8], part: &str) -> Option<std::borrow::Cow<'a, str>> {
    if let Some(enc) = sheets::utf16_encoding(bytes) {
        let mut end = bytes.len() & !1;
        if end >= 2 {
            let last_u16 = if std::ptr::eq(enc, encoding_rs::UTF_16LE) {
                u16::from_le_bytes([bytes[end - 2], bytes[end - 1]])
            } else {
                u16::from_be_bytes([bytes[end - 2], bytes[end - 1]])
            };
            if (0xD800..=0xDBFF).contains(&last_u16) {
                end -= 2;
            }
        }
        return patch_xml_text(&bytes[..end], part).ok();
    }
    match std::str::from_utf8(bytes) {
        Ok(s) => Some(std::borrow::Cow::Borrowed(s)),
        Err(e) if e.error_len().is_none() => std::str::from_utf8(&bytes[..e.valid_up_to()])
            .ok()
            .map(std::borrow::Cow::Borrowed),
        Err(_) => None,
    }
}

pub(crate) fn read_zip_text<R: std::io::Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    name: &str,
) -> Result<String> {
    sheets::xml_part(zip, name).with_context(|| format!("读取 {name} 失败"))
}

fn workbook_main_declared(root: roxmltree::Node<'_, '_>) -> bool {
    use crate::fixups::TYPES_NS;
    let explicit = root.children().find(|n| n.has_tag_name((TYPES_NS, "Override"))
        && n.unqualified_attr("PartName").is_some_and(|p| p.eq_ignore_ascii_case("/xl/workbook.xml")));
    let declaration = explicit.or_else(|| root.children().find(|n| n.has_tag_name((TYPES_NS, "Default"))
        && n.unqualified_attr("Extension").is_some_and(|e| e.eq_ignore_ascii_case("xml"))));
    declaration.and_then(|n| n.unqualified_attr("ContentType")).is_some_and(|ct| ct.ends_with("main+xml"))
}

#[cfg(test)]
fn override_is_workbook_main(xml: &str) -> bool {
    crate::fixups::types_document(xml).is_ok_and(|doc| workbook_main_declared(doc.root_element()))
}

/// 验收专用故障注入：`SC_CORRUPT_TMP=truncate|drop-part|drop-sheet|corrupt-xml`
/// 让「写步骤成功但产物已损坏」可复现；未设置时完全不改变行为。
fn corrupt_tmp_for_test(path: &Path) {
    let Ok(mode) = std::env::var("SC_CORRUPT_TMP") else { return };
    match mode.as_str() {
        "truncate" => {
            if let Ok(f) = std::fs::OpenOptions::new().write(true).open(path) {
                let len = f.metadata().map(|m| m.len()).unwrap_or(0);
                let _ = f.set_len(len / 2);
            }
        }
        "drop-part" => replace_zip_part(path, "[Content_Types].xml", None),
        "drop-sheet" => replace_zip_part(path, "xl/worksheets/sheet1.xml", None),
        "corrupt-xml" => replace_zip_part(path, "xl/workbook.xml", Some("<workbook><sheets>")),
        _ => {}
    }
}

/// 重写 zip：删除指定部件（replacement=None）或替换其内容
fn replace_zip_part(path: &Path, part: &str, replacement: Option<&str>) {
    let Ok(file) = std::fs::File::open(path) else { return };
    let Ok(mut src) = zip::ZipArchive::new(file) else { return };
    let tmp = path.with_extension("rezipped");
    let Ok(out) = std::fs::File::create(&tmp) else { return };
    let mut w = zip::ZipWriter::new(out);
    let opts: zip::write::FileOptions<()> = zip::write::FileOptions::default();
    for i in 0..src.len() {
        let Ok(mut e) = src.by_index(i) else { continue };
        let Ok(name) = e.name().map(|n| n.into_owned()) else { continue };
        if name == part {
            if let Some(text) = replacement {
                use std::io::Write;
                if w.start_file(name, opts).is_ok() {
                    let _ = w.write_all(text.as_bytes());
                }
            }
            continue;
        }
        if w.start_file(name, opts).is_ok() {
            use std::io::Write;
            let mut buf = Vec::new();
            if std::io::Read::read_to_end(&mut e, &mut buf).is_ok() {
                let _ = w.write_all(&buf);
            }
        }
    }
    if w.finish().is_ok() {
        let _ = std::fs::rename(&tmp, path);
    } else {
        let _ = std::fs::remove_file(&tmp);
    }
}

pub fn save_atomic(path: &Path, wb: &Workbook) -> Result<()> {
    save_atomic_with_receipt(path, wb).map(|_| ())
}

#[cfg(windows)]
fn set_win_file_attrs(path: &Path, attrs: u32) {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetFileAttributesW(name: *const u16, attrs: u32) -> i32;
    }
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        let _ = SetFileAttributesW(wide.as_ptr(), attrs);
    }
}

/// 完整跨机器暂存文件名的保留期限。无法识别归属的文件不自动清理。
const FOREIGN_STAGE_ABANDON_SECS: u64 = 6 * 3600;

fn local_host_tag() -> &'static str {
    static TAG: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    TAG.get_or_init(|| {
        use sha2::{Digest, Sha256};
        let host = std::env::var("COMPUTERNAME")
            .or_else(|_| std::env::var("HOSTNAME"))
            .unwrap_or_else(|_| "local".into());
        let d = Sha256::digest(host.as_bytes());
        format!("{:02x}{:02x}{:02x}{:02x}", d[0], d[1], d[2], d[3])
    })
}

fn open_stage_active_lock(dir: &Path) -> Option<std::fs::File> {
    let lock_path = dir.join(".active");
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).write(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.share_mode(0);
    }
    opts.open(lock_path).ok()
}

struct StagingDir {
    // 必须先释放 `.active` 独占锁，再由 `TempDir::drop` 删除目录（Windows 句柄未关时删除会失败）
    _lock: Option<std::fs::File>,
    dir: tempfile::TempDir,
}

impl StagingDir {
    fn path(&self) -> &Path {
        self.dir.path()
    }
}

const SWEEP_THROTTLE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(300);
const SWEEP_THROTTLE_MAX_ENTRIES: usize = 256;

static SWEEP_THROTTLE: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<(String, String), std::time::Instant>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

fn sweep_throttle_key(dir: &Path, name: &str) -> (String, String) {
    let resolved = std::fs::canonicalize(dir).unwrap_or_else(|_| {
        if dir.is_absolute() {
            dir.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(dir))
                .unwrap_or_else(|_| dir.to_path_buf())
        }
    });
    let mut dir_s = crate::path_norm::normalize_nfc(&resolved.to_string_lossy()).replace('/', "\\");
    if let Some(stripped) = dir_s
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| dir_s.strip_prefix(r"\\?\unc\"))
    {
        dir_s = format!(r"\\{stripped}");
    } else if let Some(stripped) = dir_s.strip_prefix(r"\\?\") {
        dir_s = stripped.to_owned();
    }
    let name_nfc = crate::path_norm::normalize_nfc(name);
    #[cfg(windows)]
    {
        (dir_s.to_lowercase(), name_nfc.to_lowercase())
    }
    #[cfg(not(windows))]
    {
        (dir_s, name_nfc.into_owned())
    }
}

fn invalidate_sweep_throttle(dir: &Path, name: &str) {
    let key = sweep_throttle_key(dir, name);
    SWEEP_THROTTLE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&key);
}

fn sweep_stale_saving_files_throttled(
    dir: &Path,
    name: &str,
    keep_active: Option<&Path>,
    force: bool,
) -> bool {
    let key = sweep_throttle_key(dir, name);
    let now = std::time::Instant::now();
    {
        let mut map = SWEEP_THROTTLE.lock().unwrap_or_else(|e| e.into_inner());
        if !force
            && map
                .get(&key)
                .is_some_and(|last| now.saturating_duration_since(*last) < SWEEP_THROTTLE_INTERVAL)
        {
            return false;
        }
        if map.len() >= SWEEP_THROTTLE_MAX_ENTRIES && !map.contains_key(&key) {
            map.retain(|_, last| now.saturating_duration_since(*last) < SWEEP_THROTTLE_INTERVAL);
            if map.len() >= SWEEP_THROTTLE_MAX_ENTRIES
                && let Some(oldest) = map
                    .iter()
                    .min_by_key(|(_, last)| **last)
                    .map(|(k, _)| k.clone())
            {
                map.remove(&oldest);
            }
        }
        map.insert(key, now);
    }
    sweep_stale_saving_files(dir, name, keep_active);
    true
}

#[derive(Default)]
struct ActiveSavingRegistry {
    paths: std::collections::HashSet<std::path::PathBuf>,
    seqs: std::collections::HashSet<u64>,
}

fn active_saving_registry() -> &'static std::sync::Mutex<ActiveSavingRegistry> {
    static REGISTRY: std::sync::OnceLock<std::sync::Mutex<ActiveSavingRegistry>> =
        std::sync::OnceLock::new();
    REGISTRY.get_or_init(|| std::sync::Mutex::new(ActiveSavingRegistry::default()))
}

/// RAII guard protecting an in-process `.saving-<pid>-<seq>` temp file from sibling-thread
/// stale-file sweeps during slow SMB writes or Windows Defender lock retries.
struct ActiveSavingFileGuard {
    path: std::path::PathBuf,
    seq: u64,
}

impl ActiveSavingFileGuard {
    fn register(seq: u64, path: &Path) -> Self {
        let owned = path.to_path_buf();
        let mut reg = active_saving_registry()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        reg.paths.insert(owned.clone());
        reg.seqs.insert(seq);
        Self { path: owned, seq }
    }
}

impl Drop for ActiveSavingFileGuard {
    fn drop(&mut self) {
        let mut reg = active_saving_registry()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        reg.paths.remove(&self.path);
        reg.seqs.remove(&self.seq);
    }
}

/// Name for the finished package while it waits to replace the target. A shared folder can
/// hold those of other computers, so it carries this computer's tag and a random part.
/// Earlier versions read the leading `h` as "no known owner" and leave the file for 6 hours.
fn saving_file_name(name: &str, sequence: u64) -> String {
    #[cfg(test)]
    if let Some(fixed) = TEST_SAVING_NAME.with(|n| n.borrow().clone()) {
        return fixed;
    }
    use std::hash::{BuildHasher, Hasher};
    // Each RandomState has its own keys, seeded by the operating system.
    let mut random = std::collections::hash_map::RandomState::new().build_hasher();
    random.write_u64(sequence);
    let nonce = random.finish() as u32;
    let full = format!(
        ".~{name}.saving-h{}-{}-{sequence}-{nonce:08x}", local_host_tag(), std::process::id()
    );
    // Windows allows 255 UTF-16 units in one name.
    if full.encode_utf16().count() <= 255 { full } else { format!(".~{name}.saving-h{nonce:08x}") }
}

/// Owner of a `.saving-` file: whether it is from this computer, its process and sequence.
/// Names from earlier versions have no computer tag and are taken as local, as before.
fn parse_saving_owner(rest: &str) -> (bool, Option<u32>, Option<u64>) {
    fn tag(s: &str) -> bool {
        s.len() == 8 && s.bytes().all(|b| b.is_ascii_hexdigit())
    }
    let invalid = (false, None, None);
    let (local, pid, seq) = if let Some(tagged) = rest.strip_prefix('h') {
        let mut parts = tagged.split('-');
        let (Some(host), Some(pid), Some(seq), Some(nonce), None) =
            (parts.next(), parts.next(), parts.next(), parts.next(), parts.next())
        else { return invalid };
        if !tag(host) || !tag(nonce) {
            return invalid;
        }
        (host == local_host_tag(), pid, seq)
    } else if let Some((pid, seq)) = rest.split_once('-') {
        (true, pid, seq)
    } else {
        return invalid;
    };
    match (pid.parse::<u32>(), seq.parse::<u64>()) {
        (Ok(p), Ok(s)) if p > 0 && p.to_string() == pid && s.to_string() == seq =>
            (local, Some(p), Some(s)),
        _ => invalid,
    }
}

/// Move without replacing a file that is already there.
fn move_to_new(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut staged = tempfile::TempPath::try_from_path(from.to_owned())?;
    staged.disable_cleanup(true);
    staged.persist_noclobber(to).map_err(|failure| failure.error)
}

/// Remove a partly written file, unless it was there before and belongs to someone else.
fn discard_new_file(path: &Path, error: &anyhow::Error) {
    let taken = error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|e| e.kind() == std::io::ErrorKind::AlreadyExists);
    if !taken {
        let _ = std::fs::remove_file(path);
    }
}

fn is_active_saving_file(path: &Path, owner_pid: Option<u32>, owner_seq: Option<u64>, my_pid: u32) -> bool {
    let reg = active_saving_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if reg.paths.contains(path) {
        return true;
    }
    owner_pid == Some(my_pid) && owner_seq.is_some_and(|seq| reg.seqs.contains(&seq))
}

/// 只清理同目录内有完整归属信息的保存文件。工作目录由私有临时区管理，
/// 即使名称相似，也不在用户目录递归清除任何文件夹。
fn sweep_stale_saving_files(dir: &Path, name: &str, keep_active: Option<&Path>) {
    let prefix = format!(".~{name}.saving-");
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let now = std::time::SystemTime::now();
    let my_pid = std::process::id();
    for entry in rd.flatten() {
        let p = entry.path();
        if keep_active.is_some_and(|k| k == p.as_path()) {
            continue;
        }
        let fname = entry.file_name().to_string_lossy().to_string();
        let Some(rest) = fname.strip_prefix(&prefix) else { continue };
        let (local, owner_pid @ Some(_), owner_seq @ Some(_)) = parse_saving_owner(rest)
            else { continue };
        if !entry.file_type().is_ok_and(|ty| ty.is_file()) {
            continue;
        }
        if is_active_saving_file(&p, owner_pid.filter(|_| local), owner_seq, my_pid) {
            continue;
        }
        let age = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| now.duration_since(t).ok())
            .unwrap_or_default();
        let is_mine = local && owner_pid == Some(my_pid) && age >= std::time::Duration::from_secs(5);
        let is_dead_other = local && owner_pid.is_some_and(|pid| pid != my_pid && !is_process_alive(pid))
            && age >= std::time::Duration::from_secs(30);
        let is_stale_peer =
            !local && age >= std::time::Duration::from_secs(FOREIGN_STAGE_ABANDON_SECS);
        // 无登记的非空旧文件可能是用户留存或尚未完成的保存。历史版本的空占位
        // 只有在名称、归属、占用和时限均已核实后才回收。
        if (is_mine || is_dead_other || is_stale_peer)
            && std::fs::symlink_metadata(&p).is_ok_and(|m| m.is_file() && m.len() == 0)
        {
            let _ = std::fs::remove_file(&p);
        }
    }
}

fn staging_workbook_dir() -> Result<StagingDir> {
    // 始终在本机私有临时目录（通常位于系统 NVMe/SSD `%TEMP%`）内完成多阶段 ZIP 构造与校验：
    // 1. 目标与 `%TEMP%` 同卷时，后续 `rename(&staged, &tmp)` 仍为 O(1) 同卷原子移动；
    // 2. 目标位于从盘机械硬盘（HDD）或网络共享盘（SMB/UNC）时，避免多轮中间临时文件与刷盘在慢速磁盘上反复寻道，
    //    仅以单次顺序写入落盘到目标目录。
    let td = private_workbook_dir()?;
    let lock = open_stage_active_lock(td.path());
    Ok(StagingDir { _lock: lock, dir: td })
}

fn same_drive_hint(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        let drive_of = |p: &Path| -> Option<u8> {
            let abs;
            let check = if p.is_absolute() {
                p
            } else {
                abs = std::env::current_dir().ok()?.join(p);
                abs.as_path()
            };
            match check.components().next()? {
                Component::Prefix(pre) => match pre.kind() {
                    Prefix::Disk(d) | Prefix::VerbatimDisk(d) => Some(d.to_ascii_uppercase()),
                    _ => None,
                },
                _ => None,
            }
        };
        match (drive_of(a), drive_of(b)) {
            (Some(da), Some(db)) => da == db,
            _ => false,
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (a, b);
        true
    }
}

/// Build the receipt from the staged OOXML before committing the replacement.
pub fn save_atomic_with_receipt(path: &Path, wb: &Workbook) -> Result<SaveReceipt> {
    let target = SaveTarget::for_workbook(wb, path)?;
    let receipt = save_atomic_model(&target, &mut Cow::Borrowed(wb))?;
    if wb.path.as_deref().is_none_or(|source| same_file(source, path)) {
        wb.package_revision.advance(receipt.package_revision.clone());
    }
    Ok(receipt)
}

/// Save a background worker's private copy and return its calculated cells.
/// Preparing a newly built package only changes transient save flags on this copy.
pub fn save_snapshot_with_receipt(path: &Path, wb: Workbook) -> Result<(SaveReceipt, Workbook)> {
    let target = SaveTarget::for_workbook(&wb, path)?;
    save_snapshot_to_target(&target, wb)
}

/// Save using the destination selected before the background worker was started.
pub fn save_snapshot_to_target(target: &SaveTarget, wb: Workbook) -> Result<(SaveReceipt, Workbook)> {
    let mut snapshot = Cow::Owned(wb);
    let receipt = save_atomic_model(target, &mut snapshot)?;
    Ok((receipt, snapshot.into_owned()))
}

thread_local! {
    // Propagated across bounded autosave helper closures so nested save/compression sees the same cap.
    static AUTOSAVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn autosave_parallelism_for_cores(cores: usize) -> usize {
    // Allow at most 2 background-priority threads (caller + 1 BELOW_NORMAL pool helper
    // when `parallel_budget` has free capacity) on >= 4-core machines; keep small CPUs at 1.
    if cores >= 4 { 2 } else { 1 }
}

pub(super) fn with_autosave_flag<T>(autosave: bool, f: impl FnOnce() -> T) -> T {
    if !autosave {
        return f();
    }
    struct RestoreFlag(bool);
    impl Drop for RestoreFlag {
        fn drop(&mut self) {
            AUTOSAVE.set(self.0);
        }
    }
    let _restore = RestoreFlag(AUTOSAVE.replace(true));
    f()
}

pub(crate) fn with_autosave_budget<T>(save: impl FnOnce() -> T) -> T {
    struct Restore {
        prev_autosave: bool,
        #[cfg(windows)]
        restore_normal_priority: bool,
    }
    impl Drop for Restore {
        fn drop(&mut self) {
            AUTOSAVE.set(self.prev_autosave);
            #[cfg(windows)]
            if self.restore_normal_priority {
                use windows_sys::Win32::System::Threading::{
                    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_NORMAL,
                };
                // SAFETY: `Restore` is stack-local and drops on the exact thread whose priority was lowered.
                unsafe {
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_NORMAL);
                }
            }
        }
    }
    #[cfg(windows)]
    let restore_normal_priority = {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, GetThreadPriority, SetThreadPriority,
            THREAD_PRIORITY_BELOW_NORMAL, THREAD_PRIORITY_NORMAL,
        };
        // Only lower normal-priority callers (e.g. direct core calls); leave threads that are
        // already BELOW_NORMAL (such as `cellan-autosave`) or ABOVE_NORMAL untouched.
        unsafe {
            let thread = GetCurrentThread();
            GetThreadPriority(thread) == THREAD_PRIORITY_NORMAL
                && SetThreadPriority(thread, THREAD_PRIORITY_BELOW_NORMAL) != 0
        }
    };
    let _restore = Restore {
        prev_autosave: AUTOSAVE.replace(true),
        #[cfg(windows)]
        restore_normal_priority,
    };
    save()
}

pub(crate) fn is_autosave_budget() -> bool {
    AUTOSAVE.get()
}

pub(crate) fn autosave_worker_limit(fallback: usize) -> usize {
    save_parallelism(fallback)
}

fn save_parallelism(fallback: usize) -> usize {
    let cores = std::thread::available_parallelism().map_or(fallback, usize::from);
    if AUTOSAVE.get() {
        autosave_parallelism_for_cores(cores)
    } else {
        cores
    }
}

/// Keep XLSX compression within a bounded low-priority autosave budget (<= 2
/// BELOW_NORMAL threads on >= 4-core CPUs, 1 thread on smaller CPUs). Target
/// checks, commit, package validation and receipt are shared with manual saves.
pub fn save_autosave_snapshot_to_target(
    target: &SaveTarget,
    wb: Workbook,
) -> Result<(SaveReceipt, Workbook)> {
    with_autosave_budget(|| save_snapshot_to_target(target, wb))
}

/// Save an internal recovery or backup snapshot to `path` without rebasing relative external links
/// and without silently downgrading a `biff8_source` workbook to a lossy `xls_write` rebuild.
pub fn save_internal_snapshot(path: &Path, wb: &Workbook) -> Result<()> {
    let target = SaveTarget::for_workbook(wb, path)?;
    let _ = save_atomic_model_inner(&target, &mut Cow::Borrowed(wb), false, false)?;
    Ok(())
}

/// Like `save_autosave_snapshot_to_target`, but returns ownership of `wb` on error (avoiding
/// speculative `Workbook::clone()` in crash recovery / backup vault fallback paths), skips
/// relative external-link rebasing, and refuses lossy BIFF8 rebuild so callers cleanly fall back
/// to OOXML `.xlsx` without dropping edits or unmodeled objects.
pub fn save_autosave_snapshot_to_target_recoverable(
    target: &SaveTarget,
    wb: Workbook,
) -> std::result::Result<(SaveReceipt, Workbook), (anyhow::Error, Workbook)> {
    with_autosave_budget(|| {
        let mut snapshot = Cow::Owned(wb);
        match save_atomic_model_inner(target, &mut snapshot, false, false) {
            Ok(receipt) => Ok((receipt, snapshot.into_owned())),
            Err(err) => Err((err, snapshot.into_owned())),
        }
    })
}

pub(crate) fn save_unsigned_working_copy(
    orig_path: Option<&Path>,
    target: &SaveTarget,
    mut copy: Workbook,
) -> Result<SaveReceipt> {
    let path = target.path();
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent)?;
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .context("副本缺少文件扩展名")?;
    let pending = tempfile::Builder::new()
        .prefix(".cellan-copy-")
        .suffix(&format!(".{extension}"))
        .tempfile_in(parent)?
        .into_temp_path();
    if let Some(orig_path) = orig_path
        && !copy.links.is_empty()
        && copy.biff8_source.is_none()
        && copy.xlsb_source.is_none()
        && !same_file(orig_path, path)
    {
        crate::xlinks::rebase_links_between_paths(&mut copy.links, orig_path, path);
    }
    let link_moves = match orig_path {
        Some(orig) if copy.biff8_source.is_some() => biff8::links::link_moves(&copy, orig, path)?,
        _ => Vec::new(),
    };
    let source = copy.path.clone().context("缺少独立保存基准")?;
    // The offline binary patcher requires its original path and digest.
    // This source is the unsigned working copy in a private directory.
    let patch_original = (copy.biff8_source.is_some() || copy.xlsb_source.is_some())
        && source
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case(extension));
    let mut model = Cow::Owned(copy);
    let mut receipt = if patch_original {
        let mut receipt = save_atomic_model_inner(
            &SaveTarget::for_workbook(&model, &source)?,
            &mut model,
            false,
            true,
        )?;
        std::fs::copy(source, &pending)?;
        if !link_moves.is_empty() {
            let digest = receipt.biff8_source.context("原包保存回执缺少摘要")?;
            receipt.biff8_source = Some(biff8::links::move_links(&pending, digest, &link_moves)?.0);
            receipt.biff8_link_moves = link_moves;
        }
        receipt
    } else {
        save_atomic_model_inner(&SaveTarget::capture(&pending)?, &mut model, false, true)?
    };
    if let Some(source) = receipt.package_revision.as_mut() {
        source.path = path.to_owned();
    }
    target
        .commit_export(&pending)
        .context("目标已存在或无法写入，未替换原文件")?;
    Ok(receipt)
}

fn save_unsigned_copy(target: &SaveTarget, wb: &Workbook) -> Result<SaveReceipt> {
    let path = target.path();
    anyhow::ensure!(
        !wb.path.as_deref().is_some_and(|source| same_file(source, path)),
        "此工作簿带有整簿签名。请使用「保存并重新签名」选择本人的证书"
    );
    anyhow::ensure!(
        target.expected.is_none() && !path.try_exists()?,
        "未签名副本需要新的文件名，原件和已有目标已保留"
    );
    crate::document_sign::with_unsigned_snapshot(wb, |copy| {
        save_unsigned_working_copy(wb.path.as_deref(), target, copy)
    })
}

fn sync_save_file(file: &std::fs::File) -> Result<()> {
    save_step("sync-all", || file.sync_all().context("保存临时文件刷盘失败"))
}

/// Forget which sections still match the source package, so the next save writes all of them.
pub(crate) fn rewrite_shared_sheet(sheet: &mut crate::Sheet) {
    sheet.mark_all_dirty();
    sheet.edited = true;
    sheet.pictures_dirty = true;
    sheet.textboxes_dirty = true;
    sheet.foreign_anchors_dirty = true;
    sheet.rich_dirty = true;
    sheet.hyperlinks_dirty = true;
    sheet.sparklines_dirty = true;
}

// A sheet returned by undo keeps its live identity, but a package written
// while it was absent has no grid or metadata that we can copy for it.
fn detach_restored_sheet(sheet: &mut Sheet) {
    sheet.source_part = None;
    sheet.source_needs_dom_repair = false;
    sheet.saved_cells = None;
    sheet.source_cells = None;
    rewrite_shared_sheet(sheet);
}

/// The workbook directory of a shared file, and the pivot parts in it that the next save replaces.
fn shared_base_parts<R: std::io::Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    wb: &Workbook,
) -> Result<(String, String, Vec<String>)> {
    Ok((
        read_zip_text(zip, "xl/workbook.xml")?,
        read_zip_text(zip, "xl/_rels/workbook.xml.rels")?,
        pivots::superseded_tables(zip, wb)?,
    ))
}

// Only the save worker reads the new base. Do not use package_receipt here:
// live cells may already include edits made after the host's save.
fn bind_shared_package(wb: &mut Cow<'_, Workbook>, source: &crate::model::PackageSource,
    base: &crate::model::DelegatedPackage, in_place: bool) -> Result<()> {
    let retained = std::fs::File::open(&source.path)
        .context("无法读取共享原件，请重新打开或另存副本")
        .and_then(|file| retain_package(&source.path, file));
    if !in_place && !retained.as_ref().is_ok_and(|s| s.wait_digest() == Some(base.digest)) {
        // An external replacement must never become the recovery copy's
        // template. Replay even the metadata the host previously acknowledged.
        let snapshot = wb.to_mut();
        snapshot.names_dirty = true;
        snapshot.protection_dirty = true;
        snapshot.file_sharing_dirty = true;
        for sheet in &mut snapshot.sheets {
            rewrite_shared_sheet(sheet);
        }
        return Ok(());
    }
    let verified = retained?;
    anyhow::ensure!(verified.wait_digest() == Some(base.digest),
        "原文件已被其他进程修改或移走，请重新打开或另存副本");
    let retained_path = verified.preserved.ready_path().context("无法读取已保存的原件")?;
    let (book, rels, old_pivots) = if crate::crypto::is_encrypted(&retained_path) {
        let credentials = wb
            .source_encryption
            .as_ref()
            .or(wb.encryption.as_ref())
            .context("缺少共享加密原件的打开密码，请重新打开原件")?;
        if let Some(cached) = decrypted_cache_get_by_digest(base.digest, &credentials.password) {
            let mut zip = zip::ZipArchive::new(std::io::Cursor::new(cached.as_slice()))?;
            shared_base_parts(&mut zip, wb)?
        } else if std::fs::metadata(&retained_path)
            .ok()
            .is_some_and(|m| m.len() > DECRYPTED_CACHE_MAX_BYTES as u64)
        {
            let scratch = private_workbook_dir()?;
            let plain_path = scratch.path().join("shared-base.xlsx");
            crate::crypto::decrypt_to_file_cached(
                &retained_path,
                &plain_path,
                &credentials.password,
                Some(wb.crypto_keys()),
            )
            .context("无法使用当前打开密码解密共享原件，请重新打开原件")?;
            let mut zip = zip::ZipArchive::new(std::fs::File::open(&plain_path)?)?;
            shared_base_parts(&mut zip, wb)?
        } else {
            let bytes = crate::crypto::decrypt_cached(
                &retained_path,
                &credentials.password,
                Some(wb.crypto_keys()),
            )
            .context("无法使用当前打开密码解密共享原件，请重新打开原件")?;
            let base_parts = {
                let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes.as_slice()))?;
                shared_base_parts(&mut zip, wb)?
            };
            decrypted_cache_put_with_meta(
                &retained_path,
                &credentials.password,
                bytes,
                None,
                Some(base.digest),
            );
            base_parts
        }
    } else {
        let mut zip = zip::ZipArchive::new(std::fs::File::open(&retained_path)?)?;
        shared_base_parts(&mut zip, wb)?
    };
    let targets = crate::patch::sheet_targets_xml(Some(&book), Some(&rels));
    let snapshot = wb.to_mut();
    for part in old_pivots {
        if !snapshot.pivots_removed_parts.contains(&part) {
            snapshot.pivots_removed_parts.push(part);
        }
    }
    if base.full_rewrite {
        snapshot.names_dirty = true;
        snapshot.protection_dirty = true;
        snapshot.file_sharing_dirty = true;
        for sheet in &mut snapshot.sheets {
            sheet.source_part = targets.get(&sheet.name).cloned();
            sheet.source_needs_dom_repair = false;
            sheet.saved_cells = None;
            sheet.source_cells = None;
            rewrite_shared_sheet(sheet);
        }
    } else {
        anyhow::ensure!(targets.len() == base.sheets.len()
            && base.sheets.values().all(|(name, _)| targets.contains_key(name)),
            "无法核对协作保存时的工作表，请重新打开原件");
        for sheet in &mut snapshot.sheets {
            if let Some((name, version)) = base.sheets.get(&sheet.identity) {
                sheet.source_part = Some(targets[name].clone());
                sheet.saved_cells = Some(version.clone());
                // Cached worksheet XML and style indices refer to the old package.
                sheet.source_cells = None;
            } else if sheet.source_part.is_some() {
                // Undo can restore a sheet deleted before this receipt. Its old
                // part may now belong to another sheet. Preserve its live identity.
                detach_restored_sheet(sheet);
            }
        }
        // Keep the whole pivot journal: imported cache definitions are restored from the
        // bytes this document opened, not from the acknowledged package.
    }
    snapshot.package_revision.set(Some(verified));
    Ok(())
}

fn open_sequential_read(path: &Path) -> std::io::Result<std::fs::File> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_SEQUENTIAL_SCAN: u32 = 0x0800_0000;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_SEQUENTIAL_SCAN)
            .open(path)
    }
    #[cfg(not(windows))]
    {
        std::fs::File::open(path)
    }
}

/// 单遍流式拷贝 + SHA-256；对 >= 16 MiB 的大文件采用 3×1 MiB 复用缓冲双线程流水线，
/// 让读取 + SHA-256 与磁盘写入完全并行，既零内存峰值又隐藏大文件哈希延迟。
fn pipelined_copy_with_sha256(
    src_path: &Path,
    dst_path: &Path,
    sync_dst: bool,
    media: &mut StoredImages,
) -> Result<[u8; 32]> {
    use sha2::{Digest, Sha256};
    use std::io::{Read, Write};
    let mut src = open_sequential_read(src_path)?;
    let src_len = src.metadata().map(|m| m.len()).unwrap_or(0);
    let mut out = std::fs::File::create_new(dst_path)?;
    if src_len < 16 * 1024 * 1024 {
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            let n = src.read(&mut buf)?;
            if n == 0 {
                break;
            }
            media.update(&buf[..n])?;
            hasher.update(&buf[..n]);
            out.write_all(&buf[..n])?;
        }
        media.finish()?;
        if sync_dst {
            sync_save_file(&out)?;
        }
        return Ok(hasher.finalize().into());
    }
    const CHUNK_BYTES: usize = 1024 * 1024;
    let (tx_write, rx_write) = std::sync::mpsc::sync_channel::<(Vec<u8>, usize)>(2);
    let (tx_free, rx_free) = std::sync::mpsc::sync_channel::<Vec<u8>>(3);
    for _ in 0..3 {
        let _ = tx_free.send(vec![0u8; CHUNK_BYTES]);
    }
    let aborted = std::sync::atomic::AtomicBool::new(false);
    let aborted_ref = &aborted;
    std::thread::scope(|scope| {
        let writer = scope.spawn(move || -> Result<()> {
            while let Ok((buf, n)) = rx_write.recv() {
                out.write_all(&buf[..n])?;
                let _ = tx_free.send(buf);
            }
            if sync_dst && !aborted_ref.load(std::sync::atomic::Ordering::Acquire) {
                sync_save_file(&out)?;
            }
            Ok(())
        });
        let mut hasher = Sha256::new();
        let mut read_err: Option<anyhow::Error> = None;
        while let Ok(mut buf) = rx_free.recv() {
            let mut filled = 0usize;
            while filled < buf.len() {
                match src.read(&mut buf[filled..]) {
                    Ok(0) => break,
                    Ok(n) => filled += n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        read_err = Some(e.into());
                        break;
                    }
                }
            }
            if read_err.is_some() {
                aborted_ref.store(true, std::sync::atomic::Ordering::Release);
                break;
            }
            if filled == 0 {
                break;
            }
            if let Err(err) = media.update(&buf[..filled]) {
                read_err = Some(err);
                aborted_ref.store(true, std::sync::atomic::Ordering::Release);
                break;
            }
            hasher.update(&buf[..filled]);
            if tx_write.send((buf, filled)).is_err() {
                break;
            }
        }
        drop(tx_write);
        let write_res = writer
            .join()
            .unwrap_or_else(|_| Err(anyhow::anyhow!("后台写入线程异常中止")));
        if let Some(err) = read_err {
            return Err(err);
        }
        write_res?;
        media.finish()?;
        Ok(hasher.finalize().into())
    })
}

fn stream_copy_with_sha256(
    src_path: &Path,
    dst_path: &Path,
    media: &mut StoredImages,
) -> Result<[u8; 32]> {
    pipelined_copy_with_sha256(src_path, dst_path, true, media)
}

/// 同卷 >64 MiB 大文件保留基准 + 刷盘：并行执行 `sync_all(&staged)` 与
/// `pipelined_copy_with_sha256(staged -> base.xlsx)`，且保持 `base.xlsx` 与目标完全隔离；
/// 刷盘提前在暂存文件完成，避免 `rename(&staged, &tmp)` 后二次写打开 `.saving-*` 触发杀软重扫。
fn retain_and_sync_large_same_vol(
    staged: &Path,
    dst_base: &Path,
    media: &mut StoredImages,
) -> Result<[u8; 32]> {
    std::thread::scope(|scope| {
        let syncer = scope.spawn(|| -> Result<()> {
            let f = std::fs::OpenOptions::new()
                .write(true)
                .open(staged)
                .context("无法打开保存临时文件进行刷盘")?;
            sync_save_file(&f)
        });
        let copy_res = pipelined_copy_with_sha256(staged, dst_base, false, media);
        let sync_res = syncer
            .join()
            .unwrap_or_else(|_| Err(anyhow::anyhow!("后台刷盘线程异常中止")));
        sync_res?;
        copy_res
    })
}

/// Structured error returned when replacing a workbook fails because another
/// application (e.g. Excel / WPS) holds an active OS-level file lock.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SaveOccupiedError {
    pub owner: Option<String>,
    pub detail: String,
}

impl std::fmt::Display for SaveOccupiedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.detail)
    }
}

impl std::error::Error for SaveOccupiedError {}

fn is_retryable_replace_lock_error(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::PermissionDenied
        || matches!(err.raw_os_error(), Some(5 | 32 | 33 | 1175 | 1176))
}

fn classify_replace_failure(path: &Path, e: std::io::Error) -> anyhow::Error {
    // Only attribute a replacement failure to Excel/WPS occupancy when the OS
    // actually reports a sharing/lock violation (or a PermissionDenied / os error 5 /
    // ReplaceFileW 1175 / 1176 confirmed by a write-excluding open probe). Never attach
    // WPS occupancy text to SHA-256 digest mismatch (`AlreadyExists`) merely because an
    // orphaned `~$` lock file remains in the shared folder.
    let is_sharing_err = matches!(e.raw_os_error(), Some(32 | 33));
    let confirmed_lock = if is_sharing_err {
        true
    } else if is_retryable_replace_lock_error(&e) {
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let _paused = crate::write_guard::pause(path);
            matches!(
                std::fs::File::options()
                    .read(true)
                    .write(true)
                    .share_mode(1)
                    .open(path)
                    .err()
                    .and_then(|err| err.raw_os_error()),
                Some(32 | 33)
            )
        }
        #[cfg(not(windows))]
        {
            false
        }
    } else {
        false
    };
    if confirmed_lock {
        let office_lock = crate::write_guard::office_owner(path)
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let detail = match office_lock.as_deref() {
            Some(owner) => format!(
                "替换 {} 失败（{e}；检测到该文件正被其他程序（如 Excel / WPS，占用者：{owner}）打开占用，请关闭后重试或另存为副本）",
                path.display()
            ),
            None => format!(
                "替换 {} 失败（{e}；检测到该文件正被其他程序（如 Excel / WPS）打开占用，请关闭后重试或另存为副本）",
                path.display()
            ),
        };
        return anyhow::Error::new(SaveOccupiedError {
            owner: office_lock,
            detail,
        });
    }
    let msg = if is_retryable_replace_lock_error(&e) {
        format!("替换 {} 失败（{e}），请稍后重试或另存为副本", path.display())
    } else {
        format!("替换 {} 失败（{}）", path.display(), e)
    };
    anyhow::Error::new(e).context(msg)
}

#[cfg(test)]
thread_local! {
    static TEST_ASYNC_MAX_BYTES: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
    static TEST_SAVING_NAME: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
    static TEST_REPLACE_ERR: std::cell::Cell<Option<(i32, usize)>> = const { std::cell::Cell::new(None) };
}

fn same_vol_async_max_bytes() -> u64 {
    const ASYNC_MAX_BYTES: u64 = 64 * 1024 * 1024;
    #[cfg(test)]
    if let Some(limit) = TEST_ASYNC_MAX_BYTES.with(|c| c.get()) {
        return limit;
    }
    ASYNC_MAX_BYTES
}

type BlockedSpill = (usize, (crate::CellRef, u32, u32));

fn blocked_spills_for_save(wb: &Workbook) -> Vec<BlockedSpill> {
    wb.sheets
        .iter()
        .enumerate()
        .flat_map(|(si, sheet)| {
            sheet
                .blocked_spills_for_save()
                .into_iter()
                .map(move |spill| (si, spill))
        })
        .collect()
}

fn finish_spills_for_save(snapshot: &mut Workbook, blocked: Vec<BlockedSpill>) {
    if snapshot.calc_manual {
        for (si, (anchor, bottom, right)) in blocked {
            snapshot.sheets[si].retire_spill_for_save(anchor, bottom, right);
        }
    } else {
        crate::formula::recalc_all_force(snapshot);
    }
}

/// Retire obsolete spill tails in the private manual-mode snapshot before computing audit deltas.
pub fn prepare_manual_spills_for_save(snapshot: &mut Workbook) {
    if snapshot.calc_manual {
        let blocked = blocked_spills_for_save(snapshot);
        if !blocked.is_empty() {
            finish_spills_for_save(snapshot, blocked);
        }
    }
}

fn save_atomic_model(target: &SaveTarget, wb: &mut Cow<'_, Workbook>) -> Result<SaveReceipt> {
    save_atomic_model_inner(target, wb, true, true)
}

fn save_atomic_model_inner(
    target: &SaveTarget,
    wb: &mut Cow<'_, Workbook>,
    rebase_xlinks: bool,
    allow_lossy_biff8_rebuild: bool,
) -> Result<SaveReceipt> {
    // If the target carries an in-flight async open retain or deferred file identity, resolve it
    // once up front so we obtain the authoritative digest, unmap any read-only Windows mmap before
    // writing and avoid re-hashing across lock retries.
    let resolved_pending_target;
    let target = if target.has_pending_base() || target.is_deferred() {
        resolved_pending_target = target.clone().resolve()?;
        &resolved_pending_target
    } else {
        target
    };
    let blocked = blocked_spills_for_save(wb);
    if !blocked.is_empty() {
        finish_spills_for_save(wb.to_mut(), blocked);
    }
    let path = target.path();
    let profile = std::env::var_os("SC_SAVE_PROF").is_some().then(std::time::Instant::now);
    // A scalar result can have no spill cells at all. Its explicit declaration
    // still cannot be represented by either a new BIFF8 file or an in-place patch.
    let is_xls = path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("xls"));
    if is_xls && wb.sheets.iter().any(|s| !s.dynamic_formula_declarations().is_empty()) {
        anyhow::bail!("旧版 .xls 无法保留动态数组声明。请另存为 .xlsx 文件以保留公式和声明");
    }
    if wb.document_signature_source.is_some() {
        return save_unsigned_copy(target, wb);
    }
    refuse_overwrite_of_source(wb, path)?;
    if wb.precision_as_displayed {
        if wb.needs_full_calc_on_load() {
            crate::formula::recalc_all_force(wb.to_mut());
        } else {
            crate::formula::normalize_displayed_inputs(wb.to_mut());
        }
    }
    if let Some(source) = wb.package_revision.snapshot(None)
        && let Some(base) = &source.delegated
        && wb.path.as_ref() == Some(&source.path)
    {
        if source.ooxml_template {
            bind_shared_package(wb, &source, base, same_file(path, &source.path))?;
        } else if same_file(path, &source.path) {
            anyhow::ensure!(
                target.expected == Some(base.digest),
                "原文件已被其他进程修改或移走，请重新打开或另存副本"
            );
        }
    }
    let original_ooxml = wb.package_revision.snapshot(Some(path));
    if let Some(template) = wb.package_revision.template(Some(path)) {
        // Ensure any in-flight open retain holding a read-only mapping on `path` finishes and
        // unmaps before we verify or overwrite `path` (even if `load_incomplete` skips template).
        let _ = template.preserved.wait_ready();
    }
    if let Some(expected) = original_ooxml.as_ref().and_then(|source| source.expected_digest()) {
        // Avoid a redundant full-file read before serialization (which triggers an extra Windows
        // Defender on-access scan on encrypted CFB files); `target.commit` (`replace_verified`)
        // performs the authoritative SHA-256 verification under a write-denying handle before replacing.
        anyhow::ensure!(
            target.expected == Some(expected),
            "原文件已被其他进程修改或移走，请重新打开或另存副本"
        );
        // Without the opened bytes a save rebuilds the package and drops every part CELLAN does
        // not model. Never do that to the original.
        if !wb.load_incomplete
            && wb.office_source.is_none()
            && wb.decrypted.is_none()
            && wb.base_package.is_none()
            && let Some(template) = wb.package_revision.template(Some(path))
            && template.preserved.ready_path().is_none()
        {
            anyhow::ensure!(
                template.wait_digest() == Some(expected),
                "本机保留的原件副本已丢失，无法确认完整内容，已停止覆盖。请另存为新文件"
            );
        }
        match std::fs::metadata(path) {
            Ok(meta) if meta.is_file() => {}
            Ok(_) => anyhow::bail!("保存目标 {} 不是普通文件，无法覆盖", path.display()),
            Err(e) => {
                let parent_exists = path
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .is_none_or(|p| p.try_exists().unwrap_or(false));
                let is_file_removed = e.kind() == std::io::ErrorKind::NotFound
                    && {
                        #[cfg(windows)]
                        {
                            e.raw_os_error() != Some(3)
                        }
                        #[cfg(not(windows))]
                        {
                            true
                        }
                    }
                    && parent_exists;
                if is_file_removed {
                    anyhow::bail!("原文件已被其他进程修改或移走，请重新打开或另存副本");
                }
                return Err(anyhow::Error::new(e)
                    .context(format!("无法访问保存目标 {}", path.display())));
            }
        }
    }
    if std::fs::metadata(path).is_ok_and(|m| m.permissions().readonly()) {
        anyhow::bail!("替换 {} 失败：目标文件为只读属性，原文件未被修改", path.display());
    }
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir)
        .with_context(|| format!("无法创建目标目录 {}", dir.display()))?;
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "workbook.xlsx".into());

    // 始终在本机 `%TEMP%` 私有暂存目录内完成多轮序列化与校验；同卷目标直接 O(1) rename，
    // 跨卷 HDD / SMB 目标则单次顺序写入目标目录，避免中间文件反复冲击慢速磁盘。
    let build_scratch = staging_workbook_dir()?;
    let staged = build_scratch.path().join(&name);
    let _logical_guard = LogicalSaveTargetGuard::set(path);
    let is_xlsb=path.extension().is_some_and(|s|s.eq_ignore_ascii_case("xlsb"));
    let mut trusted_sigs = (!is_xls && !is_xlsb && std::env::var("SC_CORRUPT_TMP").is_err())
        .then(|| collect_trusted_signatures(wb));
    let mut pending_decrypted_cache: Option<(String, Vec<u8>, Option<crate::crypto::EncryptedStageMeta>)> = None;
    if rebase_xlinks
        && !((is_xls && wb.biff8_source.is_some()) || (is_xlsb && wb.xlsb_source.is_some()))
        && let Some(old_path) = wb.path.as_deref()
        && crate::xlinks::needs_rebase_for_paths(&wb.links, old_path, path)
    {
        let old = old_path.to_owned();
        crate::xlinks::rebase_links_between_paths(&mut wb.to_mut().links, &old, path);
    }
    let provider = office::uses_provider(wb,path);
    let is_orig_biff = biff8::is_original(wb, path);
    let patch_source = biff8::objects::patch_source(wb, path);
    let fresh_objects = is_xls && !provider && patch_source.is_none() && biff8::objects::has_reports(wb);
    let mut patch_biff = false;
    let mut patch_biff_staged_len: Option<u64> = None;
    let mut patch_xlsb_staged_len: Option<u64> = None;
    let build_biff_receipt = |digest: [u8; 32], unmodeled: Vec<String>| SaveReceipt {
        biff8_source: Some(digest),
        biff8_unmodeled_objects: unmodeled,
        biff8_source_file_sharing: wb.file_sharing.clone(),
        biff8_committed_row_ops: wb.biff8_row_ops.clone(),
        biff8_committed_pivot_shifts: wb.pivot_shifts.clone(),
        biff8_committed_pivots: wb
            .pivots
            .iter()
            .map(|p| crate::pivot_sync::PortablePivotModel::from_model(p, wb))
            .collect(),
        biff8_committed_names: wb
            .names_dirty
            .then(|| (wb.names.clone(), wb.hidden_names.clone())),
        biff8_committed_active_sheet: wb.active_sheet_dirty.then_some(wb.active_sheet),
        biff8_committed_sheet_dirty: wb
            .sheets
            .iter()
            .map(|sh| (sh.identity, Biff8SheetDirtySnapshot::capture(sh)))
            .collect(),
        ..Default::default()
    };
    // The patched package keeps its own link paths. Work out the moved ones first: a path that
    // cannot be written must stop the save before anything reaches the disk.
    let link_moves = match wb.path.as_deref() {
        Some(old) if rebase_xlinks && patch_source.is_some() => {
            biff8::links::link_moves(wb, old, path)?
        }
        _ => Vec::new(),
    };
    let mut receipt = if let Some(source) = patch_source.as_deref() {
        match biff8::stage(source, &staged, wb) {
            Ok((mut digest, mut staged_len)) => {
                if !link_moves.is_empty() {
                    (digest, staged_len) = biff8::links::move_links(&staged, digest, &link_moves)?;
                }
                patch_biff = true;
                patch_biff_staged_len = Some(staged_len);
                let mut receipt = build_biff_receipt(digest, wb.biff8_unmodeled_objects.clone());
                receipt.biff8_link_moves = link_moves;
                receipt
            }
            Err(err)
                if allow_lossy_biff8_rebuild
                    && !is_orig_biff
                    && !wb.has_vba
                    && !biff8::objects::has_reports(wb)
                    && !(wb.has_biff8_unmodeled_objects()
                        && will_preserve_biff8_container(wb, path))
                    && !biff8_stage_err_forbids_rebuild(&err) =>
            {
                let _ = std::fs::remove_file(&staged);
                let mut rebuilt = Cow::Borrowed(wb.as_ref());
                if !link_moves.is_empty()
                    && let Some(old) = wb.path.as_deref()
                {
                    crate::xlinks::rebase_links_between_paths(&mut rebuilt.to_mut().links, old, path);
                }
                crate::xls_write::write_payload_for(&staged, path, &rebuilt)?;
                office::simple_biff_receipt(&staged, path, &rebuilt)?
            }
            Err(err)
                if !is_orig_biff
                    && !wb.has_vba
                    && !biff8::objects::has_reports(wb)
                    && wb.has_biff8_unmodeled_objects()
                    && will_preserve_biff8_container(wb, path)
                    && !biff8_stage_err_forbids_rebuild(&err) =>
            {
                let objs = wb.biff8_unmodeled_objects.join("、");
                return Err(err.context(format!(
                    "原包增量写回失败，已中止另存以避免静默丢失原 .xls 中的未建模对象（{objs}）；如需导出仅含表格数据的副本，请另存为 .xlsx"
                )));
            }
            Err(err) if !is_orig_biff && wb.has_vba => {
                return Err(err.context(
                    "当前改动超出了旧版含宏 .xls 原包无损写回范围，无法在保留 VBA 宏的前提下另存为 .xls",
                ));
            }
            Err(err) => return Err(err),
        }
    } else if fresh_objects {
        let (digest, staged_len) = biff8::objects::stage_fresh(&staged, wb)
            .map_err(|e| anyhow::anyhow!("无法无损写回 .xls，{e:#}"))?;
        patch_biff = true;
        patch_biff_staged_len = Some(staged_len);
        build_biff_receipt(digest, Vec::new())
    } else if provider {
        office::stage(&staged, wb)?
    } else if is_xlsb {
        let (digest, staged_len) = binary::native::stage_with_meta(path, &staged, wb)
            .context("此改动无法原样写回 XLSB，请另存为 XLSX 副本")?;
        patch_xlsb_staged_len = Some(staged_len);
        SaveReceipt {
            xlsb_source: Some(digest),
            xlsb_baseline: Some(crate::model::XlsbBaseline::capture(wb, digest, true)),
            ..Default::default()
        }
    } else if is_xls {
        crate::xls_write::write_payload_for(&staged,path,wb)?;
        office::simple_biff_receipt(&staged,path,wb)?
    } else {
        write_ooxml_with_cache(
            &staged,
            path,
            wb,
            Some(&mut pending_decrypted_cache),
            trusted_sigs.as_mut(),
        )?
    };
    // 写成功 ≠ 产物完整：临时文件先过完整性门禁，不通过绝不触碰原文件
    corrupt_tmp_for_test(&staged);
    let corrupt_injected = std::env::var("SC_CORRUPT_TMP").is_ok();
    let verify_trusted = if corrupt_injected {
        None
    } else {
        trusted_sigs.as_ref()
    };
    if let Some(start) = profile {
        eprintln!("  [save] package and receipt {:.3}s", start.elapsed().as_secs_f64());
    }
    let verified_encrypted_len = (!corrupt_injected)
        .then(|| pending_decrypted_cache.as_ref().and_then(|(_, _, meta)| meta.as_ref()).map(|m| m.len))
        .flatten();
    let mut verified_staged_digest: Option<[u8; 32]> = None;
    let mut prebuilt_encrypted_bytes: Option<(Vec<u8>, [u8; 32])> = None;
    let mut verified_staged_bytes: Option<Vec<u8>> = None;
    let ooxml = !is_xls && !is_xlsb && !patch_biff && !provider;
    let mut media = StoredImages::default();
    let mut synced_staged = false;
    if let Some(expected_len) = verified_encrypted_len {
        let actual_len = std::fs::metadata(&staged)
            .with_context(|| format!("读取保存产物元数据失败：{}", staged.display()))?
            .len();
        if actual_len != expected_len {
            return Err(anyhow::anyhow!(
                "保存产物完整性校验失败：加密文件长度不符（期望 {expected_len}，实际 {actual_len}），未覆盖 {}",
                path.display()
            ));
        }
        if let Some((_, _, Some(meta))) = pending_decrypted_cache.as_mut() {
            let bytes = std::mem::take(&mut meta.bytes);
            if bytes.len() as u64 == expected_len {
                verified_staged_digest = Some(meta.digest);
                prebuilt_encrypted_bytes = Some((bytes, meta.digest));
            }
        }
    } else if patch_biff {
        if !corrupt_injected
            && let (Some(expected_len), Some(expected_digest)) =
                (patch_biff_staged_len, receipt.biff8_source)
        {
            let actual_len = std::fs::metadata(&staged)
                .with_context(|| format!("读取保存产物元数据失败：{}", staged.display()))?
                .len();
            anyhow::ensure!(
                actual_len == expected_len,
                "BIFF8 暂存文件长度不符（期望 {expected_len}，实际 {actual_len}）"
            );
            verified_staged_digest = Some(expected_digest);
            synced_staged = true;
        } else {
            let d = binary::native::digest(&staged)?;
            anyhow::ensure!(Some(d) == receipt.biff8_source, "BIFF8 暂存文件校验失败");
            verified_staged_digest = Some(d);
        }
    } else if is_xls && !provider && wb.encryption.is_some(){
        let plain=crate::crypto::decrypt(&staged,&wb.encryption.as_ref().unwrap().password)?;
        let package=crate::cfb::Compound::open(plain)?;
        let stream=package.stream_by_path("Workbook").context("加密 XLS 缺工作簿流")?;
        crate::xls_read::verify_biff8_stream(&stream)?;
        let reopened = crate::xls_read::read_biff8_character_fonts(&staged, &stream)?;
        biff_text_io::verify(wb, &reopened)?;
    } else if let Some(source)=receipt.office_source.as_ref() {
        let d = binary::native::digest(&staged)?;
        anyhow::ensure!(d == source.original_digest,"原生暂存文件校验失败");
        if is_xls {
            biff_text_io::verify_provider_output(&staged, wb)?;
        }
        verified_staged_digest = Some(d);
    } else if is_xlsb {
        if !corrupt_injected
            && let (Some(expected_len), Some(expected_digest)) =
                (patch_xlsb_staged_len, receipt.xlsb_source)
        {
            let actual_len = std::fs::metadata(&staged)
                .with_context(|| format!("读取保存产物元数据失败：{}", staged.display()))?
                .len();
            anyhow::ensure!(
                actual_len == expected_len,
                "XLSB 暂存文件长度不符（期望 {expected_len}，实际 {actual_len}）"
            );
            verified_staged_digest = Some(expected_digest);
            synced_staged = true;
        } else {
            let d = binary::native::digest(&staged)?;
            anyhow::ensure!(Some(d) == receipt.xlsb_source, "XLSB 暂存文件校验失败");
            verified_staged_digest = Some(d);
        }
    } else {
        match verify_staged_package(
            &staged,
            verify_trusted,
            is_xls.then_some(wb.as_ref()),
            ooxml.then_some(&mut media),
        ) {
            Ok(bytes_opt) => verified_staged_bytes = bytes_opt,
            Err(e) => {
                return Err(e.context(format!("保存产物完整性校验失败，未覆盖 {}", path.display())));
            }
        }
    }

    if let Some(start) = profile {
        eprintln!("  [save] including validation {:.3}s", start.elapsed().as_secs_f64());
    }
    let need_retain =
        ooxml || (is_xls && !patch_biff && !provider && receipt.office_source.is_none());
    enum DeferredRetain {
        Async {
            scratch: tempfile::TempDir,
            file: std::path::PathBuf,
            bytes: Vec<u8>,
            digest: [u8; 32],
            ooxml_template: bool,
        },
        Ready {
            scratch: tempfile::TempDir,
            file: std::path::PathBuf,
            digest: [u8; 32],
            ooxml_template: bool,
        },
    }
    static NEXT_SAVE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let sequence = NEXT_SAVE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = dir.join(saving_file_name(&name, sequence));
    let active_saving_guard = ActiveSavingFileGuard::register(sequence, &tmp);
    #[cfg(windows)]
    let orig_attrs = {
        use std::os::windows::fs::MetadataExt;
        std::fs::metadata(path)
            .ok()
            .map(|m| m.file_attributes())
            .unwrap_or(0x80) // FILE_ATTRIBUTE_NORMAL
    };
    let _ = std::fs::create_dir_all(dir);
    let same_vol = same_drive_hint(&staged, dir);
    let mut deferred_retain: Option<DeferredRetain> = None;
    let mut cross_vol_bytes: Option<Vec<u8>> = None;
    let mut synced_tmp = false;
    let mut wrote_tmp_already = false;
    let saved_digest = if need_retain {
        let async_max_bytes = same_vol_async_max_bytes();
        if let Some((bytes, digest)) = prebuilt_encrypted_bytes.take() {
            // `crypto::encrypt_with_fingerprint` already built `bytes` in memory, wrote `staged`,
            // and called `sync_all()`. Reusing `bytes` + `digest` avoids immediately reopening
            // `staged` for read (eliminating a ~120ms Defender on-access scan on encrypted CFB).
            let scratch = private_workbook_dir()?;
            let file = scratch
                .path()
                .join("base")
                .with_extension(path.extension().unwrap_or_default());
            if same_vol {
                synced_staged = true;
                deferred_retain = Some(DeferredRetain::Async {
                    scratch,
                    file,
                    bytes,
                    digest,
                    ooxml_template: ooxml,
                });
                digest
            } else {
                let moved_to_retain = std::fs::rename(&staged, &file).is_ok();
                if moved_to_retain {
                    cross_vol_bytes = Some(bytes);
                    deferred_retain = Some(DeferredRetain::Ready {
                        scratch,
                        file,
                        digest,
                        ooxml_template: ooxml,
                    });
                } else {
                    deferred_retain = Some(DeferredRetain::Async {
                        scratch,
                        file,
                        bytes,
                        digest,
                        ooxml_template: ooxml,
                    });
                }
                digest
            }
        } else if !same_vol {
            // 跨卷目标（如从盘 D: HDD / SMB，不限文件大小）：
            // 1) 直接把已在 `%TEMP%` 的暂存文件 O(1) 移入保留目录（零额外写入）；
            // 2) 若已有内存缓存直接写盘，否则用 256 KiB 流式缓冲边拷贝到目标 `.saving-*` 边计算 SHA-256，
            //    彻底消除 30+ MiB `cross_vol_bytes` 全包内存峰值与 >64 MiB 二次复制。
            use sha2::{Digest, Sha256};
            let scratch = private_workbook_dir()?;
            let file = scratch
                .path()
                .join("base")
                .with_extension(path.extension().unwrap_or_default());
            let moved_to_retain = std::fs::rename(&staged, &file).is_ok();
            let read_path = if moved_to_retain {
                file.as_path()
            } else {
                staged.as_path()
            };
            if let Some(cached) = verified_staged_bytes.take() {
                media.update(&cached)?;
                media.finish()?;
                let digest: [u8; 32] = Sha256::digest(&cached).into();
                if moved_to_retain {
                    cross_vol_bytes = Some(cached);
                    deferred_retain = Some(DeferredRetain::Ready {
                        scratch,
                        file,
                        digest,
                        ooxml_template: ooxml,
                    });
                } else {
                    deferred_retain = Some(DeferredRetain::Async {
                        scratch,
                        file,
                        bytes: cached,
                        digest,
                        ooxml_template: ooxml,
                    });
                }
                digest
            } else {
                let digest = match stream_copy_with_sha256(read_path, &tmp, &mut media) {
                    Ok(d) => d,
                    Err(e) => {
                        discard_new_file(&tmp, &e);
                        invalidate_sweep_throttle(dir, &name);
                        return Err(e.context(format!("写入 {} 失败", path.display())));
                    }
                };
                wrote_tmp_already = true;
                synced_tmp = true;
                if moved_to_retain {
                    deferred_retain = Some(DeferredRetain::Ready {
                        scratch,
                        file,
                        digest,
                        ooxml_template: ooxml,
                    });
                } else {
                    if let Err(e) = std::fs::copy(&staged, &file) {
                        let _ = std::fs::remove_file(&tmp);
                        invalidate_sweep_throttle(dir, &name);
                        return Err(anyhow::Error::new(e)
                            .context(format!("保留保存基准失败 {}", file.display())));
                    }
                    deferred_retain = Some(DeferredRetain::Ready {
                        scratch,
                        file,
                        digest,
                        ooxml_template: ooxml,
                    });
                }
                digest
            }
        } else if std::fs::metadata(&staged).is_ok_and(|m| m.len() <= async_max_bytes) {
            use sha2::{Digest, Sha256};
            use std::io::Read;
            let scratch = private_workbook_dir()?;
            let file = scratch
                .path()
                .join("base")
                .with_extension(path.extension().unwrap_or_default());
            let bytes = if let Some(cached) = verified_staged_bytes.take() {
                let f = std::fs::OpenOptions::new().write(true).open(&staged)?;
                sync_save_file(&f)?;
                synced_staged = true;
                drop(f);
                cached
            } else {
                let mut f = std::fs::OpenOptions::new().read(true).write(true).open(&staged)?;
                let cap = f.metadata().map(|m| m.len() as usize).unwrap_or(0);
                let mut bytes = Vec::with_capacity(cap);
                f.read_to_end(&mut bytes)?;
                // 替换原文件前刷盘，降低断电导致目录项已改名但数据未落盘的风险；
                // 提前在同卷暂存文件上完成 sync_all，避免 rename 后二次写打开 `.saving-*` 触发杀软重扫。
                sync_save_file(&f)?;
                synced_staged = true;
                drop(f);
                bytes
            };
            media.update(&bytes)?;
            media.finish()?;
            let digest: [u8; 32] = Sha256::digest(&bytes).into();
            deferred_retain = Some(DeferredRetain::Async {
                scratch,
                file,
                bytes,
                digest,
                ooxml_template: ooxml,
            });
            digest
        } else {
            let scratch = private_workbook_dir()?;
            let file = scratch
                .path()
                .join("base")
                .with_extension(path.extension().unwrap_or_default());
            let digest = retain_and_sync_large_same_vol(&staged, &file, &mut media)?;
            synced_staged = true;
            deferred_retain = Some(DeferredRetain::Ready {
                scratch,
                file,
                digest,
                ooxml_template: ooxml,
            });
            digest
        }
    } else if let Some(d) = verified_staged_digest {
        d
    } else {
        binary::native::digest(&staged)?
    };
    if wrote_tmp_already {
        // Cross-volume streaming copy already wrote and synced `tmp`.
    } else if let Some(bytes) = cross_vol_bytes.take() {
        let write_res = (|| -> Result<()> {
            use std::io::Write;
            let mut out = std::fs::File::create_new(&tmp)?;
            out.write_all(&bytes)?;
            sync_save_file(&out)
        })();
        drop(bytes);
        if let Err(e) = write_res {
            discard_new_file(&tmp, &e);
            invalidate_sweep_throttle(dir, &name);
            return Err(e.context(format!("写入 {} 失败", path.display())));
        }
        synced_tmp = true;
    } else if same_vol && move_to_new(&staged, &tmp).is_ok() {
        synced_tmp = synced_staged;
    } else if let Some(DeferredRetain::Async { bytes, .. }) = deferred_retain.as_ref() {
        let write_res = (|| -> Result<()> {
            use std::io::Write;
            let mut out = std::fs::File::create_new(&tmp)?;
            out.write_all(bytes)?;
            sync_save_file(&out)
        })();
        if let Err(e) = write_res {
            discard_new_file(&tmp, &e);
            invalidate_sweep_throttle(dir, &name);
            return Err(e.context(format!("写入 {} 失败", path.display())));
        }
        synced_tmp = true;
        // 若 rename 到目标目录失败（如挂载点跨卷），staged 仍在 `%TEMP%`，顺手 O(1) 移入保留目录免后台重写。
        if let Some(DeferredRetain::Async {
            scratch,
            file,
            bytes,
            digest,
            ooxml_template,
        }) = deferred_retain.take()
        {
            if std::fs::rename(&staged, &file).is_ok() {
                drop(bytes);
                deferred_retain = Some(DeferredRetain::Ready {
                    scratch,
                    file,
                    digest,
                    ooxml_template,
                });
            } else {
                deferred_retain = Some(DeferredRetain::Async {
                    scratch,
                    file,
                    bytes,
                    digest,
                    ooxml_template,
                });
            }
        }
    } else {
        let copy_res = std::fs::File::create_new(&tmp).and_then(|mut out| {
            std::io::copy(&mut std::fs::File::open(&staged)?, &mut out).map(|_| ())
        });
        if let Err(e) = copy_res {
            let e = anyhow::Error::new(e);
            discard_new_file(&tmp, &e);
            invalidate_sweep_throttle(dir, &name);
            return Err(e.context(format!("写入 {} 失败", path.display())));
        }
    }
    // 跨卷复制或未提前刷盘时，在替换原文件前对 tmp 刷盘
    if !synced_tmp {
        let sync_result = std::fs::File::options().write(true).open(&tmp)
            .context("无法打开保存临时文件进行刷盘")
            .and_then(|file| sync_save_file(&file));
        if let Err(error) = sync_result {
            let _ = std::fs::remove_file(&tmp);
            invalidate_sweep_throttle(dir, &name);
            return Err(error.context(format!("写入 {} 失败", path.display())));
        }
    }
    // 立即清理隐藏暂存目录，保证进入替换窗口（含 SC_SAVE_PAUSE_MS）及函数退出前零残留
    drop(build_scratch);
    // 验收专用：SC_SAVE_PAUSE_MS 让「临时文件已写好、还没替换」的窗口可控制，
    // 用于模拟保存过程中进程被强杀（不是物理断电）。未设置时零影响。
    let pause_ms = std::env::var("SC_SAVE_PAUSE_MS")
        .ok()
        .and_then(|ms| ms.trim().parse::<u64>().ok());
    #[cfg(windows)]
    if pause_ms.is_some() {
        set_win_file_attrs(&tmp, 0x02); // FILE_ATTRIBUTE_HIDDEN：写入与等待期间对资源管理器隐藏
    }

    if let Some(ms) = pause_ms {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }

    #[cfg(windows)]
    if pause_ms.is_some() || ((orig_attrs & !0x21) != 0 && orig_attrs != 0x80) {
        set_win_file_attrs(&tmp, orig_attrs & !0x01); // rename 前恢复目标文件原有可见属性（去掉只读位）
    }

    let replace_staged = || {
        #[cfg(test)]
        if let Some((code, remaining)) = TEST_REPLACE_ERR.with(|c| c.get())
            && remaining > 0
        {
            TEST_REPLACE_ERR.with(|c| {
                c.set((remaining > 1).then_some((code, remaining - 1)));
            });
            return Err(std::io::Error::from_raw_os_error(code));
        }
        target.commit(&tmp, saved_digest)
    };
    // Recheck an in-place note edit after serializing: another editor may have
    // saved the comments while the private package was being built or verified.
    if !provider && !is_xls && wb.source_encryption.is_none() && wb.sheets.iter().any(|s| s.notes_dirty)
        && wb.path.as_ref().is_some_and(|base| same_file(base, path))
    {
        if let Err(err) = delta::verify_note_sources(path, wb) {
            let _ = std::fs::remove_file(&tmp);
            invalidate_sweep_throttle(dir, &name);
            return Err(err);
        }
    }
    let target_readonly = std::fs::metadata(path).is_ok_and(|m| m.permissions().readonly());
    // 短暂的杀毒扫描、索引和共享锁可能阻止 Windows 替换文件。只重试完整的
    // 比对与原子替换。即便允许写入，也不能向其他读者正在读取的原件分段写入。
    let mut replace_res = replace_staged();
    let had_retry = replace_res.is_err();
    if !target_readonly {
        for wait_ms in [15u64, 25, 40, 60, 90, 120, 150, 180] {
            if !replace_res.as_ref().is_err_and(is_retryable_replace_lock_error) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(wait_ms));
            replace_res = replace_staged();
        }
    }

    // 无论替换成功还是失败，一律清理本次 `.saving-*` 临时文件；目录级历史残留扫描按目录节流，
    // 但在替换出错、经历重试或清理本次临时文件异常时立即执行一次全量扫描。
    let tmp_cleanup_err = std::fs::remove_file(&tmp)
        .err()
        .is_some_and(|e| e.kind() != std::io::ErrorKind::NotFound);
    drop(active_saving_guard);
    let force_sweep = replace_res.is_err() || had_retry || tmp_cleanup_err;
    sweep_stale_saving_files_throttled(dir, &name, None, force_sweep);

    match replace_res {
        Ok(()) => {
            if let Some(retain) = deferred_retain {
                match retain {
                    DeferredRetain::Ready {
                        scratch,
                        file,
                        digest,
                        ooxml_template,
                    } => {
                        let _kept = scratch.keep();
                        receipt.package_revision = Some(crate::model::PackageSource::new(
                            path.to_owned(),
                            digest,
                            ooxml_template,
                            crate::model::BasePackage::retained_temp(file),
                        ));
                    }
                    DeferredRetain::Async {
                        scratch,
                        file,
                        bytes,
                        digest,
                        ooxml_template,
                    } => {
                        let _kept = scratch.keep();
                        receipt.package_revision = Some(crate::model::PackageSource::new(
                            path.to_owned(),
                            digest,
                            ooxml_template,
                            crate::model::BasePackage::retained_temp_async(file, bytes),
                        ));
                    }
                }
            }
            if let Some((pw, plain, cfb_meta)) = pending_decrypted_cache {
                let meta_pair = cfb_meta.map(|m| (m.len, m.fingerprint));
                decrypted_cache_put_with_meta(path, &pw, plain, meta_pair, Some(saved_digest));
            } else {
                decrypted_cache_invalidate(path);
            }
            if is_xls && !provider {
                receipt.xls_columns = crate::xls_layout::ColumnOrigins::capture(wb, saved_digest, !patch_biff);
            }
            Ok(receipt)
        }
        Err(e) => Err(classify_replace_failure(path, e)),
    }
}

/// 保存：原文件带打开密码时，先写明文到临时文件，再加密回目标路径。
pub fn save(path: &Path, wb: &Workbook) -> Result<()> {
    save_atomic(path, wb)
}

#[cfg(test)]
thread_local! {
    static OPEN_RETAIN_STARTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static XLS_BG_RETAIN_STARTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Retain a shared read-only `ArchiveBytes` (e.g. Windows mmap) to `%TEMP%` and compute its
/// SHA-256 digest asynchronously off the open path. Releases the mmap handle immediately when
/// done or cancelled.
fn retain_package_async_open(
    path: &Path,
    source: std::sync::Arc<sheets::ArchiveBytes<'static>>,
) -> Result<crate::model::PackageSource> {
    #[cfg(test)]
    OPEN_RETAIN_STARTS.with(|c| c.set(c.get() + 1));
    let scratch = private_workbook_dir()?;
    let file = scratch
        .path()
        .join("base")
        .with_extension(path.extension().unwrap_or_default());
    let _kept = scratch.keep();
    Ok(crate::model::PackageSource::new_async(
        path.to_owned(),
        true,
        crate::model::BasePackage::retained_temp_async_hashed(file, path, source),
    ))
}

/// Keep an exact read-only template even if Excel or a sync client later
/// overwrites the public path. Encrypted workbooks are retained as ciphertext.
fn retain_package_from_bytes_async(
    path: &Path,
    bytes: Vec<u8>,
    digest: [u8; 32],
    ooxml_template: bool,
) -> Result<crate::model::PackageSource> {
    let scratch = private_workbook_dir()?;
    let file = scratch
        .path()
        .join("base")
        .with_extension(path.extension().unwrap_or_default());
    let _kept = scratch.keep();
    Ok(crate::model::PackageSource::new(
        path.to_owned(),
        digest,
        ooxml_template,
        crate::model::BasePackage::retained_temp_async(file, bytes),
    ))
}

fn retain_package(path: &Path, mut input: impl std::io::Read) -> Result<crate::model::PackageSource> {
    use sha2::{Digest, Sha256};
    use std::io::Write;
    let scratch = private_workbook_dir()?;
    let file = scratch.path().join("base").with_extension(path.extension().unwrap_or_default());
    let mut output = std::fs::File::create(&file)?;
    let mut hash = Sha256::new();
    let mut block = vec![0; 256 * 1024];
    loop {
        let n = input.read(&mut block)?;
        if n == 0 { break; }
        output.write_all(&block[..n])?;
        hash.update(&block[..n]);
    }
    drop(output);
    let _kept = scratch.keep();
    Ok(crate::model::PackageSource::new(
        path.to_owned(),
        hash.finalize().into(),
        true,
        crate::model::BasePackage::retained_temp(file),
    ))
}

/// RAII handle to an owner-only private scratch directory (`cellan-workbook-<pid>-*`) under `%TEMP%`.
pub type PrivateWorkbookDir = tempfile::TempDir;

pub fn private_workbook_dir() -> Result<PrivateWorkbookDir> {
    let base_tmp = std::env::temp_dir();
    let _ = std::fs::create_dir_all(&base_tmp);
    let mut builder = tempfile::Builder::new();
    let prefix = format!("cellan-workbook-{}-", std::process::id());
    builder.prefix(&prefix);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    let directory=builder
        .tempdir_in(&base_tmp)
        .or_else(|_| {
            let _ = std::fs::create_dir_all(&base_tmp);
            builder.tempdir()
        })
        .context("无法创建本机工作簿临时目录")?;
    #[cfg(windows)]
    crate::office_compat::restrict_scratch(directory.path())?;
    Ok(directory)
}

/// 进程启动时清理上次异常退出/崩溃遗留在 `%TEMP%` 的 `cellan-workbook-*` 临时明文目录。
/// 仅清理已退出进程或超过 1 小时的无 PID 旧目录，不影响其他正在运行的 CELLAN 实例。
pub fn cleanup_stale_workbook_temp_dirs() {
    let base_tmp = std::env::temp_dir();
    let Ok(rd) = std::fs::read_dir(&base_tmp) else {
        return;
    };
    let my_pid = std::process::id();
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let Some(rest) = name.strip_prefix("cellan-workbook-") else {
            continue;
        };
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let pid_opt = rest
            .split_once('-')
            .and_then(|(p, _)| p.parse::<u32>().ok());
        let stale = match pid_opt {
            Some(pid) if pid == my_pid => false,
            Some(pid) => !is_process_alive(pid),
            None => std::fs::metadata(&path)
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age > std::time::Duration::from_secs(3600)),
        };
        if stale {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

#[cfg(windows)]
pub fn is_process_alive(pid: u32) -> bool {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut core::ffi::c_void;
        fn GetExitCodeProcess(handle: *mut core::ffi::c_void, code: *mut u32) -> i32;
        fn CloseHandle(handle: *mut core::ffi::c_void) -> i32;
    }
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const STILL_ACTIVE: u32 = 259;
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            // 仅 ERROR_INVALID_PARAMETER 表示该 PID 不存在，拒绝访问等情况保留文件。
            return std::io::Error::last_os_error().raw_os_error() != Some(87);
        }
        let mut code = 0u32;
        let ok = GetExitCodeProcess(h, &mut code) != 0;
        CloseHandle(h);
        !ok || code == STILL_ACTIVE
    }
}

#[cfg(not(windows))]
pub fn is_process_alive(_pid: u32) -> bool {
    false
}

/// 有界解密明文包会话缓存：保存加密文件时免去再次对未变动的源文件跑 10 万轮 SHA-512 解密。
/// 缓存键同时绑定规范路径、文件大小、修改时间、首尾字节指纹与口令 SHA-256，任何外部改写或换密码都会自动失效。
struct DecryptedCacheEntry {
    canon_path: std::path::PathBuf,
    len: u64,
    modified: Option<std::time::SystemTime>,
    fingerprint: [u8; 32],
    encrypted_digest: Option<[u8; 32]>,
    pw_digest: [u8; 32],
    plain: std::sync::Arc<Vec<u8>>,
}

const DECRYPTED_CACHE_CAP: usize = 4;
const DECRYPTED_CACHE_MAX_BYTES: usize = 64 * 1024 * 1024;

fn decrypted_cache() -> &'static std::sync::Mutex<Vec<DecryptedCacheEntry>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<Vec<DecryptedCacheEntry>>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(Vec::with_capacity(DECRYPTED_CACHE_CAP)))
}

fn cache_canon_path(path: &Path) -> std::path::PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

fn password_digest(password: &str) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut d = Sha256::new();
    d.update(password.as_bytes());
    d.finalize().into()
}

fn encrypted_file_key(path: &Path) -> Option<(std::path::PathBuf, u64, Option<std::time::SystemTime>, [u8; 32])> {
    use sha2::{Digest, Sha256};
    use std::io::{Read, Seek, SeekFrom};
    let canon = cache_canon_path(path);
    let mut f = std::fs::File::open(&canon).ok()?;
    let meta = f.metadata().ok()?;
    let len = meta.len();
    let modified = meta.modified().ok();
    let mut hasher = Sha256::new();
    hasher.update(len.to_le_bytes());
    let mut head = [0u8; 8192];
    let hn = f.read(&mut head).ok()?;
    hasher.update(&head[..hn]);
    if len > 8192 {
        let tail_start = len.saturating_sub(4096).max(hn as u64);
        if f.seek(SeekFrom::Start(tail_start)).is_ok() {
            let mut tail = [0u8; 4096];
            if let Ok(tn) = f.read(&mut tail) {
                hasher.update(&tail[..tn]);
            }
        }
    }
    Some((canon, len, modified, hasher.finalize().into()))
}

fn decrypted_cache_get(path: &Path, password: &str) -> Option<std::sync::Arc<Vec<u8>>> {
    let (canon, len, modified, fingerprint) = encrypted_file_key(path)?;
    let pw_digest = password_digest(password);
    let mut guard = decrypted_cache().lock().ok()?;
    let pos = guard.iter().position(|e| {
        e.canon_path == canon
            && e.len == len
            && e.modified == modified
            && e.fingerprint == fingerprint
            && e.pw_digest == pw_digest
    })?;
    let entry = guard.remove(pos);
    let plain = std::sync::Arc::clone(&entry.plain);
    guard.push(entry);
    Some(plain)
}

fn decrypted_cache_get_by_digest(
    digest: [u8; 32],
    password: &str,
) -> Option<std::sync::Arc<Vec<u8>>> {
    let pw_digest = password_digest(password);
    let mut guard = decrypted_cache().lock().ok()?;
    let pos = guard
        .iter()
        .position(|e| e.encrypted_digest == Some(digest) && e.pw_digest == pw_digest)?;
    let entry = guard.remove(pos);
    let plain = std::sync::Arc::clone(&entry.plain);
    guard.push(entry);
    Some(plain)
}

fn decrypted_cache_put(path: &Path, password: &str, plain: Vec<u8>) {
    decrypted_cache_put_with_meta(path, password, plain, None, None);
}

fn decrypted_cache_put_with_meta(
    path: &Path,
    password: &str,
    plain: Vec<u8>,
    known_meta: Option<(u64, [u8; 32])>,
    encrypted_digest: Option<[u8; 32]>,
) {
    if plain.len() > DECRYPTED_CACHE_MAX_BYTES {
        return;
    }
    let Some((canon_path, len, modified, fingerprint)) = (match known_meta {
        Some((expected_len, fp)) => {
            let canon = cache_canon_path(path);
            let meta = std::fs::metadata(&canon).ok();
            match meta {
                Some(m) if m.len() == expected_len => Some((canon, expected_len, m.modified().ok(), fp)),
                _ => encrypted_file_key(path),
            }
        }
        None => encrypted_file_key(path),
    }) else {
        return;
    };
    let pw_digest = password_digest(password);
    let Ok(mut guard) = decrypted_cache().lock() else {
        return;
    };
    guard.retain(|e| e.canon_path != canon_path);
    if guard.len() >= DECRYPTED_CACHE_CAP {
        guard.remove(0);
    }
    guard.push(DecryptedCacheEntry {
        canon_path,
        len,
        modified,
        fingerprint,
        encrypted_digest,
        pw_digest,
        plain: std::sync::Arc::new(plain),
    });
}

fn decrypted_cache_invalidate(path: &Path) {
    let canon = cache_canon_path(path);
    if let Ok(mut guard) = decrypted_cache().lock() {
        guard.retain(|e| e.canon_path != canon);
    }
}

pub(crate) fn invalidate_decrypted_cache_for_path(path: &Path) {
    decrypted_cache_invalidate(path);
}

/// 把当前已加载的 OOXML 文件分离为独立的只读保真基准包（用于文档恢复等需要清空 `wb.path` 强制另存为的场景）。
///
/// 复制原始包至私有临时目录 `cellan-workbook-<pid>-...` 并挂载到 `wb.base_package`，随后清空 `wb.path`，
/// 确保在恢复草稿被清理后仍能完整保留原 VBA 宏工程及其他未建模 OOXML 部件；另存成功或关闭文档时自动回收。
pub fn detach_as_base_package(wb: &mut Workbook, source_path: &Path) -> Result<()> {
    if !source_path.is_file() {
        anyhow::bail!("保真基准文件不存在：{}", source_path.display());
    }
    let ext = source_path
        .extension()
        .and_then(|e| e.to_str())
        .filter(|e| !e.is_empty())
        .unwrap_or(if wb.has_vba { "xlsm" } else { "xlsx" });
    let scratch = private_workbook_dir()?;
    let copy_path = scratch.path().join(format!("recovered-base.{ext}"));
    // The copy must hold the bytes this workbook was read from. A file replaced in between would
    // lend its own sheets to the next save.
    let opened = wb
        .path
        .as_deref()
        .is_some_and(|p| same_file(p, source_path))
        .then(|| wb.shared_disk_digest_for_current_path())
        .flatten();
    let same_version = |path: &Path| -> Result<()> {
        if let Some(opened) = opened {
            anyhow::ensure!(
                SaveTarget::capture(path)?.expected_digest() == Some(opened),
                "文件在读取期间被更换，请重新选择"
            );
        }
        Ok(())
    };
    if wb.document_signature_source.is_some() {
        same_version(source_path)?;
        let is_ooxml_encrypted = crate::crypto::is_encrypted(source_path)
            && cfb::open(source_path)
                .is_ok_and(|cf| cf.is_stream("EncryptedPackage") && cf.is_stream("EncryptionInfo"));
        if is_ooxml_encrypted {
            let enc = wb
                .source_encryption
                .as_ref()
                .or(wb.encryption.as_ref())
                .context("缺少加密签名原件的打开密码")?
                .clone();
            let plain_signed = scratch.path().join(format!("signed-plain.{ext}"));
            let plain_unsigned = scratch.path().join(format!("unsigned-plain.{ext}"));
            if let Some(plain) = decrypted_cache_get(source_path, &enc.password) {
                std::fs::write(&plain_signed, plain.as_slice()).with_context(|| {
                    format!("无法写出加密签名原件明文 {}", source_path.display())
                })?;
            } else {
                crate::crypto::decrypt_to_file_cached(
                    source_path,
                    &plain_signed,
                    &enc.password,
                    Some(wb.crypto_keys()),
                )
                .with_context(|| format!("无法解密签名原件 {}", source_path.display()))?;
            }
            let strip_res = crate::document_sign::unsigned_copy(&plain_signed, &plain_unsigned)
                .with_context(|| format!("无法剥离加密基准包签名 {}", source_path.display()));
            let _ = std::fs::remove_file(&plain_signed);
            strip_res?;
            let unsigned_len = std::fs::metadata(&plain_unsigned)
                .map(|m| m.len())
                .unwrap_or(u64::MAX);
            if unsigned_len <= DECRYPTED_CACHE_MAX_BYTES as u64 {
                let unsigned_bytes = std::fs::read(&plain_unsigned)?;
                let _ = std::fs::remove_file(&plain_unsigned);
                crate::crypto::encrypt(&copy_path, &unsigned_bytes, &enc).with_context(|| {
                    format!("无法重新加密无签名基准包 {}", source_path.display())
                })?;
                decrypted_cache_put(&copy_path, &enc.password, unsigned_bytes);
            } else {
                let enc_res = crate::crypto::encrypt_file_cached(
                    &copy_path,
                    None,
                    &plain_unsigned,
                    &enc,
                    Some(wb.crypto_keys()),
                )
                .with_context(|| format!("无法重新加密无签名基准包 {}", source_path.display()));
                let _ = std::fs::remove_file(&plain_unsigned);
                enc_res?;
            }
        } else {
            crate::document_sign::unsigned_copy(source_path, &copy_path)
                .with_context(|| format!("无法剥离恢复基准包签名 {}", source_path.display()))?;
        }
        same_version(source_path)?;
        wb.document_signature_source = None;
    } else {
        std::fs::copy(source_path, &copy_path)
            .with_context(|| format!("无法保留恢复基准包 {}", source_path.display()))?;
        same_version(&copy_path)?;
        // 若为加密文档，把内存解密缓存一并迁移到新基准路径键下，避免后续保存重复解密
        if let Some(enc) = wb.source_encryption.as_ref().or(wb.encryption.as_ref()) {
            if let Some(plain) = decrypted_cache_get(source_path, &enc.password) {
                decrypted_cache_put(&copy_path, &enc.password, plain.to_vec());
            }
        }
    }
    let _kept_dir = scratch.keep();
    wb.package_revision = Default::default();
    wb.base_package = Some(crate::model::BasePackage::retained_temp(copy_path));
    wb.path = None;
    Ok(())
}

/// 把刚读入的模板文件变成全新工作簿：没有路径、不带修改记录，相对外部链接改为绝对地址。
/// 原文件只读取，不会被之后的保存写到。
pub fn detach_as_new_document(mut wb: Workbook, source_path: &Path, title: &str) -> Result<Workbook> {
    crate::xlinks::detach_links_from_path(&mut wb.links, source_path);
    detach_as_base_package(&mut wb, source_path)?;
    let audit = &mut wb.audit;
    if audit.log.take().is_some() | audit.stripped_marker.take().is_some() | audit.parse_error.take().is_some() {
        // 基准包里还留着记录，首次保存时一并清除。
        audit.strip_on_save = true;
    }
    wb.draft_title = Some(title.to_owned());
    Ok(wb)
}

#[cfg(test)]
std::thread_local! {
    static RETURNED_MEMORY_DELTA: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Pure in-memory encrypted delta fast path: when an encrypted workbook's cached plaintext ZIP
/// is already in RAM and only cell/style edits occurred (no structural/VBA/pivot/audit/post-delta
/// patches), apply the delta directly in memory, verify in memory, build the receipt in memory,
/// and encrypt directly to `path` without writing any temporary plaintext file to `%TEMP%`.
fn try_save_encrypted_delta_in_memory(
    path: &Path,
    logical_target: &Path,
    wb: &Workbook,
    base_bytes: &[u8],
    enc: &crate::crypto::EncryptionSettings,
    pending_cache: Option<&mut Option<(String, Vec<u8>, Option<crate::crypto::EncryptedStageMeta>)>>,
) -> Result<Option<SaveReceipt>> {
    if std::env::var_os("SC_CORRUPT_TMP").is_some()
        || std::env::var_os("SC_FAIL_SAVE_STEP").is_some()
        || wb.load_incomplete
        || wb.has_vba
        || wb.office_source.is_some()
        || !wb.sources.is_empty()
        || !wb.links.is_empty()
        || wb.links_removed
        || wb
            .pivots
            .iter()
            .any(|p| p.needs_rebuild(wb) || p.imported_part.is_some())
        || !wb.external_pivots.is_empty()
        || !wb.pivots_removed_parts.is_empty()
        || !wb.pivot_calc_fields.is_empty()
        || !wb.pivot_shifts.is_empty()
        || !wb.unsaved_shifts().is_empty()
        || wb.names_dirty
        || wb.protection_dirty
        || wb.file_sharing_dirty
        || wb.active_sheet_dirty
        || wb.audit.log.is_some()
        || wb.audit.strip_on_save
        || wb.audit.has_anomaly()
        || !wb.cell_images.is_empty()
        || !wb.retired_cell_images.is_empty()
        || wb.cell_images_dirty
        || !wb.save_compaction.is_empty()
        || wb.precision_as_displayed
        || wb.sheets.iter().any(|sh| !sh.native_images.is_empty())
        || rich_errors::workbook_has_modern_errors(wb)
    {
        return Ok(None);
    }
    let logical_ext = {
        let name = path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        let logical = match name.strip_prefix(".~").and_then(|r| r.split_once(".saving-")) {
            Some((head, _)) => head.to_string(),
            None => name,
        };
        std::path::Path::new(&logical)
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase())
    };
    if logical_ext.as_deref() != Some("xlsx") {
        return Ok(None);
    }
    let all_sheets_clean_for_mem = !wb.sheets.is_empty()
        && wb.sheets.iter().all(|s| {
            s.source_part.is_some()
                && s.source_cells.is_some()
                && !s.hidden
                && !s.very_hidden
                && !s.cf_dirty
                && !s.dv_dirty
                && s.dv.iter().all(|v| {
                    !v.multi_select && !v.pill_style && v.option_colors.is_empty() && !v.cascade_clear
                })
                && !s.charts_dirty
                && s.deleted_charts.is_empty()
                && s.charts.iter().all(|c| {
                    !c.part.is_empty() && !c.content_dirty && c.ref_fixes.is_empty()
                })
                && !s.tables_dirty
                && !s.notes_dirty
                && !s.threads_dirty
                && !s.rich_dirty
                && !s.protect_dirty
                && !s.protected_ranges_dirty
                && !s.view_dirty
                && !s.tab_color_dirty
                && !s.outline_pr_dirty
                && !s.scenarios_dirty
                && !s.ignored_errors_dirty
                && !s.sparklines_dirty
                && !s.textboxes_dirty
                // A changed source cell also changes the text cached in its linked shape.
                && !crate::textbox::has_linked_text(s)
                && !s.foreign_anchors_dirty
                && !s.pictures_dirty
                && !s.hyperlinks_dirty
                && !s.layout_dirty
                && !s.freeze_dirty
                && !s.filter_dirty
                && !s.page_dirty
                && s.source_cells
                    .as_ref()
                    .is_some_and(|src| src.manual_hidden_unchanged(s))
                && !s.has_in_place_advanced_filter(&wb.styles, wb.date_system)
        });
    if !all_sheets_clean_for_mem {
        return Ok(None);
    }
    let Ok(mut base_zip) = zip::ZipArchive::new(std::io::Cursor::new(base_bytes)) else {
        return Ok(None);
    };
    if base_zip.index_for_name("xl/workbook.xml").is_none()
        || base_zip.index_for_name("xl/vbaProject.bin").is_some()
        || base_zip.index_for_name("xl/cellimages.xml").is_some()
        || base_zip
            .file_names()
            .flatten()
            .any(|n| n.starts_with("xl/richData/"))
    {
        return Ok(None);
    }
    let Ok(wb_xml) = read_zip_text(&mut base_zip, "xl/workbook.xml") else {
        return Ok(None);
    };
    if wb_xml.contains("_sc_src_")
        || crate::external::has_source_parts(&mut base_zip)
        || crate::patch::date1904_xml(&wb_xml) != wb.date_system.is_1904()
        || crate::patch::calc_manual_xml(&wb_xml) != wb.calc_manual
        || crate::patch::set_calc_iteration(
            &wb_xml,
            wb.calc_iterate,
            wb.calc_max_iterations,
            wb.calc_max_change,
        ) != wb_xml
        || wb_xml.contains("state=")
    {
        return Ok(None);
    }
    let edited_sheets: Vec<&str> = wb
        .sheets
        .iter()
        .filter(|s| s.cell_data_needs_save())
        .map(|s| s.name.as_str())
        .collect();
    if !edited_sheets.is_empty()
        && wb.sheets.iter().any(|s| {
            s.charts.iter().any(|ch| {
                crate::chart_write::chart_references_any_sheet(ch, &s.name, &edited_sheets)
            })
        })
    {
        return Ok(None);
    }
    let mut compat_probe = wb_xml.clone();
    if crate::patch::set_displayed_precision(&mut compat_probe, wb.precision_as_displayed).is_err()
        || crate::patch::set_compatibility_version(&mut compat_probe, wb.compatibility_version).is_err()
        || compat_probe != wb_xml
    {
        return Ok(None);
    }
    let Ok(ct_xml) = read_zip_text(&mut base_zip, "[Content_Types].xml") else {
        return Ok(None);
    };
    if !ct_xml.contains("application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml")
    {
        return Ok(None);
    }
    let rels_xml = read_zip_text(&mut base_zip, "xl/_rels/workbook.xml.rels").ok();
    let targets = crate::patch::sheet_targets_xml(Some(&wb_xml), rels_xml.as_deref());
    if targets.len() != wb.sheets.len()
        || !wb.sheets.iter().all(|s| {
            targets
                .get(&s.name)
                .is_some_and(|p| s.source_part.as_deref() == Some(p.as_str()))
        })
    {
        return Ok(None);
    }
    // Check base sheet order matches wb.sheets order (structure::prepare_base would reorder otherwise).
    let base_order: Vec<String> = roxmltree::Document::parse(&wb_xml)
        .ok()
        .map(|doc| crate::xml_scope::sheet_names(&doc))
        .unwrap_or_default();
    if base_order.len() != wb.sheets.len()
        || base_order
            .iter()
            .zip(&wb.sheets)
            .any(|(b, s)| b != &s.name)
    {
        return Ok(None);
    }
    drop(base_zip);

    let needs_delta = wb.sheets.iter().any(|s| {
        s.cell_data_needs_save()
            || s.styles_dirty
            || s.row_styles_dirty
            || s.col_styles_dirty
            || s.merges_dirty
            || !s.style_edits.is_empty()
    });
    let mut saved_styles = None;
    let mut plain_bytes = Vec::new();
    let (used_delta, trusted_parts, style_xf_updates) = if needs_delta {
        let summary = delta::write_to_memory(base_bytes, wb, &mut saved_styles, &mut plain_bytes)?;
        if !summary.patched {
            return Ok(None);
        }
        (true, summary.trusted_parts, summary.style_xf_updates)
    } else {
        plain_bytes.extend_from_slice(base_bytes);
        (
            false,
            std::collections::HashMap::new(),
            std::collections::HashMap::new(),
        )
    };
    let mut pre_encrypt_trusted = collect_trusted_signatures(wb);
    pre_encrypt_trusted.extend(trusted_parts.iter().map(|(k, &v)| (k.clone(), v)));
    verify_saved_zip_reader(
        std::io::Cursor::new(plain_bytes.as_slice()),
        Some(&pre_encrypt_trusted),
    )
    .context("加密前的内存明文未通过完整性校验")?;
    let write = CellWrite {
        styles: saved_styles,
        used_delta,
        cell_xfs_preserved: true,
        created_charts: std::collections::HashMap::new(),
        trusted_parts,
        style_xf_updates,
        rebuilt_non_canonical_xfs: std::collections::HashMap::new(),
        updated_clean_shells: std::collections::HashMap::new(),
        ..Default::default()
    };
    let mut out_zip = zip::ZipArchive::new(std::io::Cursor::new(plain_bytes.as_slice()))?;
    let receipt = package_receipt_from_zip(&mut out_zip, wb, write)?;
    drop(out_zip);
    let cfb_meta = crate::crypto::encrypt_with_fingerprint_cached(
        path,
        Some(logical_target),
        &plain_bytes,
        enc,
        Some(wb.crypto_keys()),
    )?;
    if let Some(slot) = pending_cache {
        *slot = Some((enc.password.clone(), plain_bytes, cfb_meta));
    } else {
        let (meta_pair, enc_digest) = match cfb_meta {
            Some(m) => (Some((m.len, m.fingerprint)), Some(m.digest)),
            None => (None, None),
        };
        decrypted_cache_put_with_meta(path, &enc.password, plain_bytes, meta_pair, enc_digest);
    }
    Ok(Some(receipt))
}

fn write_ooxml_with_cache(
    path: &Path,
    logical_target: &Path,
    wb: &mut Cow<'_, Workbook>,
    pending_cache: Option<&mut Option<(String, Vec<u8>, Option<crate::crypto::EncryptedStageMeta>)>>,
    extra_trusted: Option<&mut std::collections::HashMap<String, (u32, u64)>>,
) -> Result<SaveReceipt> {
    if wb.encryption.is_none() && wb.source_encryption.is_none() {
        wb.crypto_keys().clear();
        let write = save_plain_base(path, wb, None)?;
        if let Some(trusted) = extra_trusted {
            trusted.extend(write.trusted_parts.iter().map(|(k, &v)| (k.clone(), v)));
        }
        if pending_cache.is_none() {
            decrypted_cache_invalidate(path);
        }
        return package_receipt(path, wb, write);
    }
    let revision_source = wb.package_revision.template(wb.path.as_deref());
    let revision_digest = revision_source.as_ref().and_then(|s| s.wait_digest());
    // Fast path: match retained encrypted base by its verified SHA-256 digest without opening
    // the temp CFB copy on disk (eliminates both a Defender scan and 100k-round SHA-512 decrypt).
    let cached_by_digest = if wb.office_source.is_none()
        && !wb.load_incomplete
        && let Some(digest) = revision_digest
        && let Some(credentials) = wb.source_encryption.as_ref().or(wb.encryption.as_ref())
    {
        decrypted_cache_get_by_digest(digest, &credentials.password)
    } else {
        None
    };
    let mut pending_cache = pending_cache;
    if let (Some(cached), Some(enc)) = (cached_by_digest.as_ref(), wb.encryption.as_ref()) {
        if let Some(receipt) = try_save_encrypted_delta_in_memory(
            path,
            logical_target,
            wb,
            cached.as_slice(),
            enc,
            pending_cache.as_deref_mut(),
        )? {
            #[cfg(test)]
            RETURNED_MEMORY_DELTA.set(RETURNED_MEMORY_DELTA.get() + 1);
            return Ok(receipt);
        }
    }
    let scratch = private_workbook_dir()?;
    let base = scratch.path().join("source.xlsx");
    let base_override = if let Some(cached) = cached_by_digest {
        std::fs::write(&base, cached.as_slice()).context("写临时明文基准失败")?;
        Some(base.as_path())
    } else {
        let revision_path = revision_source
            .as_ref()
            .and_then(|s| s.preserved.ready_path());
        let recovered = recovered_template(wb);
        let encrypted_source = revision_path
            .as_ref()
            .or_else(|| recovered.as_ref().map(|(_, copy)| copy))
            .or_else(|| wb.path.as_ref().filter(|p| wb.package_revision.expected(p).is_none()))
            .or_else(|| wb.base_package.as_ref().map(|b| &b.path))
            .filter(|src| {
                wb.office_source.is_none()
                    && !wb.load_incomplete
                    && src.is_file()
                    && crate::crypto::is_encrypted(src)
            });
        if let Some(src) = encrypted_source {
            let credentials = wb
                .source_encryption
                .as_ref()
                .or(wb.encryption.as_ref())
                .context("缺少原文件的打开密码")?;
            if let Some(cached) = decrypted_cache_get(src, &credentials.password) {
                if let Some(enc) = wb.encryption.as_ref()
                    && let Some(receipt) = try_save_encrypted_delta_in_memory(
                        path,
                        logical_target,
                        wb,
                        cached.as_slice(),
                        enc,
                        pending_cache.as_deref_mut(),
                    )?
                {
                    #[cfg(test)]
                    RETURNED_MEMORY_DELTA.set(RETURNED_MEMORY_DELTA.get() + 1);
                    return Ok(receipt);
                }
                std::fs::write(&base, cached.as_slice()).context("写临时明文基准失败")?;
            } else if std::fs::metadata(src)
                .ok()
                .is_some_and(|m| m.len() > DECRYPTED_CACHE_MAX_BYTES as u64)
            {
                // >64 MiB: stream-decrypt in 4 KiB segments directly to restricted temp `base`
                // using the document-scoped derived KDF key cache (avoids 3x RAM peak and KDF).
                crate::crypto::decrypt_to_file_cached(
                    src,
                    &base,
                    &credentials.password,
                    Some(wb.crypto_keys()),
                )?;
            } else {
                let bytes = crate::crypto::decrypt_cached(
                    src,
                    &credentials.password,
                    Some(wb.crypto_keys()),
                )?;
                std::fs::write(&base, &bytes).context("写临时明文基准失败")?;
                decrypted_cache_put_with_meta(
                    src,
                    &credentials.password,
                    bytes,
                    None,
                    revision_digest,
                );
            }
            Some(base.as_path())
        } else {
            None
        }
    };
    // Keep the logical file extension (including .xlsm) and isolate all helper files.
    let plain;
    let output = if wb.encryption.is_some() {
        let out_dir = scratch.path().join("output");
        std::fs::create_dir(&out_dir)?;
        plain = out_dir.join(path.file_name().context("保存路径缺少文件名")?);
        plain.as_path()
    } else {
        path
    };
    let write = save_plain_base(output, wb, base_override)?;
    let Some(enc) = wb.encryption.as_ref() else {
        wb.crypto_keys().clear();
        if let Some(trusted) = extra_trusted {
            trusted.extend(write.trusted_parts.iter().map(|(k, &v)| (k.clone(), v)));
        }
        if pending_cache.is_none() {
            decrypted_cache_invalidate(output);
        }
        return package_receipt(output, wb, write);
    };
    corrupt_tmp_for_test(output);
    let pre_encrypt_trusted = (std::env::var("SC_CORRUPT_TMP").is_err()).then(|| {
        let mut map = collect_trusted_signatures(wb);
        map.extend(write.trusted_parts.iter().map(|(k, &v)| (k.clone(), v)));
        map
    });
    let output_len = std::fs::metadata(output)
        .context("读取临时明文元数据失败")?
        .len();
    if output_len > DECRYPTED_CACHE_MAX_BYTES as u64 {
        // >64 MiB: verify ZIP, build receipt, and stream-encrypt directly from the temporary
        // plaintext file in 4 KiB segments without pulling the whole plaintext into RAM.
        let mut hdr = [0u8; 8];
        {
            use std::io::Read;
            let mut f = std::fs::File::open(output).context("读取临时明文失败")?;
            anyhow::ensure!(
                output_len >= 8 && f.read_exact(&mut hdr).is_ok()
                    && (hdr.starts_with(b"PK\x03\x04")
                        || hdr.starts_with(b"PK\x05\x06")
                        || hdr.starts_with(b"PK\x07\x08")),
                "加密前的临时明文未通过完整性校验：文件头不是有效的 ZIP 签名"
            );
        }
        verify_saved_zip_reader(
            std::io::BufReader::with_capacity(256 * 1024, std::fs::File::open(output)?),
            pre_encrypt_trusted.as_ref(),
        )
        .context("加密前的临时明文未通过完整性校验")?;
        let receipt = {
            let mut out_zip = zip::ZipArchive::new(std::io::BufReader::with_capacity(
                256 * 1024,
                std::fs::File::open(output)?,
            ))?;
            package_receipt_from_zip(&mut out_zip, wb, write)?
        };
        crate::crypto::encrypt_file_cached(
            path,
            Some(logical_target),
            output,
            enc,
            Some(wb.crypto_keys()),
        )?;
        return Ok(receipt);
    }
    // Single read of `output` into RAM, then verify ZIP + build receipt in memory to avoid
    // 3 separate `File::open` + ZIP central directory parses on the temporary plaintext package.
    let bytes = std::fs::read(output).context("读取临时明文失败")?;
    anyhow::ensure!(
        bytes.len() >= 8
            && (bytes.starts_with(b"PK\x03\x04")
                || bytes.starts_with(b"PK\x05\x06")
                || bytes.starts_with(b"PK\x07\x08")),
        "加密前的临时明文未通过完整性校验：文件头不是有效的 ZIP 签名"
    );
    verify_saved_zip_reader(
        std::io::Cursor::new(bytes.as_slice()),
        pre_encrypt_trusted.as_ref(),
    )
    .context("加密前的临时明文未通过完整性校验")?;
    let receipt = {
        let mut out_zip = zip::ZipArchive::new(std::io::Cursor::new(bytes.as_slice()))?;
        package_receipt_from_zip(&mut out_zip, wb, write)?
    };
    let cfb_meta = crate::crypto::encrypt_with_fingerprint_cached(
        path,
        Some(logical_target),
        &bytes,
        enc,
        Some(wb.crypto_keys()),
    )?;
    if let Some(slot) = pending_cache {
        *slot = Some((enc.password.clone(), bytes, cfb_meta));
    } else {
        let (meta_pair, enc_digest) = match cfb_meta {
            Some(m) => (Some((m.len, m.fingerprint)), Some(m.digest)),
            None => (None, None),
        };
        decrypted_cache_put_with_meta(path, &enc.password, bytes, meta_pair, enc_digest);
    }
    Ok(receipt)
}

/// 带打开密码的文件：解密到临时文件后按普通 xlsx 加载。
/// 工作簿记住原路径与密码，另存时继续加密。
pub fn load_with_password(path: &Path, password: &str) -> Result<Workbook> {
    load_with_password_diag(path, password).map(|(wb, _)| wb)
}

fn try_load_ooxml_from_memory(
    path: &Path,
    plain: &[u8],
    ctrl: Option<&LoadControl>,
) -> Option<Result<(Workbook, LoadDiag)>> {
    if !plain.starts_with(b"PK")
        || injected(&INJECT_WORKER_PANIC, path)
        || injected(&INJECT_SIDE_PANIC, path)
    {
        return None;
    }
    let (mut shared_zip, _) = match sheets::open_bytes_stamped(plain, false) {
        Ok(v) => v,
        Err(e) => return Some(Err(e)),
    };
    if shared_zip.index_for_name("xl/workbook.bin").is_some() { return None; }
    match crate::document_sign::signed_opc(&mut shared_zip) {
        Ok(true) => return None,
        Ok(false) => {}
        Err(error) => return Some(Err(error)),
    }
    let mut zip_has_vba = false;
    let mut zip_has_drawing = false;
    let mut zip_has_sheet_rels = false;
    let mut zip_has_table = false;
    let mut zip_has_comments = false;
    let mut zip_has_charts = false;
    let mut zip_has_external_links = false;
    for name in shared_zip.file_names().flatten() {
        if name == "xl/vbaProject.bin" {
            zip_has_vba = true;
        } else if name == "docProps/custom.xml"
            || name == "xl/sheetcore/sources.xml"
            || name.eq_ignore_ascii_case("xl/cellimages.xml")
            || name.starts_with("xl/media/")
        {
            // Keep encrypted workbooks with embedded pictures on the decrypted-temp path
            // so lazy `wb.media_path()` rendering can read `xl/media/*` without re-decrypting.
            return None;
        } else {
            if name.contains("drawing") {
                zip_has_drawing = true;
            }
            if name.contains("worksheets/_rels/") {
                zip_has_sheet_rels = true;
            }
            if name.contains("tables/table") {
                zip_has_table = true;
            }
            if name.contains("comments") || name.contains("threadedComment") {
                zip_has_comments = true;
            }
            if name.contains("charts/chart") {
                zip_has_charts = true;
            }
            if name.contains("externalLink") {
                zip_has_external_links = true;
            }
        }
    }
    let meta = match sheets::workbook_metadata(&mut shared_zip) {
        Ok(m) => m,
        Err(e) => return Some(Err(e)),
    };
    let Some(header) = meta.header else {
        return None;
    };
    let workbook_xml = meta.xml;
    let targets = meta.targets;
    zip_has_table |= !zip_has_sheet_rels
        && targets.values().any(|part| {
            shared_zip
                .index_for_name(&crate::package_rels::part_for(part))
                .is_some()
        });
    if workbook_xml.contains("_sc_src_") || crate::external::has_source_parts(&mut shared_zip) {
        return None;
    }
    let has_external_refs = zip_has_external_links || workbook_xml.contains("externalReference");
    let loaded_links = if has_external_refs {
        crate::xlinks::read_from_workbook(&mut shared_zip, &workbook_xml)
    } else {
        Vec::new()
    };

    set_load_kind(LOAD_KIND_OOXML);
    let mut diag = LoadDiag::default();
    let (mut defined_names, mut hidden_names) =
        crate::patch::defined_names_with_hidden_xml(&workbook_xml);
    let multi_select_names = crate::excel_multiselect::markers(&workbook_xml);
    let manual_hidden = crate::patch::manual_hidden_intervals_from_names(&defined_names);
    defined_names.retain(|(name, _, _)| name != crate::patch::MANUAL_HIDDEN_NAME);
    hidden_names.retain(|(name, _)| !name.eq_ignore_ascii_case(crate::patch::MANUAL_HIDDEN_NAME));
    let (calc_iterate, calc_max_iterations, calc_max_change) =
        crate::patch::calc_iteration_xml(&workbook_xml).unwrap_or((false, 100, 0.001));
    let mut wb = Workbook {
        cell_images: Default::default(),
        cell_image_catalog: Default::default(),
        retired_cell_images: Default::default(),
        cell_images_dirty: false,
        save_compaction: Default::default(),
        dropped_pic_anchors: Default::default(),
        load_incomplete: false,
        names: defined_names,
        hidden_names,
        sources: Vec::new(),
        links: loaded_links,
        links_removed: false,
        names_dirty: false,
        pivot_shifts: Vec::new(),
        committed_shifts: Default::default(),
        pivot_cache_base: Default::default(),
        pivot_session: Default::default(),
        has_vba: zip_has_vba,
        compatibility_version: crate::patch::compatibility_version_xml(&workbook_xml),
        date_system: if crate::patch::date1904_xml(&workbook_xml) {
            crate::model::DateSystem::D1904
        } else {
            crate::model::DateSystem::D1900
        },
        pivot_calc_fields: Vec::new(),
        pivots: Vec::new(),
        external_pivots: Vec::new(),
        retired_external_pivots: Vec::new(),
        pivots_removed_parts: Vec::new(),
        calc_manual: crate::patch::calc_manual_xml(&workbook_xml),
        precision_as_displayed: crate::patch::precision_as_displayed_xml(&workbook_xml),
        calc_iterate,
        calc_max_iterations,
        calc_max_change,
        calc_pending: false,
        calc_pending_sheets: std::collections::BTreeSet::new(),
        runtime_cycle_cells: std::collections::HashSet::new(),
        runtime_cycle_cells_valid: false,
        recalc_cell_revs: Vec::new(),
        sheets: Vec::new(),
        path: Some(path.to_path_buf()),
        draft_title: None,
        base_package: None,
        decrypted: None,
        encryption: None,
        source_encryption: None,
        host_has_open_password: false,
        package_revision: Default::default(),
        xlsb_source: None,
        xlsb_baseline: None,
        biff8_source: None,
        biff8_row_ops: Vec::new(),
        biff8_unmodeled_objects: Vec::new(),
        biff8_source_file_sharing: None,
        document_signature_source: None,
        office_source:None,
        protection: crate::protection::parse_workbook_tag(&workbook_xml),
        file_sharing: crate::file_sharing::FileSharing::parse(&workbook_xml),
        protection_dirty: false,
        file_sharing_dirty: false,
        dirty: false,
        styles: crate::style::StyleTable::new(),
        chart_edits: Vec::new(),
        audit: crate::audit::WorkbookAudit::default(),
        active_sheet: None,
        active_sheet_dirty: false,
        coord_epoch: 0,
    };

    let page_names = crate::page::all_page_names(&workbook_xml);
    let states = crate::patch::sheet_visibility_xml(&workbook_xml);
    let workbook_active_tab = crate::patch::workbook_active_tab_xml(&workbook_xml);
    let declaration = cache_declaration(&workbook_xml);
    let mut recalc_on_load = declaration == CacheDeclaration::Recalculate;
    diag.open_formula_cache.declared_current = declaration == CacheDeclaration::Current;
    drop(workbook_xml);

    let drawing_cache = DrawingXmlCache::new();
    let style_lookup = sheets::StyleLookup::new(
        std::mem::replace(&mut wb.styles, crate::style::StyleTable::new()),
        std::collections::HashMap::new(),
        &header.parsed_styles,
    );
    let loaded_res = sheets::worksheets(
        Some(&drawing_cache),
        &mut shared_zip,
        &header,
        &targets,
        &style_lookup,
        &header.parsed_styles.dxfs,
        header.parsed_styles.dxf_ext,
        zip_has_drawing || zip_has_sheet_rels,
        ctrl,
    );
    if let Some(c) = ctrl {
        c.set_stage(LOAD_STAGE_FINISHING);
    }
    let (styles_back, mut style_ids, canonical_style_xfs) = style_lookup.into_inner();
    wb.styles = styles_back;
    let loaded = match loaded_res {
        Ok(v) => v,
        Err(e) => return Some(Err(e)),
    };
    let mut tables = if zip_has_table || zip_has_sheet_rels {
        crate::table::load_with_filter_xml_from_zip(&mut shared_zip, &targets)
    } else {
        Default::default()
    };
    let side_notes = if zip_has_comments || zip_has_sheet_rels {
        crate::notes::load_notes_from_zip(&mut shared_zip, &targets).unwrap_or_default()
    } else {
        Default::default()
    };
    let mut clean_fast_meta_outer: std::collections::HashMap<
        String,
        (
            Option<std::sync::Arc<str>>,
            Option<std::sync::Arc<[std::sync::Arc<str>]>>,
            Option<std::sync::Arc<crate::store::CellStyles>>,
            bool,
        ),
    > = std::collections::HashMap::new();
    let mut layouts = std::collections::HashMap::new();
    for mut part in loaded {
        recalc_on_load |= part.full_calc_on_load;
        diag.take_sheet_diagnostics(wb.sheets.len(), &mut part);
        clean_fast_meta_outer.insert(
            part.sheet.name.clone(),
            (
                part.clean_shell.take(),
                part.sst_arcs.take(),
                Some(std::sync::Arc::new(std::mem::take(
                    &mut part.non_canonical_xfs,
                ))),
                part.long_numbers,
            ),
        );
        if let Some(layout) = part.layout {
            layouts.insert(part.sheet.name.clone(), layout);
        }
        if let Some((area, rows, cols, areas)) = page_names.get(&(wb.sheets.len() as u32)) {
            part.sheet.page.print_area = *area;
            part.sheet.page.print_area_union.clone_from(areas);
            part.sheet.page.title_rows = *rows;
            part.sheet.page.title_cols = *cols;
        }
        part.sheet.loading = false;
        part.sheet.edited = false;
        wb.sheets.push(part.sheet);
    }
    if wb.sheets.is_empty() {
        wb.sheets.push(Sheet::new_blank("Sheet1"));
    }
    for sheet in wb.sheets.iter_mut() {
        if let Some(list) = tables.remove(&sheet.name) {
            let dxfs = &header.parsed_styles.dxfs[..];
            let layout = layouts.entry(sheet.name.clone()).or_default();
            let single = list.len() == 1;
            for (mut table, xml) in list {
                table.filter = crate::table::parse_filter(&table, xml.as_deref(), dxfs);
                if single && layout.filter.is_none() {
                    layout.filter = table.filter.take().map(|f| *f);
                } else if layout
                    .filter
                    .as_ref()
                    .is_some_and(|f| Some(f.range) == table.filter_range())
                {
                    table.filter = None;
                }
                sheet.tables.push(table);
            }
        }
    }

    {
        let wb_sheets = &mut wb.sheets;
        let wb_styles = &mut wb.styles;
        let mut loaded_style_id = |idx: u16, styles: &mut crate::style::StyleTable| {
            *style_ids.entry(idx).or_insert_with(|| {
                header.parsed_styles.intern_xf(styles, idx)
            })
        };
        let custom_zero = custom_value_default(&header.parsed_styles.resolve_xf(0).0);
        for sheet in wb_sheets.iter_mut() {
            if custom_zero {
                sheet.apply_loaded_xf_zero(loaded_style_id(0, wb_styles), true);
            }
            if let Some(lay) = layouts.get(&sheet.name) {
                sheet.source_needs_dom_repair |= lay.invalid_column_bounds;
                sheet.merges = lay.merges.clone();
                if let Some(w) = lay.col_default {
                    sheet.cols.set_default(w);
                }
                if let Some(h) = lay.row_default {
                    sheet.rows.set_default(h);
                }
                sheet.cols.set_many(lay.col_widths.iter().map(|(c, w)| (*c, *w)));
                sheet.rows.set_many(lay.row_heights.iter().map(|(r, h)| (*r, *h)));
                if !lay.auto_row_heights.is_empty() {
                    sheet.auto_row_heights = lay
                        .auto_row_heights
                        .iter()
                        .copied()
                        .filter(|r| sheet.rows.custom_size_at(*r).is_some())
                        .collect();
                }
                if !lay.hidden_cols.is_empty() {
                    sheet.hidden_cols = lay.hidden_cols.iter().copied().collect();
                }
                if !lay.hidden_rows.is_empty() {
                    sheet.hidden_rows_user = lay.hidden_rows.iter().copied().collect();
                }
                for (r, lv) in lay.row_levels.iter() {
                    sheet.row_levels.insert(*r, *lv);
                }
                for (r, c) in lay.ignored_errors.iter() {
                    sheet.ignored_errors.insert((*r, *c));
                }
                if lay.scenario_settings.has_source() || !lay.scenarios.is_empty() {
                    sheet.scenarios = lay.scenarios.clone();
                    sheet.scenario_settings = lay.scenario_settings.clone();
                }
                if let Some((below, right, symbols)) = lay.outline_pr {
                    sheet.outline_summary_below = below;
                    sheet.outline_summary_right = right;
                    sheet.outline_symbols = symbols;
                }
                for (c, lv) in lay.col_levels.iter() {
                    sheet.col_levels.insert(*c, *lv);
                }
                for &(pos, xf) in &lay.col_xfs {
                    if let Ok(xf) = u16::try_from(xf) {
                        let id = loaded_style_id(xf, wb_styles);
                        if id != 0 {
                            sheet.set_col_style_loaded(pos, id);
                        }
                    }
                }
                for &(pos, xf) in &lay.row_xfs {
                    if let Ok(xf) = u16::try_from(xf) {
                        let id = loaded_style_id(xf, wb_styles);
                        if id != 0 {
                            sheet.set_row_style_loaded(pos, id);
                        }
                    }
                }
                if !custom_zero && (!sheet.row_styles.is_empty() || !sheet.col_styles.is_empty()) {
                    sheet.apply_loaded_xf_zero(loaded_style_id(0, wb_styles), false);
                }
                sheets::finish_rich_sources(sheet, wb_styles, Some(&header.parsed_styles));
                sheet.tab_color = lay.tab_color;
                sheet.protection = lay.protection.clone();
                sheet.protected_ranges = lay.protected_ranges.clone();
                if let Some(z) = lay.zoom_scale {
                    sheet.zoom_scale = z;
                }
                if let Some(g) = lay.show_gridlines {
                    sheet.show_gridlines = g;
                }
                if let Some(h) = lay.show_headings {
                    sheet.show_headings = h;
                }
                if lay.active_cell.is_some() {
                    sheet.open_active_cell = lay.active_cell;
                }
                if lay.top_left_cell.is_some() {
                    sheet.open_top_left = lay.top_left_cell;
                }
                sheet.cf.blocks = lay.cf.clone();
                sheet.cf.dxfs = lay.dxfs.clone();
                sheet.cf.unknown_ext = lay.cf_ext;
                sheet.cf.dxf_unsupported = lay.dxf_ext;
                sheet.dv = lay.dv.clone();
                sheet.freeze = lay.freeze;
                if lay.filter.is_some() {
                    sheet.filter = lay.filter.clone();
                }
            }
        }
    }
    for si in 0..wb.sheets.len() {
        if layouts.contains_key(&wb.sheets[si].name) {
            restore_hidden_rows_in_workbook(&mut wb, si, manual_hidden.as_ref());
        }
        crate::pic::reconcile_sheet_pictures(&mut wb.sheets[si]);
    }

    if !side_notes.is_empty() {
        for sheet in wb.sheets.iter_mut() {
            if let Some(list) = side_notes.get(&sheet.name) {
                for n in list {
                    sheet
                        .notes
                        .insert(crate::model::CellRef::new(n.r, n.c), n.clone());
                }
            }
        }
    }
    if zip_has_comments || zip_has_sheet_rels {
        if let Ok(all_threads) =
            crate::notes::load_threaded_comments_from_zip(&mut shared_zip, &targets)
        {
            for sheet in wb.sheets.iter_mut() {
                if let Some(list) = all_threads.get(&sheet.name) {
                    for tc in list {
                        sheet
                            .threads
                            .insert(crate::model::CellRef::new(tc.r, tc.c), tc.clone());
                    }
                }
            }
        }
    }
    let delta_styles = delta::StyleMap::with_canonical(&style_ids, canonical_style_xfs, &wb.styles);
    for sheet in wb.sheets.iter_mut() {
        if let Some(&vis) = states.get(&sheet.name) {
            sheet.hidden = vis != crate::model::SheetVisibility::Visible;
            sheet.very_hidden = vis == crate::model::SheetVisibility::VeryHidden;
        }
        sheet.saved_cells = Some(sheet.cell_version().clone());
        if let Some(part) = sheet.source_part.as_deref() {
            sheet.source_cells = SourceCells::capture_for_save(&mut shared_zip, part, sheet, &header.sst_part, false, None);
            if let Some(source) = &mut sheet.source_cells {
                source.set_style_map(delta_styles.clone());
                if let Some((cs, sa, ncx, long)) = clean_fast_meta_outer.remove(&sheet.name) {
                    source.set_clean_fast_meta(cs, sa, ncx);
                    source.set_long_numbers(long);
                }
            }
        }
    }
    wb.active_sheet = workbook_active_tab
        .filter(|&idx| wb.sheets.get(idx).is_some_and(|s| !s.hidden))
        .or_else(|| {
            if workbook_active_tab.is_none() {
                wb.sheets.iter().enumerate().find_map(|(idx, s)| {
                    (!s.hidden && layouts.get(&s.name).is_some_and(|l| l.tab_selected))
                        .then_some(idx)
                })
            } else {
                None
            }
        });
    if zip_has_charts || zip_has_drawing {
        let chart_theme = crate::style_theme::ThemeBook {
            palette: header.parsed_styles.theme_palette.clone(),
            ..Default::default()
        };
        match crate::charts::load_charts_all_from_zip(
            &mut shared_zip,
            &targets,
            Some(&drawing_cache),
            &wb.sheets,
            Some(&wb.styles),
            Some(&chart_theme),
            wb.date_system,
        ) {
            Ok(all) => {
                for (idx, sheet) in wb.sheets.iter_mut().enumerate() {
                    if let Some(list) = all.get(&(idx as u32)) {
                        sheet.charts = list.clone();
                    }
                }
            }
            Err(e) => diag.push(None, "xl/charts", "全部图表", format!("{e:#}"), true),
        }
    }
    wb.pivot_cache_base = std::sync::Arc::new(crate::model::PivotCacheBase {
        definitions: pivot_definitions_with_zip(Some(&mut shared_zip), path),
        sheets: wb.sheets.iter().map(|s| (s.identity, s.name.clone())).collect(),
    });
    (wb.pivots, wb.external_pivots) =
        crate::pivot_parse::load_all_from_zip_with_cache(&mut shared_zip, &wb, Some(&drawing_cache));
    wb.audit = crate::audit::read_from_zip(&mut shared_zip);
    if let Some(log) = wb.audit.log.as_ref().cloned() {
        log.bind_workbook_sheets(&mut wb);
    }
    crate::excel_multiselect::restore(&mut wb, &multi_select_names);
    wb.load_incomplete = diag.has_fatal();
    crate::implicit_cells::mark_loaded(&mut wb, true);
    for sheet in &wb.sheets {
        for (cref, view) in sheet.formula_cells() {
            let Some(fr) = view.formula_ref() else {
                continue;
            };
            let probe: &str = match fr {
                crate::store::FormulaRef::Arc(a) => a.as_ref(),
                crate::store::FormulaRef::Shared { template, .. } => template.master_arc().as_ref(),
            };
            if let Some(reason) = crate::formula::unsupported_reference_combo(probe) {
                let f_cow = fr.as_cow();
                diag.push(
                    Some(&sheet.name),
                    sheet.source_part.as_deref().unwrap_or("xl/worksheets"),
                    "兼容提示",
                    format!(
                        "{} 的公式 {} 使用{reason}，当前版本暂不参与重算；保留文件里的缓存值，可另存为 .xlsx 或改为单工作簿引用。",
                        crate::model::cell_name(cref.row, cref.col),
                        f_cow.as_ref()
                    ),
                    false,
                );
            }
        }
    }
    mark_uncalculated_import(&mut wb, recalc_on_load);
    Some(Ok((wb, diag)))
}

/// 带密码打开并返回诊断：优先直接在解密内存 `Cursor` 上流式加载（零明文临时文件落盘）；
/// 仅当加密包含绘图/图表/批注/外部关系等需路径辅助扫描的部件时，才回退到私有临时目录。
pub fn load_with_password_diag(path: &Path, password: &str) -> Result<(Workbook, LoadDiag)> {
    load_with_password_diag_with_control(path, password, None)
}

pub fn load_with_password_diag_with_control(
    path: &Path,
    password: &str,
    ctrl: Option<std::sync::Arc<LoadControl>>,
) -> Result<(Workbook, LoadDiag)> {
    if ctrl.as_ref().is_some_and(|c| c.is_cancelled()) {
        anyhow::bail!(LOAD_CANCELLED_ERR);
    }
    let crypto_keys = std::sync::Arc::new(crate::crypto::DerivedKeyCache::new());
    let (plain, len, fp, encrypted_digest, raw_cfb) =
        crate::crypto::decrypt_with_fingerprint_cached(path, password, Some(&crypto_keys))?;
    let native_digest = (crate::office_compat::enabled() && crate::office_compat::format(path).is_some())
        .then_some(encrypted_digest);
    if ctrl.as_ref().is_some_and(|c| c.is_cancelled()) {
        anyhow::bail!(LOAD_CANCELLED_ERR);
    }
    if let Some(res) = try_load_ooxml_from_memory(path, &plain, ctrl.as_deref()) {
        decrypted_cache_put_with_meta(path, password, plain, Some((len, fp)), Some(encrypted_digest));
        let (mut wb, diag) = res?;
        wb.path = Some(path.to_path_buf());
        let source = if let Some(cfb_bytes) = raw_cfb {
            retain_package_from_bytes_async(path, cfb_bytes, encrypted_digest, true)?
        } else {
            let s = retain_package(path, std::fs::File::open(path)?)?;
            anyhow::ensure!(s.wait_digest() == Some(encrypted_digest), "打开期间加密原件发生变化，请重新打开");
            s
        };
        wb.package_revision.set(Some(source));
        wb.package_revision.set_crypto_keys(crypto_keys);
        wb.decrypted = None;
        wb.encryption = Some(crate::crypto::EncryptionSettings::new(password));
        wb.source_encryption.clone_from(&wb.encryption);
        wb.load_incomplete = diag.has_fatal();
        return Ok((wb, diag));
    }
    let scratch = private_workbook_dir()?;
    let tmp = if crate::office_compat::format(path).is_some() {
        scratch.path().join("source").with_extension(path.extension().unwrap_or_default())
    } else {scratch.path().join(if plain.starts_with(&[0xD0,0xCF,0x11,0xE0]) {"source.xls"} else {"source.xlsx"})};
    std::fs::write(&tmp, &plain).with_context(|| "写入解密临时文件失败")?;
    decrypted_cache_put_with_meta(path, password, plain, Some((len, fp)), Some(encrypted_digest));
    let (mut wb, mut diag) = load_diag_with_control(&tmp, ctrl)?;
    if wb.document_signature_source.is_some() {
        anyhow::ensure!(binary::native::digest(path)? == encrypted_digest, "打开期间加密原件发生变化，请重新打开");
        wb.document_signature_source = Some(encrypted_digest);
    }
    wb.biff8_source = None;
    diag.biff8_relocatable = false;
    wb.biff8_row_ops.clear();
    wb.xlsb_source = None;
    wb.xlsb_baseline = None;
    if let Some(src)=wb.office_source.as_mut().and_then(std::sync::Arc::get_mut) {
        let digest=binary::native::digest(path)?;
        anyhow::ensure!(Some(digest)==native_digest,"打开期间来源已变化，请重新打开");
        src.original_digest=digest;
        if !src.has_normalized {
            src.normalized = path.to_path_buf();
        }
        if matches!(crate::office_compat::format(path), Some(56 | 65521 | 65522)) {
            src.password_mode=crate::crypto::biff::password_mode(path)?;
            if let Some(message)=crate::xls_write::legacy_encryption_upgrade(&wb) {
                diag.push(None,"Workbook","打开密码兼容提示",message.to_owned(),false);
            }
        }
    }
    wb.path = Some(path.to_path_buf());
    let format = crate::office_compat::format(path);
    if format.is_none() || (format == Some(56) && wb.office_source.is_none()) {
        let source = if wb.document_signature_source.is_none()
            && let Some(cfb_bytes) = raw_cfb
        {
            retain_package_from_bytes_async(path, cfb_bytes, encrypted_digest, format.is_none())?
        } else {
            let mut s = retain_package(path, std::fs::File::open(path)?)?;
            anyhow::ensure!(s.wait_digest() == Some(encrypted_digest), "打开期间加密原件发生变化，请重新打开");
            s.ooxml_template = format.is_none();
            s
        };
        wb.package_revision.set(Some(source));
    }
    wb.package_revision.set_crypto_keys(crypto_keys);
    wb.decrypted = None;
    wb.encryption = Some(crate::crypto::EncryptionSettings::new(password));
    wb.source_encryption.clone_from(&wb.encryption);
    wb.load_incomplete = diag.has_fatal();
    Ok((wb, diag))
}

thread_local! {
    /// 当前线程正在写的目标文件：让故障注入能只作用于某一次保存。
    /// 不记录的话，并行跑的其它保存会跟着一起失败（测试互相污染）。
    static SAVE_TARGET: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
    static LOGICAL_SAVE_TARGET: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

struct LogicalSaveTargetGuard;
impl LogicalSaveTargetGuard {
    fn set(path: &Path) -> Self {
        let p = path.display().to_string();
        LOGICAL_SAVE_TARGET.with(|t| *t.borrow_mut() = Some(p.clone()));
        SAVE_TARGET.with(|t| *t.borrow_mut() = p);
        Self
    }
}
impl Drop for LogicalSaveTargetGuard {
    fn drop(&mut self) {
        LOGICAL_SAVE_TARGET.with(|t| *t.borrow_mut() = None);
    }
}

fn note_save_target(path: &Path) {
    let p = LOGICAL_SAVE_TARGET
        .with(|t| t.borrow().clone())
        .unwrap_or_else(|| path.display().to_string());
    SAVE_TARGET.with(|t| *t.borrow_mut() = p);
}

/// 保存子步骤的故障注入（验收专用）：`SC_FAIL_SAVE_STEP=名称[,名称]` 让指定子步骤返回错误；
/// `名称@路径片段` 只对目标路径含该片段的那次保存生效。未设置时完全不改变行为，
/// 用于验证「子步骤失败不得回报成功」。
fn save_step<T>(step: &str, f: impl FnOnce() -> Result<T>) -> Result<T> {
    if let Ok(spec) = std::env::var("SC_FAIL_SAVE_STEP") {
        let target = SAVE_TARGET.with(|t| t.borrow().clone());
        let hit = spec.split(',').any(|raw| {
            let raw = raw.trim();
            match raw.split_once('@') {
                Some((name, needle)) => {
                    name == step && !needle.is_empty() && target.contains(needle)
                }
                None => raw == step,
            }
        });
        if hit {
            return Err(anyhow::anyhow!("注入的保存子步骤失败: {step}"));
        }
    }
    f()
}

/// 保存子步骤失败必须中止整次保存（临时文件不得被替换成目标文件）。
macro_rules! must_save {
    ($step:expr, $body:expr) => {{ 
        let step: &str = $step;
        match save_step(step, || $body) {
            Ok(v) => v,
            Err(e) => return Err(e.context(format!("保存子步骤 {step} 失败"))),
        }
    }};
}

/// The workbook writers can produce OOXML and BIFF8. Other readable formats
/// must keep their original bytes and be exported to a supported target.
pub(crate) fn will_use_native_xls(wb:&Workbook)->bool {office::uses_provider(wb,Path::new("workbook.xls"))}
pub fn can_save_document_to(wb:&Workbook,path:&Path)->bool{
    can_save_to(path) || (wb.document_signature_source.is_some()
        && crate::office_compat::format(path).is_some_and(|format|
            wb.path.as_deref().and_then(crate::office_compat::format) == Some(format)))
        || biff8::is_original(wb, path) || (wb.xlsb_source.is_some() && wb.path.as_ref().is_some_and(|p|same_file(p,path)))
        || office::uses_provider(wb,path)
}
pub fn can_save_compat_diagnostics(wb:&Workbook,d:&LoadDiag)->bool{
    wb.biff8_source.is_some() && biff8::known_diagnostics(d) ||
        wb.office_source.is_some() && !d.has_fatal() ||
        wb.xlsb_source.is_some() && d.problems.iter().all(|p|p.what=="XLSB 兼容导入")
}

/// True when a BIFF8 `.xls` opened via the pure-Rust original-container path is unsigned,
/// unencrypted, passes compat-save diagnostics, and has a verified relocatable CFB container.
pub fn is_biff8_seamless_open(wb: &Workbook, diag: &LoadDiag) -> bool {
    wb.biff8_source.is_some()
        && wb.document_signature_source.is_none()
        && wb.source_encryption.is_none()
        && wb.encryption.is_none()
        && can_save_compat_diagnostics(wb, diag)
        && diag.biff8_relocatable
}

/// Show the restricted-save banner without interrupting a verified BIFF8 open.
/// Fatal diagnostics still guard reconstruction and the save path remains restricted.
pub fn is_preserved_biff_reference_warning(wb: &Workbook, diag: &LoadDiag) -> bool {
    wb.biff8_source.is_some()
        && wb.document_signature_source.is_none()
        && wb.source_encryption.is_none()
        && wb.encryption.is_none()
        && diag.preserved_biff_references
        && diag.problems.iter().all(|p| matches!(p.what.as_str(),
            "BIFF8 兼容导入" | "原生部件未完整建模" | "BIFF8 原包写回"))
}
fn collect_biff8_unmodeled_objects(wb: &Workbook, diag: &LoadDiag) -> Vec<String> {
    let mut out = Vec::new();
    if wb.has_vba {
        out.push("VBA 宏工程".to_owned());
    }
    const CONTAINER_ONLY_FEATURES: &[&str] = &[
        "图形、图表或嵌入对象",
        "数据透视表",
        "批注",
        "RSTRING 分段格式",
        "复杂超链接",
        "超链接提示文本",
        "首页或奇偶页不同页眉页脚",
        "增强工作表保护",
        "工作表受保护区域",
    ];
    for prob in &diag.problems {
        if prob.what == "原生部件未完整建模" {
            if !wb.has_vba && !out.iter().any(|s| s == "未建模原包扩展流或记录") {
                out.push("未建模原包扩展流或记录".to_owned());
            }
            continue;
        }
        if prob.what != "BIFF8 兼容导入" {
            continue;
        }
        for &feat in CONTAINER_ONLY_FEATURES {
            if feat == "数据透视表" && !wb.pivots.is_empty() {
                continue;
            }
            if prob.detail.contains(feat) && !out.iter().any(|s| s == feat) {
                out.push(feat.to_owned());
            }
        }
    }
    out
}

/// Errors from `biff8::stage` that indicate source tampering, missing/unreadable source files,
/// or security-boundary violations and MUST NOT silently fall back to a lossy `xls_write` rebuild.
fn biff8_stage_err_forbids_rebuild(err: &anyhow::Error) -> bool {
    if err.chain().any(|c| c.downcast_ref::<std::io::Error>().is_some()) {
        return true;
    }
    let msg = format!("{err:#}");
    msg.contains("来源已被其他进程修改")
        || msg.contains("工作簿含整份文档数字签名")
        || msg.contains("文件含访问控制或加密")
        || msg.contains("文件含加密或写入保留设置")
}

/// True when `wb` carries a legacy binary BIFF8 VBA project (`/_VBA_PROJECT_CUR`) without an
/// OOXML `xl/vbaProject.bin` base package (so macros can be preserved in `.xls`, not `.xlsm`).
pub fn has_biff8_only_vba(wb: &Workbook) -> bool {
    if !wb.has_vba {
        return false;
    }
    if wb
        .office_source
        .as_ref()
        .and_then(|s| s.normalized_path())
        .is_some_and(|p| crate::vba::ooxml_vba(p).is_some())
    {
        return false;
    }
    if wb.biff8_source.is_some() {
        return true;
    }
    if wb.decrypted.as_deref().is_some_and(|p| p.is_file()) {
        return wb.decrypted.as_deref().is_some_and(crate::vba::binary_project);
    }
    if let Some(base) = wb.base_package.as_ref().and_then(|b| b.ready_path())
        && base.is_file()
    {
        if crate::vba::ooxml_vba(&base).is_some() {
            return false;
        }
        if wb.path.is_none() {
            return crate::vba::binary_project(&base);
        }
    }
    // Recovery can keep the macro flag without a patchable BIFF8 source.
    // Prefer the format captured at open over another editor's replacement.
    if wb.office_source.as_ref().is_some_and(|s| s.is_fast_native()) {
        return true;
    }
    if let Some(source) = wb.package_revision.snapshot(None)
        && wb.path.as_ref() == Some(&source.path)
    {
        return !source.ooxml_template;
    }
    wb.path.as_deref().is_some_and(crate::vba::binary_project)
}

/// True when saving `wb` to `target` will run lossless BIFF8 CFB container patching,
/// keeping all unmodeled charts, drawings, binary VBA macros, and custom CFB streams.
pub fn will_preserve_biff8_container(wb: &Workbook, target: &Path) -> bool {
    if !target.extension().is_some_and(|e| e.eq_ignore_ascii_case("xls")) {
        return false;
    }
    if biff8::objects::patch_source(wb, target).is_none() {
        return false;
    }
    let file_sharing_same = match (&wb.file_sharing, &wb.biff8_source_file_sharing) {
        (None, None) => true,
        (Some(a), Some(b)) => a.same_policy(b),
        _ => false,
    };
    if wb.names_dirty
        || wb.links_removed
        || wb.protection_dirty
        || wb.protection.is_some()
        || wb.encryption.is_some()
        || wb.source_encryption.is_some()
        || !file_sharing_same
        || !wb.cell_images.is_empty()
        || !wb.chart_edits.is_empty()
        || wb.audit.log.is_some()
        || wb.audit.strip_on_save
        || wb.audit.has_anomaly()
        || !wb.pivot_calc_fields.is_empty()
        || !wb.pivots_removed_parts.is_empty()
    {
        return false;
    }
    let row_ops_active = !wb.biff8_row_ops.is_empty();
    let has_unmodeled_hlinks = wb
        .biff8_unmodeled_objects
        .iter()
        .any(|s| s == "复杂超链接");
    wb.sheets.iter().all(|sh| {
        !sh.dv_dirty
            && !sh.tables_dirty
            && (!sh.filter_dirty || crate::xls_autofilter::can_write_sheet(sh))
            && !sh.charts_dirty
            && !sh.pictures_dirty
            && !sh.textboxes_dirty
            && !sh.sparklines_dirty
            && !sh.scenarios_dirty
            && crate::xls_layout::valid_outline(sh)
            && !sh.tab_color_dirty
            && !sh.protect_dirty
            && !sh.protected_ranges_dirty
            && (!sh.hyperlinks_dirty
                || sh.hyperlinks.iter().all(|(&(r, c), h)| {
                    r <= 65535
                        && c <= 255
                        && (has_unmodeled_hlinks
                            || crate::xls_hyperlink::encode_biff8_pair(r, c, h).is_some())
                }))
            && (!sh.rich_dirty || biff8::only_drops_rich_text(&sh.biff8_source_rich, &sh.rich))
            && !sh.page.watermark.is_active()
            && sh.deleted_charts.is_empty()
            && !crate::xls_array::has_dynamic_spill(sh)
            && (!sh.cf_dirty || row_ops_active)
    })
}

pub fn can_save_to(path: &Path) -> bool {
    path.extension().is_some_and(|ext| {
        ["xlsx", "xlsm", "xls"].iter().any(|format| ext.eq_ignore_ascii_case(format))
    })
}

/// 打开不完整的簿子不许把结果写回它的来源文件。
/// 放在每个公开保存入口的最前面：另存/原子保存都会先写临时文件，
/// 只在底层比较临时路径会被整条绕过。
fn refuse_overwrite_of_source(wb: &Workbook, target: &Path) -> Result<()> {
    anyhow::ensure!(wb.document_signature_source.is_none(),
        "此工作簿带有整簿签名。请使用「保存并重新签名」选择本人的证书");
    if target.is_file() {
        match crate::document_sign::signature_status(target)? {
            crate::document_sign::SignatureStatus::Signed => {
                anyhow::bail!("目标文件带有整簿签名，请打开该文件并使用「保存并重新签名」");
            }
            crate::document_sign::SignatureStatus::EncryptedUninspectable => {
                // The opened original was inspected on load; its retained digest proves that these
                // are still the same bytes.
                let verified_original = wb.source_encryption.is_some()
                    && wb.path.as_deref().is_some_and(|source| same_file(source, target))
                    && wb
                        .package_revision
                        .snapshot(Some(target))
                        .and_then(|s| s.expected_digest())
                        .is_some();
                if !verified_original {
                    crate::document_sign::ensure_encrypted_target_replaceable(
                        target,
                        [wb.source_encryption.as_ref(), wb.encryption.as_ref()],
                    )?;
                }
            }
            crate::document_sign::SignatureStatus::Unsigned => {}
        }
    }
    if wb.file_sharing.as_ref().is_some_and(|f| f.requires_password())
        && wb.path.as_deref().is_some_and(|source| same_file(source,target)) {
        anyhow::bail!("原文件设置了修改密码。请输入修改密码或将改动另存到其他文件");
    }
    if wb.path.as_deref().is_some_and(|p| same_file(p, target)) && biff8::is_container(target) {
        biff8::ensure_unsigned(&cfb::open(target).context("无法核验原件的文档签名")?)?;
        if biff8::is_original(wb, target) {
            anyhow::ensure!(wb.source_encryption.is_none() && wb.encryption.is_none(), "受限写回不能更改加密设置");
            return Ok(());
        }
    }
    if let Some(source) = wb.office_source.as_ref()
        && wb.path.as_deref().is_some_and(|p| same_file(p, target))
    {
        anyhow::ensure!(
            binary::native::digest(target)? == source.original_digest,
            "原文件已被其他进程修改，请重新打开或另存副本"
        );
    }
    if office::uses_provider(wb,target) {
        return crate::office_compat::check_model(wb)
    }
    if target.extension().is_some_and(|ext|ext.eq_ignore_ascii_case("xlsb")){
        anyhow::ensure!(wb.xlsb_source.is_some() && wb.path.as_ref().is_some_and(|p|same_file(p,target)),
            "只能在现有 XLSB 原件中更新数值、布尔值和文本，请另存为 XLSX");
        return Ok(());
    }
    if !can_save_to(target) {
        anyhow::bail!("无法写入此格式：{}。请另存为 .xlsx、.xlsm 或 .xls 工作簿", target.display());
    }
    if wb.path.as_deref().is_some_and(|source| !can_save_to(source) && same_file(source, target)) {
        anyhow::bail!("请为导入的工作簿另选文件，保留来源文件");
    }
    if target.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("xls"))
        && wb.path.as_ref().is_some_and(|p| same_file(p, target))
    {
        let mut warnings = if biff8::objects::has_reports(wb) {
            crate::xls_write::unsupported_grid_features(wb)
        } else {
            crate::xls_write::lossy_features(wb)
        };
        warnings.retain(|w| w != crate::xls_write::PALETTE_WARNING);
        if !warnings.is_empty() {
            anyhow::bail!("原文件无法无损写回 .xls，请另存为 .xlsx：{}", warnings.join("；"));
        }
    }
    if wb.load_incomplete {
        if let Some(orig) = wb.path.as_ref().filter(|p| same_file(p, target)) {
            anyhow::bail!(
                "打开不完整，拒绝覆盖原文件 {}（请另存为新文件）",
                orig.display()
            );
        }
    }
    Ok(())
}

/// 两个路径是否指向同一个文件（另存为时用户可能把目标选回原路径）
pub fn same_file(a: &Path, b: &Path) -> bool {
    // The normal in-place save passes the exact source path. Its identity needs
    // no network lookup; the worker still verifies the approved file digest.
    if a.as_os_str() == b.as_os_str() {
        return true;
    }
    match (a.canonicalize(), b.canonicalize()) {
        // Resolved Windows names are authoritative. A second normalization
        // could mistake a sibling workbook for the approved original.
        (Ok(x), Ok(y)) if cfg!(windows) => x == y,
        (Ok(x), Ok(y)) => {
            x == y
                || crate::path_norm::normalize_path_nfc(&x)
                    == crate::path_norm::normalize_path_nfc(&y)
        }
        _ => {
            let norm = |p: &Path| {
                let s = p.to_string_lossy().replace('\\', "/");
                let nfc = crate::path_norm::normalize_nfc(&s);
                if cfg!(any(windows, target_os = "macos")) {
                    nfc.to_lowercase()
                } else {
                    nfc.into_owned()
                }
            };
            norm(a) == norm(b)
        }
    }
}

#[cfg(test)]
struct PreservedGrid {
    source_part: String,
    edits: Option<tempfile::NamedTempFile>,
    dimension: Option<String>,
}

/// The shell is the fully patched worksheet. Transfer the source data directly
/// from the original ZIP (or its staged value edits), retaining new metadata.
#[cfg(test)]
fn restore_grids(
    path: &Path,
    base: &Path,
    restored: &[String],
    same_manifest: bool,
    grids: std::collections::HashMap<String, PreservedGrid>,
) -> Result<()> {
    use std::io::{BufWriter, Write};
    let targets = crate::patch::sheet_targets(path)?;
    let mut parts = std::collections::HashMap::new();
    for (sheet, grid) in grids {
        let part = targets.get(&sheet).context("找不到单元格区域所属工作表")?;
        anyhow::ensure!(parts.insert(part.clone(), grid).is_none(), "工作表部件重复");
    }
    let restored: std::collections::HashSet<_> = restored.iter().collect();
    let unchanged_cells = same_manifest && parts.values().all(|g| g.edits.is_none());
    let rebuilt: std::collections::HashSet<_> = targets.iter().filter(|(name,part)| {
        !restored.contains(name) && !parts.contains_key(*part)
    }).map(|(_,part)| part.clone()).collect();
    let mut source = zip::ZipArchive::new(std::fs::File::open(base)?)?;
    let mut zip = zip::ZipArchive::new(std::fs::File::open(path)?)?;
    if parts.is_empty() {
        let signature = |z: &mut zip::ZipArchive<std::fs::File>| {
            let entry = z.by_index_raw(z.index_for_name(delta::sst::PART)?).ok()?;
            Some((entry.crc32(),entry.size()))
        };
        let original = signature(&mut source);
        if original.is_none() || original == signature(&mut zip) { return Ok(()); }
    }
    let strings = delta::sst::Merge::prepare(&mut source,&mut zip,&rebuilt)?;
    let copy_strings = unchanged_cells && rebuilt.is_empty();
    let missing_strings = strings.is_some() && zip.index_for_name(delta::sst::PART).is_none();
    let (file, temp) = tempfile::NamedTempFile::new_in(
        path.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new(".")),
    )?
    .into_parts();
    let mut out = zip::ZipWriter::new(BufWriter::new(file));
    for i in 0..zip.len() {
        let part = zip.name_for_index(i).context("缺少 ZIP 条目名")??.into_owned();
        if strings.is_some() && part == delta::sst::PART { continue; }
        if let Some(merge) = strings.as_ref().filter(|m| m.remaps(&part)) {
            out.start_file(&part, delta::sst::compression())?;
            merge.remap_worksheet(zip.by_index(i)?, &mut out, &part)?;
            continue;
        }
        let Some(grid) = parts.remove(&part) else {
            out.raw_copy_file(zip.by_index_raw(i)?)?;
            continue;
        };
        let mut shell = read_zip_text(&mut zip, &part)?;
        let doc = roxmltree::Document::parse(&shell)?;
        if let Some(d) = doc
            .root_element()
            .children()
            .find(|n| n.has_tag_name("dimension"))
        {
            if let Some(reference) = grid.dimension {
                let span = d
                    .unqualified_attr_node("ref")
                    .context("工作表缺少尺寸")?
                    .range_value();
                shell.replace_range(span, &reference);
            } else {
                shell.replace_range(d.range(), "");
            }
        }
        let doc = roxmltree::Document::parse(&shell)?;
        let data = doc
            .root_element()
            .children()
            .find(|n| n.has_tag_name("sheetData"))
            .context("工作表缺少 sheetData")?
            .range();
        out.start_file(part, delta::sst::compression())?;
        out.write_all(&shell.as_bytes()[..data.start])?;
        let mut discard = std::io::sink();
        let (portable, _) = if let Some(edited) = grid.edits {
            delta::split_grid(edited.reopen()?, &grid.source_part, &mut discard, Some(&mut out))?
        } else {
            delta::split_grid(source.by_name(&grid.source_part)?, &grid.source_part, &mut discard, Some(&mut out))?
        };
        anyhow::ensure!(portable,"基准单元格元数据已改变");
        out.write_all(&shell.as_bytes()[data.end..])?;
    }
    anyhow::ensure!(parts.is_empty(), "缺少要恢复的单元格区域");
    if let Some(merge) = strings {
        if copy_strings {
            out.raw_copy_file(source.by_index_raw(source.index_for_name(delta::sst::PART).context("缺少原始共享字符串表")?)?)?;
        } else {
            out.start_file(delta::sst::PART,delta::sst::compression())?;
            merge.write(&mut source,&mut zip,&mut out)?;
        }
    }
    out.finish()?.flush()?;
    drop(zip);
    crate::patch::persist_staged(temp, path)?;
    if missing_strings {
        crate::fixups::ensure_shared_strings_rel(path)?;
        crate::fixups::rebuild_content_types(path,base)?;
    }

    Ok(())
}

// The borrowed public API may need a private model for a new package. A save
// worker already owns one, so retain only the sheet flags needed by its receipt.
macro_rules! fresh_sheet_flags {
    ($sheet:ident, $streamed:ident; $($flag:ident = $enabled:expr),+ $(,)?) => {
        #[derive(Debug, PartialEq)]
        struct OriginalSheetFlags { $($flag: bool),+ }

        impl OriginalSheetFlags {
            fn capture(sheet: &Sheet) -> Self {
                Self { $($flag: sheet.$flag),+ }
            }

            fn prepare($sheet: &mut Sheet, $streamed: bool) -> Self {
                let previous = Self::capture($sheet);
                $($sheet.$flag = $enabled;)+
                previous
            }

            fn restore(self, sheet: &mut Sheet) {
                $(sheet.$flag = self.$flag;)+
            }
        }
    };
}

fresh_sheet_flags!(s, streamed;
    styles_dirty = true,
    row_styles_dirty = true,
    col_styles_dirty = true,
    merges_dirty = true,
    outline_pr_dirty = true,
    page_dirty = true,
    charts_dirty = true,
    hidden_dirty = true,
    cf_dirty = !s.cf.blocks.is_empty() || !s.cf.dxfs.is_empty(),
    dv_dirty = !s.dv.is_empty(),
    notes_dirty = !s.notes.is_empty(),
    freeze_dirty = s.freeze.is_some(),
    layout_dirty = !s.cols.is_empty() || !s.rows.is_empty() || !s.hidden_cols.is_empty()
        || !s.hidden_rows.is_empty() || !s.hidden_rows_user.is_empty()
        || !s.row_levels.is_empty() || !s.col_levels.is_empty(),
    scenarios_dirty = s.scenario_settings.has_source() || !s.scenarios.is_empty(),
    ignored_errors_dirty = !s.ignored_errors.is_empty(),
    filter_dirty = s.filter.is_some() || s.tables.iter().any(|t| t.filter.is_some()) || !s.hidden_rows.is_empty(),
    tab_color_dirty = s.tab_color.is_some(),
    tables_dirty = !s.tables.is_empty(),
    protect_dirty = s.protection.is_some(),
    protected_ranges_dirty = !s.protected_ranges.is_empty(),
    view_dirty = s.zoom_scale != 100 || !s.show_gridlines || !s.show_headings,
    rich_dirty = !streamed && !s.rich.is_empty(),
    sparklines_dirty = !s.sparklines.is_empty(),
    textboxes_dirty = !s.textboxes.is_empty(),
    pictures_dirty = s.pictures_dirty || !s.pictures.is_empty(),
    hyperlinks_dirty = s.hyperlinks_dirty || !s.hyperlinks.is_empty(),
);

fn restore_sheet_flags(book: &mut Workbook, flags: &mut Vec<OriginalSheetFlags>) {
    for (sheet, saved) in book.sheets.iter_mut().zip(flags.drain(..)) {
        saved.restore(sheet);
    }
}

fn parse_pivot_a1_cell(s: &str) -> Option<(u32, u32)> {
    crate::a1::parse_cell_anchored(s.trim())
}

fn parse_pivot_a1_range(s: &str) -> Option<(u32, u32, u32, u32)> {
    let (a, b) = s.split_once(':').unwrap_or((s, s));
    let (r1, c1) = parse_pivot_a1_cell(a)?;
    let (r2, c2) = parse_pivot_a1_cell(b)?;
    Some((r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2)))
}

/// 同步未重建导入透视表的 `<location ref="..."/>` 输出区域。
///
/// 结构化增删行列会在内存中平移 `PivotTableModel.rect`（`transform.rs::remap_pivots`），
/// 而未修改的导入透视表会原样保留原 `xl/pivotTables/pivotTable*.xml`；此处按当前权威
/// `model.rect` 与页筛选偏移幂等写回 `<location ref>`，并与 `wb.external_pivots` 按部件路径去重，
/// 避免重复保存二次位移，同时完整保留导入 XML 中的其余扩展属性与 `pageFields` 行偏移。
fn sync_imported_pivot_locations(
    path: &Path,
    wb: &Workbook,
    removed_pivot_parts: &std::collections::HashSet<String>,
) -> Result<()> {
    let external_parts: std::collections::HashSet<&str> = wb
        .external_pivots
        .iter()
        .map(|p| p.part.trim_start_matches('/'))
        .collect();
    let parts: std::collections::HashMap<&str, &crate::pivot_engine::PivotTableModel> = wb
        .pivots
        .iter()
        .filter(|p| !p.needs_rebuild(wb) && p.target_sheet < wb.sheets.len())
        .filter_map(|p| {
            let part = p.imported_part.as_deref()?.trim_start_matches('/');
            if part.is_empty()
                || removed_pivot_parts.contains(part)
                || external_parts.contains(part)
            {
                return None;
            }
            Some((part, p))
        })
        .collect();
    if parts.is_empty() {
        return Ok(());
    }
    crate::patch::rewrite_zip_borrowed(
        path,
        |name| parts.contains_key(name.trim_start_matches('/')),
        |name, bytes| {
            let model = parts[name.trim_start_matches('/')];
            let xml = patch_xml_text(bytes, name)?;
            let doc = roxmltree::Document::parse(&xml)?;
            let loc = doc
                .root_element()
                .children()
                .find(|n| n.has_tag_name("location"))
                .ok_or_else(|| anyhow::anyhow!("导入透视表缺少 location 节点"))?;
            let attr = loc
                .unqualified_attr_node("ref")
                .ok_or_else(|| anyhow::anyhow!("导入透视表缺少输出区域 ref"))?;
            let current_loc = parse_pivot_a1_range(attr.value());
            let has_row_page_count = loc
                .unqualified_attr("rowPageCount")
                .and_then(|s| s.parse::<u32>().ok())
                .is_some_and(|v| v > 0);
            if !has_row_page_count && current_loc == Some(model.rect) {
                return Ok(None);
            }
            let out = model.rect;
            let target_rect = if !model.spec.filters.is_empty()
                && model.last_meta.page_filter_rows > 0
                && out.0 + model.last_meta.page_filter_rows <= out.2
            {
                let body_r1 = out.0 + model.last_meta.page_filter_rows;
                let page_max_cols = model
                    .last_meta
                    .page_filter_offsets
                    .iter()
                    .map(|&(_, _, c2)| c2 + 1)
                    .max()
                    .unwrap_or(0);
                let body_c2 = if model.last_meta.body_cols > 0
                    && page_max_cols > model.last_meta.body_cols
                {
                    (out.1 + model.last_meta.body_cols - 1).min(out.3)
                } else {
                    out.3
                };
                (body_r1, out.1, out.2, body_c2)
            } else {
                out
            };
            if current_loc == Some(target_rect) {
                return Ok(None);
            }
            let next = format!(
                "{}:{}",
                crate::model::cell_name(target_rect.0, target_rect.1),
                crate::model::cell_name(target_rect.2, target_rect.3)
            );
            let range = attr.range_value();
            let mut updated = xml.into_owned();
            updated.replace_range(range, &next);
            Ok(Some(updated.into_bytes()))
        },
    )
}

/// Live worksheet source of every imported cache kept by this save.
/// A cache whose tables disagree is left to the structural journal.
fn imported_pivot_cache_sources(
    wb: &Workbook,
    removed_pivot_parts: &std::collections::HashSet<String>,
) -> std::collections::HashMap<String, crate::patch::PivotCacheSource> {
    let mut sources = std::collections::HashMap::new();
    let mut conflicts = std::collections::HashSet::new();
    for p in wb.pivots.iter().filter(|p| !p.needs_rebuild(wb)) {
        let Some(part) = p.imported_cache.as_deref().map(|c| c.trim_start_matches('/')) else {
            continue;
        };
        if part.is_empty() || removed_pivot_parts.contains(part) {
            continue;
        }
        let source = crate::patch::PivotCacheSource {
            rect: p.spec.source,
            whole_columns: p.options.source_whole_columns,
        };
        if sources.insert(part.to_owned(), source).is_some_and(|other| other != source) {
            conflicts.insert(part.to_owned());
        }
    }
    sources.retain(|part, _| !conflicts.contains(part));
    sources
}

/// A private copy of the original, for a save whose own retained copy is gone (removed by a
/// cleaner, or never written). `None` unless the original still is the version that was opened.
fn recovered_template(wb: &Workbook) -> Option<(PrivateWorkbookDir, std::path::PathBuf)> {
    let path = wb.path.as_deref()?;
    let template = wb.package_revision.template(Some(path))?;
    if wb.load_incomplete || wb.office_source.is_some() || template.preserved.ready_path().is_some() {
        return None;
    }
    let opened = template.wait_digest()?;
    let scratch = private_workbook_dir().ok()?;
    let copy = scratch.path().join("base").with_extension(path.extension().unwrap_or_default());
    std::fs::copy(path, &copy).ok()?;
    (SaveTarget::capture(&copy).ok()?.expected_digest() == Some(opened)).then_some((scratch, copy))
}

fn save_plain_base(
    path: &Path, input: &mut Cow<'_, Workbook>, base_override: Option<&Path>,
) -> Result<CellWrite> {
    let borrowed = match *input {
        Cow::Borrowed(book) => Some(book),
        Cow::Owned(_) => None,
    };
    let recovered = base_override.is_none().then(|| recovered_template(input)).flatten();
    let source = if input.load_incomplete {
        None
    } else {
        base_override.filter(|p| p.exists()).map(Path::to_path_buf)
            .or_else(|| input.office_source.as_ref().and_then(|s| s.normalized_path()).filter(|p| p.exists()).map(Path::to_path_buf))
            .or_else(|| input.decrypted.as_ref().filter(|p| p.exists()).cloned())
            .or_else(|| {
                input
                    .package_revision
                    .template(input.path.as_deref())
                    .and_then(|s| s.preserved.ready_path())
            })
            .or_else(|| recovered.as_ref().map(|(_, copy)| copy.clone()))
            .or_else(|| input.path.as_ref()
                .filter(|p| p.exists() && input.package_revision.expected(p).is_none()).cloned())
            .or_else(|| input.base_package.as_ref().map(|b| b.path.clone()).filter(|p| p.exists()))
    };
    if input
        .office_source
        .as_ref()
        .is_some_and(|s| s.delegated_full_rewrite)
    {
        let snapshot = input.to_mut();
        snapshot.names_dirty = true;
        snapshot.protection_dirty = true;
        snapshot.file_sharing_dirty = true;
        for sheet in &mut snapshot.sheets {
            sheet.saved_cells = None;
            sheet.source_cells = None;
            rewrite_shared_sheet(sheet);
        }
    }
    let mut flags = Vec::new();
    let mut restored = Vec::new();
    let result = save_plain_at(path, input, source.as_deref(), &mut flags, &mut restored);
    if let Some(book) = borrowed {
        *input = Cow::Borrowed(book);
    } else if let Cow::Owned(book) = input {
        restore_sheet_flags(book, &mut flags);
        for (index, original) in restored {
            book.sheets[index] = original;
        }
    }
    let mut write = result?;
    for part in rich_errors::sync(path, input, source.as_deref())? {
        write.trusted_parts.remove(&part);
    }
    Ok(write)
}

fn save_plain_at(
    path: &Path,
    input: &mut Cow<'_, Workbook>,
    base_override: Option<&Path>,
    flags: &mut Vec<OriginalSheetFlags>,
    restored: &mut Vec<(usize, Sheet)>,
) -> Result<CellWrite> {
    let wb: &Workbook = input;
    note_save_target(path);

    struct StageCleanup;
    impl Drop for StageCleanup {
        fn drop(&mut self) {
            crate::patch::clear_stage();
        }
    }
    let _stage_cleanup = StageCleanup;

    // 打开不完整的簿子：所有保存入口（界面、另存为选回原路径、图表提交、脚本）
    // 都不许覆盖原文件——没读到的内容写回去就是永久丢失。
    if wb.load_incomplete {
        if let Some(orig) = wb.path.as_ref().filter(|p| same_file(p, path)) {
            anyhow::bail!(
                "打开不完整，拒绝覆盖原文件 {}（请另存为新文件）",
                orig.display()
            );
        }
    }
    let prof = std::env::var("SC_SAVE_PROF").is_ok();
    let fail_step_active = std::env::var("SC_FAIL_SAVE_STEP").is_ok();
    let t_read = std::time::Instant::now();
    // 基准文件必须用「打开时的原文件」，不能用另存的目标路径：
    // 否则另存出来的文件会丢掉合并单元格、样式、数据验证、图片等未重建的部件。
    let original_base = base_override.unwrap_or(path).to_path_buf();
    if has_biff8_only_vba(wb) || (wb.has_vba && crate::vba::binary_project(&original_base)) {
        anyhow::bail!("无法将旧版 .xls 的二进制 VBA 宏工程直接转换为 .xlsm/.xlsx；请直接保存或另存为 .xls 副本以完整保留宏（如需转为 .xlsm 请在 Excel 中另存）");
    }
    let recovered = wb.package_revision.sheet_origins.recover(&original_base, wb)?;
    let original_base = recovered.as_ref().map(|b| b.path.clone()).unwrap_or(original_base);
    delta::verify_note_sources(&original_base, wb)?;
    // .xls / .xlsb 这类二进制基准不是 zip 包：不能当包结构模板，按全新文件从模型重建。
    let original_base = if std::fs::File::open(&original_base)
        .ok()
        .and_then(|f| zip::ZipArchive::new(std::io::BufReader::with_capacity(64 * 1024, f)).ok())
        .is_some_and(|z| z.index_for_name("xl/workbook.xml").is_some())
    {
        original_base
    } else {
        path.to_path_buf()
    };
    // 先在基准包上协调工作表的增删改名与重排，保留既有工作表部件路径与非网格部件。
    let mut prepared_base = structure::prepare_base(&original_base, path, wb)?;
    let axis_shifts = wb.unsaved_shifts();
    let sheet_renames: Vec<(String, Option<String>)> =
        if prepared_base.path != original_base && original_base.exists() {
            crate::patch::sheet_targets(&original_base)
                .ok()
                .map(|old_targets| {
                    old_targets
                        .into_iter()
                        .filter_map(|(old_name, old_part)| {
                            let new_name = wb
                                .sheets
                                .iter()
                                .find(|s| s.source_part.as_deref() == Some(old_part.as_str()))
                                .map(|s| s.name.clone());
                            if new_name.as_deref() == Some(old_name.as_str()) {
                                None
                            } else {
                                Some((old_name, new_name))
                            }
                        })
                        .collect()
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };
    let base = prepared_base.path.clone();
    // Single ZIP probe on `base`: check VBA presence, reusability metadata, custom source props,
    // and main Content-Type together, eliminating redundant `File::open` + ZIP central directory scans.
    let (base_has_vba, base_reusable_ok, base_ct_is_xlsx, base_has_sc_src) = if base.exists() {
        std::fs::File::open(&base)
            .ok()
            .and_then(|f| {
                zip::ZipArchive::new(std::io::BufReader::with_capacity(64 * 1024, f)).ok()
            })
            .map(|mut zip| {
                let has_vba = zip.index_for_name("xl/vbaProject.bin").is_some();
                let ct_is_xlsx = zip
                    .index_for_name("[Content_Types].xml")
                    .and_then(|_| read_zip_text(&mut zip, "[Content_Types].xml").ok())
                    .is_some_and(|ct| {
                        ct.contains("application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml")
                    });
                let mut has_sc_src = !crate::external::read_sources_from_zip(&mut zip, &[]).is_empty();
                let reusable = !fail_step_active
                    && zip
                        .index_for_name("xl/workbook.xml")
                        .and_then(|_| read_zip_text(&mut zip, "xl/workbook.xml").ok())
                        .is_some_and(|wb_xml| {
                            has_sc_src |= wb_xml.contains("_sc_src_");
                            if crate::patch::date1904_xml(&wb_xml) != wb.date_system.is_1904() {
                                return false;
                            }
                            let rels_xml = zip
                                .index_for_name("xl/_rels/workbook.xml.rels")
                                .and_then(|_| {
                                    read_zip_text(&mut zip, "xl/_rels/workbook.xml.rels").ok()
                                });
                            let bt =
                                crate::patch::sheet_targets_xml(Some(&wb_xml), rels_xml.as_deref());
                            bt.len() == wb.sheets.len()
                                && wb.sheets.iter().all(|s| bt.contains_key(&s.name))
                        });
                (has_vba, reusable, ct_is_xlsx, has_sc_src)
            })
            .unwrap_or((false, false, false, false))
    } else {
        (false, false, false, false)
    };
    let vba = if wb.has_vba || base_has_vba {
        crate::vba::ooxml_vba(&base)
    } else {
        None
    };
    if wb.has_vba && vba.is_none() {
        anyhow::bail!("找不到工作簿的 VBA 工程，已中止保存以保留原文件");
    }
    // 原地保存时，写盘会把 base 覆盖掉——先把基准复制一份出来
    let restore_src = if base == path && base.exists() {
        let tmp = path.with_extension("preserve.tmp");
        std::fs::copy(&base, &tmp).context("无法保留原地保存基准")?;
        Some(tmp)
    } else {
        None
    };
    let restore_base = restore_src.clone().unwrap_or_else(|| base.clone());
    let _restore_cleanup = RestoreFile(restore_src);
    let has_restore_base = restore_base.exists();
    let fresh_base = !base.exists();

    let logical_ext = {
        let name = path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        let logical = match name.strip_prefix(".~").and_then(|r| r.split_once(".saving-")) {
            Some((head, _)) => head.to_string(),
            None => name,
        };
        std::path::Path::new(&logical)
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase())
    };
    let wants_macro = logical_ext.as_deref() == Some("xlsm");
    let target_is_xlsx = logical_ext.as_deref() == Some("xlsx");

    // 快路径 1：全新工作簿且无需任何后置元数据补丁 → 单遍原生纯流式直接落盘！
    if fresh_base && fresh::can_write_direct(wb, wants_macro) {
        let mut fresh_res = fresh::write_direct(path, wb)?;
        crate::excel_multiselect::sync(path, wb)?;
        if !wb.cell_images.is_empty()
            || !wb.retired_cell_images.is_empty()
            || wb.cell_images_dirty
            || wb.save_compaction.media
        {
            let mut empty_shells = std::collections::HashMap::new();
            crate::patch::begin_stage_for(path);
            crate::cell_images::write_workbook(path, wb)?;
            if wb.save_compaction.media {
                let _ = crate::fixups::prune_orphan_media_staged(path)?;
            }
            commit_stage_fast(
                path,
                None,
                wb,
                &mut fresh_res.trusted_parts,
                &mut empty_shells,
            )?;
        }
        if !fresh_res.handled_audit {
            crate::audit::sync_package_audit(path, wb)?;
        }
        if prof {
            eprintln!(
                "  [save] 单遍原生流式直写 {:.3}s rss {:.0}MB",
                t_read.elapsed().as_secs_f64(),
                crate::mem::rss_mb()
            );
        }
        return Ok(CellWrite {
            styles: fresh_res.styles,
            used_delta: false,
            cell_xfs_preserved: false,
            created_charts: std::collections::HashMap::new(),
            trusted_parts: fresh_res.trusted_parts,
            style_xf_updates: std::collections::HashMap::new(),
            rebuilt_non_canonical_xfs: fresh_res.rebuilt_non_canonical_xfs,
            updated_clean_shells: fresh_res.updated_clean_shells,
            ..Default::default()
        });
    }

    let streamed: Vec<bool> = vec![fresh_base; wb.sheets.len()];
    if fresh_base {
        flags.extend(
            input
                .to_mut()
                .sheets
                .iter_mut()
                .zip(&streamed)
                .map(|(sheet, &s)| OriginalSheetFlags::prepare(sheet, s)),
        );
    } else if !prepared_base.restored_sheets.is_empty() {
        // Force the new-sheet path before deciding whether to reuse cell XML.
        // Keep the worker snapshot intact for its caller even on a failed save.
        let book = input.to_mut();
        for &index in &prepared_base.restored_sheets {
            let sheet = &mut book.sheets[index];
            restored.push((index, sheet.clone()));
            detach_restored_sheet(sheet);
            // Don't create an empty drawing merely because an ordinary grid
            // was detached from a removed worksheet part.
            sheet.pictures_dirty = !sheet.pictures.is_empty();
            sheet.textboxes_dirty = !sheet.textboxes.is_empty();
            sheet.foreign_anchors_dirty = !sheet.foreign_anchors.is_empty();
        }
    }
    let wb: &Workbook = input;
    let formula_names = crate::collect_formula_names(wb);
    let names_need_table_rewrite = crate::workbook_names_need_table_rewrite(wb, &formula_names);
    let sheet_needs_table_sync = |s: &crate::model::Sheet| -> bool {
        s.tables_dirty
            || (!fresh_base
                && s.source_part.is_some()
                && s.tables.iter().any(|t| {
                    let raw_display = if t.display.is_empty() { t.name.as_str() } else { t.display.as_str() };
                    !raw_display.is_empty() && crate::table::looks_like_cell_ref(raw_display)
                }))
    };
    let sheet_needs_rebuild = |s: &crate::model::Sheet| -> bool {
        fresh_base
            || s.cell_data_needs_save()
            || crate::sheet_cells_need_table_rewrite(s, &formula_names)
            || s.styles_dirty
            || s.row_styles_dirty
            || s.col_styles_dirty
            || s.merges_dirty
            || s.rich_dirty
            || !s.style_edits.is_empty()
    };
    let force_rebuild_compaction = !wb.save_compaction.is_empty() || wb.cell_images_dirty;
    let reusable_package =
        !fresh_base && has_restore_base && !fail_step_active && base_reusable_ok && !force_rebuild_compaction;

    let t_write = std::time::Instant::now();
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        let _ = std::fs::create_dir_all(parent);
    }
    let unchanged_cells = !wb.sheets.iter().any(&sheet_needs_rebuild);
    let any_delta_aux = wb.sheets.iter().any(|s| {
        s.layout_dirty
            || s.freeze_dirty
            || s.filter_dirty
            || s.page_dirty
            || s.cf_dirty
            || s.dv_dirty
            || s.notes_dirty
    }) || wb.audit.log.is_some()
        || wb.audit.strip_on_save;
    let mut saved_styles = None;
    let delta_summary = if reusable_package && (!unchanged_cells || any_delta_aux) {
        delta::write_with_style_receipt(&restore_base, path, wb, &mut saved_styles)?
    } else {
        delta::DeltaSummary::default()
    };
    let patched = delta_summary.patched;
    let mut handled_audit = patched && delta_summary.handled_audit;
    let can_bypass = reusable_package && (unchanged_cells || patched);
    // 外链关系的原文（URL/TargetMode）：纯 Bypass 且没有任何会改写 .rels 的脏标记时无需整包扫描与回写
    let any_rels_dirty = wb.sheets.iter().any(|s| {
        s.hyperlinks_dirty
            || s.notes_dirty
            || s.threads_dirty
            || s.tables_dirty
            || s.charts_dirty
            || !s.deleted_charts.is_empty()
            || s.pictures_dirty
            || s.textboxes_dirty
            || s.foreign_anchors_dirty
            || s.source_part.is_none()
            || s.charts.iter().any(|c| c.part.is_empty())
    }) || wb.links_removed
        || !axis_shifts.is_empty()
        || wb.links.iter().any(|l| l.part.is_empty())
        || wb.pivots.iter().any(|p| p.needs_rebuild(wb))
        || !prepared_base.removed_pivot_parts.is_empty()
        || !wb.external_pivots.is_empty();
    let external_rels = if fresh_base || (can_bypass && !fail_step_active && !any_rels_dirty) {
        Vec::new()
    } else {
        crate::notes::capture_external_rels(if has_restore_base { &restore_base } else { path })
    };
    let has_verified_baseline = !wb.load_incomplete
        && !fail_step_active
        && (wb.package_revision.template(None).is_some()
            || wb.base_package.is_some()
            || base_override.is_some());
    let has_any_charts = wb
        .sheets
        .iter()
        .any(|s| !s.charts.is_empty() || !s.deleted_charts.is_empty());
    let any_chart_edits = wb
        .sheets
        .iter()
        .any(|s| s.charts_dirty || !s.deleted_charts.is_empty());
    // 当绕过 delta（例如仅移动/插入图片、改视图、插单元格图片、或纯改表名）且 Stage 1/2
    // 均无需触碰磁盘包时，推迟 `base -> path` 拷贝：Stage 3 直接透明读取 `restore_base`，
    // 落盘时单遍直接生成 `path`（彻底省去 350+ MiB 先拷贝再重写的双倍写入！）。
    let defer_base_copy = can_bypass
        && !patched
        && base != path
        && !fail_step_active
        && !wb.has_vba
        && !base_has_vba
        && vba.is_none()
        && wb.pivot_cache_base.definitions.is_empty()
        && wb.sources.is_empty()
        && !base_has_sc_src
        && !wb
            .pivots
            .iter()
            .any(|p| p.imported_part.is_some() && !p.needs_rebuild(wb))
        && wb.external_pivots.is_empty()
        && axis_shifts.is_empty()
        && !wb.names_dirty
        && !names_need_table_rewrite
        && wb.save_compaction.is_empty()
        && !wb.cell_images_dirty
        && !any_chart_edits
        && !wb.links_removed
        && wb.links.is_empty()
        && external_rels.is_empty()
        && wb.audit.log.is_none()
        && !wb.audit.strip_on_save
        && !wb.sheets.iter().any(|s| {
            s.source_part.is_none()
                || s.cf_dirty
                || s.dv_dirty
                || s.freeze_dirty
                || s.filter_dirty
                || s.page_dirty
                || s.sparklines_dirty
                || s.hyperlinks_dirty
                || s.notes_dirty
                || s.threads_dirty
                || sheet_needs_table_sync(s)
                || crate::sheet_cf_needs_table_rewrite(s, &formula_names)
                || crate::sheet_dv_needs_table_rewrite(s, &formula_names)
                || s.dv.iter().any(|v| {
                    v.multi_select || v.pill_style || !v.option_colors.is_empty() || v.cascade_clear
                })
        });
    let mut trusted_parts = if patched {
        delta_summary.trusted_parts
    } else if can_bypass && !defer_base_copy && has_verified_baseline {
        collect_baseline_raw_signatures(&restore_base, &prepared_base.modified_parts)
    } else {
        std::collections::HashMap::new()
    };
    let mut updated_clean_shells = if patched {
        delta_summary.updated_clean_shells
    } else {
        std::collections::HashMap::new()
    };
    let mut rebuilt_non_canonical_xfs: std::collections::HashMap<
        u64,
        std::sync::Arc<crate::store::CellStyles>,
    > = std::collections::HashMap::new();
    let mut rebuild_xfs_preserved = false;

    let mut handled_layout_sheets: std::collections::HashSet<u64> = std::collections::HashSet::new();
    let mut handled_filter_sheets: std::collections::HashSet<u64> = std::collections::HashSet::new();
    let mut handled_freeze_sheets: std::collections::HashSet<u64> = std::collections::HashSet::new();
    let mut handled_cf_sheets: std::collections::HashSet<u64> = if patched {
        delta_summary.handled_cf_sheets
    } else {
        std::collections::HashSet::new()
    };
    let mut handled_dv_sheets: std::collections::HashSet<u64> = if patched {
        delta_summary.handled_dv_sheets
    } else {
        std::collections::HashSet::new()
    };
    if can_bypass {
        if !patched && base != path && !defer_base_copy {
            std::fs::copy(&base, path).with_context(|| format!("写入失败 {}", path.display()))?;
        }
        if prof {
            eprintln!(
                "  [save] 沿用基准包写回 {:.3}s rss {:.0}MB",
                t_read.elapsed().as_secs_f64(),
                crate::mem::rss_mb()
            );
        }
    } else if fresh_base {
        fresh::write_fresh_skeleton(path, wb)?;
        if prof {
            eprintln!(
                "  [save] 生成轻量骨架 {:.3}s rss {:.0}MB",
                t_read.elapsed().as_secs_f64(),
                crate::mem::rss_mb()
            );
        }
    } else {
        let rebuild_res = fresh::rebuild_from_base(&restore_base, path, wb)?;
        if let Some(st) = rebuild_res.styles {
            saved_styles = Some(st);
        }
        trusted_parts.extend(rebuild_res.trusted_parts);
        handled_layout_sheets = rebuild_res.handled_layout_sheets;
        handled_filter_sheets = rebuild_res.handled_filter_sheets;
        handled_freeze_sheets = rebuild_res.handled_freeze_sheets;
        handled_cf_sheets = rebuild_res.handled_cf_sheets;
        handled_dv_sheets = rebuild_res.handled_dv_sheets;
        handled_audit = rebuild_res.handled_audit;
        rebuilt_non_canonical_xfs = rebuild_res.rebuilt_non_canonical_xfs;
        updated_clean_shells.extend(rebuild_res.updated_clean_shells);
        rebuild_xfs_preserved = rebuild_res.cell_xfs_preserved;
        if prof {
            eprintln!(
                "  [save] 原生流式重打包 {:.3}s rss {:.0}MB",
                t_read.elapsed().as_secs_f64(),
                crate::mem::rss_mb()
            );
        }
    }

    let had_vba_blob = vba.is_some();
    let mut table_filters = TableFilters::new();
    let mut base_zip_parts: std::collections::HashSet<String> = std::collections::HashSet::new();
    let stage2_committed = if defer_base_copy {
        if !fresh_base && has_any_charts {
            base_zip_parts = std::fs::File::open(&restore_base)
                .ok()
                .and_then(|f| {
                    zip::ZipArchive::new(std::io::BufReader::with_capacity(64 * 1024, f)).ok()
                })
                .map(|z| z.file_names().flatten().map(|n| n.into_owned()).collect())
                .unwrap_or_default();
        }
        0
    } else {
        // 第一批内存暂存合并（vba / pivot-definitions / sources）
        crate::patch::begin_stage_for(path);

        if fail_step_active && !can_bypass {
            must_save!("merge-sheet-data", Ok(()));
        }

        if let Some(v) = vba {
            let has_vba_now = crate::patch::stage_entries(path)
                .iter()
                .any(|n| n == "xl/vbaProject.bin");
            if fail_step_active || !has_vba_now {
                must_save!("vba", crate::vba::restore_vba(path, &v));
            }
        } else if wb.has_vba
            && !crate::patch::stage_entries(path)
                .iter()
                .any(|n| n == "xl/vbaProject.bin")
        {
            anyhow::bail!(
                "无法保留工作簿中的 VBA 宏工程（原始宏部件来源不可用），已中止保存以防静默丢失宏"
            );
        }

        // 同步透视表缓存定义（仅当定义随改名/编辑有变化时回写；原包未变更的缓存已由原生重打包原样拷贝）
        if has_restore_base && !wb.pivot_cache_base.definitions.is_empty() {
            let mut definitions = pivot_definitions(&restore_base);
            let changes: Vec<_> = wb
                .pivot_cache_base
                .sheets
                .iter()
                .filter_map(|(id, old)| {
                    let new = wb
                        .sheets
                        .iter()
                        .find(|s| s.identity == *id)
                        .map(|s| s.name.clone());
                    (new.as_ref() != Some(old)).then(|| (old.clone(), new))
                })
                .collect();
            let mut defs_changed = false;
            let session_token = wb.pivot_session.token();
            for (name, body) in &wb.pivot_cache_base.definitions {
                // The package builder already removed these caches and their relationships.
                // Restoring an old definition here would leave an unregistered duplicate.
                if prepared_base.removed_pivot_parts.contains(name) {
                    continue;
                }
                // F10：仅更新基准包中仍然存在且非本会话已落盘的旧导入缓存；
                // 不再对已不存在的条目 `definitions.push`（避免复活已删除缓存），
                // 也不得用打开时的旧缓存字节覆盖本会话已更新并保留的新缓存。
                let Some((_, old)) = definitions.iter_mut().find(|(part, _)| part == name) else {
                    continue;
                };
                if is_session_pivot_cache_xml(old, session_token) {
                    continue;
                }
                let body = structure::rewrite_pivot_source(body, &changes)?;
                if *old != body {
                    *old = body;
                    defs_changed = true;
                }
            }
            if !definitions.is_empty() && defs_changed {
                crate::patch::append_entries(path, &definitions).context("保留透视表缓存定义失败")?;
            }
        }

        // 数据源存成"自定义文档属性"
        let skip_sources = !fail_step_active && wb.sources.is_empty() && !base_has_sc_src;
        if std::env::var("SC_NO_SRC_PROP").is_err() && !skip_sources {
            must_save!(
                "sources",
                crate::external::write_sources_from(
                    path,
                    &wb.sources,
                    has_restore_base.then_some(restore_base.as_path()),
                )
            );
            // Preserve any same-stage metadata, including additions made before this step.
            if handled_audit && (wb.audit.log.is_some() || wb.audit.strip_on_save) {
                crate::audit::stage_package_audit(path, wb)?;
            }
        }

        if wb
            .pivots
            .iter()
            .any(|p| p.imported_part.is_some() && !p.needs_rebuild(wb))
        {
            must_save!(
                "imported-pivot-location",
                sync_imported_pivot_locations(path, wb, &prepared_base.removed_pivot_parts)
            );
        }

        // 透视表缓存里的源区域（均阶段感知，保持 Stage 1 持续合并，免掉多余全包落盘）
        if !wb.external_pivots.is_empty() {
            must_save!("external-pivot-location", crate::pivot_parse::external::write_locations(path, wb));
        }
        if !axis_shifts.is_empty() {
            must_save!(
                "pivot-shifts",
                crate::patch::shift_pivot_caches_skip_session(
                    path,
                    &axis_shifts,
                    wb.pivot_session.token(),
                )
            );
        }
        let live_sources = imported_pivot_cache_sources(wb, &prepared_base.removed_pivot_parts);
        if !live_sources.is_empty() {
            must_save!(
                "imported-pivot-source",
                crate::patch::sync_pivot_cache_sources(
                    path,
                    &live_sources,
                    wb.pivot_session.token(),
                )
            );
        }

        // 自定义名称（新建簿绕过 write_direct 时骨架不含 definedNames，需同步写出）
        if wb.names_dirty || names_need_table_rewrite || (fresh_base && !wb.names.is_empty()) {
            crate::patch::write_user_names_with_tables_and_hidden(
                path,
                &wb.names,
                &wb.hidden_names,
                &formula_names,
            )
            .context("名称回写失败")?;
        }
        if wb.sources.is_empty()
            && std::env::var("SC_NO_SRC_PROP").is_err()
            && (base_has_sc_src || wb.names.iter().any(|(n, _, _)| n.starts_with("_sc_src_")))
        {
            crate::external::clear_legacy_sources(path)?;
        }

        // 收集当前目标包实际已存在的部件集合（复用当前活跃 stage 视图，零额外磁盘重开）：
        // - 新建基准包（fresh_base）尚无旧图表部件；
        // - 共享盘访客从 T0 基准包另存副本或接管保存时，宿主随后落盘并经 `OoxmlChartSaveReceipt`
        //   回填的 `ch.part` 并不在 T0 基准包里，必须按新图表插入而非对不存在的部件执行 `replace_chart`。
        if !fresh_base && has_any_charts {
            base_zip_parts = crate::patch::stage_entries(path).into_iter().collect();
        }
        // Chart edits always enter this stage. Undo can restore an old part
        // name even after an adopted deletion removed its XML. Only a real
        // source can preserve an opaque chart; ordinary charts can be rebuilt.
        if any_chart_edits {
            anyhow::ensure!(
                !wb.sheets.iter().any(|s| s.charts.iter().any(|c| {
                    (c.is_chartex || matches!(c.kind, crate::charts::ChartKind::Unknown))
                        && if c.part.is_empty() {
                            c.content_dirty
                        } else {
                            !fresh_base && s.charts_dirty && !base_zip_parts.contains(&c.part)
                        }
                })),
                "无法完整重建缺少原始文件部件的扩展图表，已保留原件"
            );
        }

        // 图表删除、内容改写、锚点移动、引用改写与数据缓存同步（均已阶段感知，与后续表格/CF/DV/外链合并为单次 ZIP 落盘）
        if !fresh_base {
            let chart_theme = std::cell::OnceCell::new();
            let edited_sheets: Vec<&str> = wb
                .sheets
                .iter()
                .filter(|s| s.cell_data_needs_save())
                .map(|s| s.name.as_str())
                .collect();
            for sheet in wb.sheets.iter() {
                let sheet_has_linked_edits = !edited_sheets.is_empty()
                    && sheet.charts.iter().any(|ch| {
                        !ch.part.is_empty()
                            && base_zip_parts.contains(&ch.part)
                            && ch.pivot_source.is_empty()
                            && crate::chart_write::chart_references_any_sheet(
                                ch,
                                &sheet.name,
                                &edited_sheets,
                            )
                    });
                if !sheet.charts_dirty && sheet.deleted_charts.is_empty() && !sheet_has_linked_edits {
                    continue;
                }
                // 1. 先摘除已删除的旧图表部件（若撤销恢复后仍在 live 列表中或不在当前基准包中则跳过）
                for (drawing, part) in &sheet.deleted_charts {
                    if drawing.is_empty() || part.is_empty() || !base_zip_parts.contains(part) {
                        continue;
                    }
                    if sheet.charts.iter().any(|c| c.part == *part) {
                        continue;
                    }
                    must_save!(
                        "chart-delete",
                        crate::chart_write::delete_chart(path, drawing, part)
                    );
                }
                // 2. 更新当前基准包内已有图表的锚点、内容、引用、pivotSource 或过期缓存
                for ch in &sheet.charts {
                    if ch.part.is_empty() || !base_zip_parts.contains(&ch.part) {
                        continue;
                    }
                    if ch.content_dirty
                        && !ch.is_chartex
                        && !matches!(ch.kind, crate::charts::ChartKind::Unknown)
                    {
                        must_save!(
                            "chart-replace",
                            crate::chart_write::replace_edited_chart(
                                path,
                                wb,
                                &sheet.name,
                                ch,
                                &edited_sheets,
                                chart_theme.get_or_init(|| crate::style_theme::load(path, &[])),
                            )
                        );
                    } else {
                        let linked_data_edited = !edited_sheets.is_empty()
                            && ch.pivot_source.is_empty()
                            && crate::chart_write::chart_references_any_sheet(
                                ch,
                                &sheet.name,
                                &edited_sheets,
                            );
                        let update_refs = !ch.ref_fixes.is_empty()
                            || (ch.content_dirty
                                && (ch.is_chartex
                                    || matches!(ch.kind, crate::charts::ChartKind::Unknown)));
                        if update_refs || sheet.charts_dirty || linked_data_edited {
                            must_save!(
                                "chart-refs",
                                crate::chart_write::patch_existing_chart_in_place(
                                    path,
                                    wb,
                                    &sheet.name,
                                    ch,
                                    update_refs,
                                    sheet.charts_dirty,
                                    linked_data_edited,
                                    &edited_sheets,
                                )
                            );
                        }
                    }
                }
            }
        }

        // 表格对象挂载：仅新建表或故障注入检查时挂载（既有基准表的 tableParts 已由原生重打包完整保留）
        if !can_bypass {
            for sheet in wb.sheets.iter() {
                if !sheet.tables.is_empty()
                    && (fresh_base || sheet.source_part.is_none() || fail_step_active)
                    && std::env::var("SC_NO_TABLE_ATTACH").is_err()
                {
                    must_save!(
                        "table-attach",
                        crate::table::attach_with_tables(path, &sheet.name, &sheet.tables, &formula_names, Some(sheet))
                    );
                }
            }
        }

        let any_cf = wb.sheets.iter().any(|s| {
            !handled_cf_sheets.contains(&s.identity)
                && (s.cf_dirty
                    || crate::sheet_cf_needs_table_rewrite(s, &formula_names)
                    || ((fresh_base || s.source_part.is_none() || fail_step_active)
                        && !s.cf.blocks.is_empty()))
        });
        let any_dv = wb.sheets.iter().any(|s| {
            !handled_dv_sheets.contains(&s.identity)
                && (s.dv_dirty
                    || crate::sheet_dv_needs_table_rewrite(s, &formula_names)
                    || ((fresh_base || s.source_part.is_none() || fail_step_active) && !s.dv.is_empty()))
        });
        let any_freeze = !delta_summary.handled_freeze
            && wb
                .sheets
                .iter()
                .any(|s| s.freeze_dirty && !handled_freeze_sheets.contains(&s.identity));
        // A ListObject owns its filter in the table part, even when the worksheet
        // delta has already handled the row visibility and worksheet-level filters.
        let mut table_colors = false;
        for (si, sh) in wb.sheets.iter().enumerate() {
            if !(fresh_base || sh.source_part.is_none() || sh.tables_dirty || sh.filter_dirty) {
                continue;
            }
            // BIFF8 没有 OOXML 部件路径，已读到的表格级开关不能按新表默认开启。
            let imported_binary = sh.biff8_origin.is_some()
                || wb.path.as_deref().and_then(Path::extension).is_some_and(|e| e.eq_ignore_ascii_case("xls"));
            let default_arrows = sh.source_part.is_none() && !imported_binary
                && !flags.get(si).map_or(sh.filter_dirty, |original| original.filter_dirty);
            for table in &sh.tables {
                let mut xml = String::new();
                if let Some(range) = table.filter_range() {
                    if let Some(f) = sh.filter_for_range(range) {
                        if f.has_any_color_filter() {
                            // Resolve every table's colors against the workbook's shared DXFs below.
                            table_colors = true;
                        } else {
                            xml = crate::patch::auto_filter_xml(f);
                        }
                    } else if default_arrows {
                        xml = crate::patch::auto_filter_xml(&crate::sort_filter::Filter::new(
                            range.0, range.1, range.2, range.3,
                        ));
                    }
                }
                table_filters.entry(sh.name.clone()).or_default().insert(table.range, xml);
            }
        }
        let any_filter = !delta_summary.handled_filter
            && wb.sheets.iter().any(|s| {
                !handled_filter_sheets.contains(&s.identity)
                    && (s.filter_dirty
                        || ((fresh_base || s.source_part.is_none())
                            && worksheet_filter(s)
                                .is_some_and(|f| f.has_any_color_filter())))
            });
        let any_page = !delta_summary.handled_page && wb.sheets.iter().any(|s| s.page_dirty);
        let any_arr = fail_step_active && !can_bypass && wb.sheets.iter().any(|s| !s.arrays.is_empty());
        if any_cf || any_dv || any_freeze || any_filter || any_page || any_arr || table_colors {
            must_save!(
                "cf-patch",
                apply_cf_patch(
                    path,
                    wb,
                    any_cf,
                    any_dv,
                    any_freeze,
                    any_filter,
                    any_page,
                    fresh_base || fail_step_active,
                    &handled_filter_sheets,
                    &handled_freeze_sheets,
                    &handled_cf_sheets,
                    &handled_dv_sheets,
                    &mut table_filters,
                )
            );
        }
        if prof {
            eprintln!("  [save] 其余补丁 {:.2}s", t_write.elapsed().as_secs_f64());
        }
        let t_fix = std::time::Instant::now();
        if fail_step_active && !can_bypass {
            for step in [
                "fixups-migrate-sheet-rels",
                "fixups-drawing-rels",
                "fixups-dedupe-rels",
                "fixups-prune-orphans",
                "fixups-sheet-refs",
                "fixups-workbook-rels",
                "fixups-drawing-props",
                "fixups-content-types",
                "restore-unedited-sheets",
                "rehome-sheets",
                "workbook-skeleton",
                "base-sheet-rels",
                "fixups-content-types-2",
                "fixups-prune-orphans-2",
                "styles-count",
                "shared-strings-rel",
                "content-types",
                "prune-content-types",
            ] {
                must_save!(step, Ok(()));
            }
        }
        // 跨工作簿引用：先把缺的部件补齐（用户新加的工作簿），再按本簿实际引用的范围写回缓存
        if (wb.links_removed || !wb.links.is_empty()) && std::env::var("SC_NO_XLINKS").is_err() {
            must_save!("xlink-parts", crate::xlinks::ensure_parts_for_wb(path, wb));
        }
        if !wb.links.is_empty() && std::env::var("SC_NO_XLINKS").is_err() {
            let refreshed = must_save!("xlink-cache", crate::xlinks::write_cache_for_wb(path, wb));
            if refreshed > 0 && prof {
                eprintln!("  [save] 刷新 {refreshed} 个外部链接缓存");
            }
        }
        let committed = match commit_stage_fast(
            path,
            Some(&restore_base),
            wb,
            &mut trusted_parts,
            &mut updated_clean_shells,
        ) {
            Ok(n) if n > 0 => {
                if prof {
                    eprintln!("  [save] 一次落盘 {n} 个部件");
                }
                n
            }
            Ok(_) => 0,
            Err(e) => return Err(e).context("保存补丁落盘失败"),
        };
        if prof {
            eprintln!("  [save] 收尾修补 {:.2}s", t_fix.elapsed().as_secs_f64());
        }
        committed
    };
    // 第三批内存暂存合并：布局、隐藏行、分级、标签色、保护、迷你图、文本框、图片、单元格图片、视图与收尾校验
    if defer_base_copy {
        crate::patch::begin_stage_with_base(path, &restore_base);
    } else {
        crate::patch::begin_stage_for(path);
    }

    // 列宽/行高/手动隐藏的行列：仅在存在未由 delta/重建处理的脏布局工作表（或故障注入测试）时才调用，
    // 彻底避免纯数值编辑每次进入布局补丁分支。
    let any_pending_layout = wb
        .sheets
        .iter()
        .any(|s| s.layout_dirty && !handled_layout_sheets.contains(&s.identity));
    if fail_step_active || (!delta_summary.handled_layout && any_pending_layout) {
        let cols_only_sheets: std::collections::HashSet<u64> = if fresh_base {
            wb.sheets
                .iter()
                .zip(&streamed)
                .filter_map(|(s, &is_streamed)| is_streamed.then_some(s.identity))
                .collect()
        } else {
            std::collections::HashSet::new()
        };
        must_save!(
            "layout",
            crate::patch::apply_layout_except_cols_only_for(
                path,
                wb,
                &handled_layout_sheets,
                &cols_only_sheets,
                fresh_base,
            )
        );
    }
    // 手动隐藏行来源写成隐藏 definedName（直接存闭区间 SCMH2，避免百万行展开 HashSet）；
    // 仅当隐藏行集合、原地高级筛选、工作表名/结构或自定义名称可能变化时才校验/回写，
    // 彻底避免纯数值/公式/样式保存反复打开/改写 xl/workbook.xml。
    let need_manual_hidden_check = fresh_base
        || fail_step_active
        || !can_bypass
        || wb.names_dirty
        || prepared_base.path != original_base
        || wb.sheets.iter().any(|s| {
            s.source_part.is_none()
                // The Advanced Filter marker can change while the hidden rows stay equal.
                || s.filter_dirty
                || s.source_cells
                    .as_ref()
                    .is_none_or(|src| !src.manual_hidden_unchanged(s))
        });
    if need_manual_hidden_check {
        let manual_hidden: std::collections::BTreeMap<String, Vec<(u32, u32)>> = crate::patch::manual_hidden_payload(wb);
        let skip_noop_manual_hidden = !fail_step_active
            && crate::patch::stage_read_part(path, "xl/workbook.xml")
                .and_then(|b| patch_xml_text(&b, "xl/workbook.xml").ok().map(|s| s.into_owned()))
                .is_some_and(|xml| {
                    if manual_hidden.is_empty() {
                        !xml.contains(crate::patch::MANUAL_HIDDEN_NAME)
                    } else {
                        crate::patch::encode_manual_hidden_intervals(&manual_hidden)
                            .ok()
                            .is_some_and(|encoded| {
                                let needle = format!(
                                    "name=\"{}\" hidden=\"1\">{encoded}<",
                                    crate::patch::MANUAL_HIDDEN_NAME
                                );
                                xml.contains(&needle)
                            })
                    }
                });
        if !skip_noop_manual_hidden {
            must_save!(
                "manual-hidden",
                crate::patch::write_manual_hidden_intervals(path, &manual_hidden)
            );
        }
    }
    must_save!("filter-range", crate::patch::update_filter_database_ranges(path, wb));
    // 关闭筛选后清掉 workbook.xml 的 _FilterDatabase
    for sheet in &wb.sheets {
        if sheet.filter_dirty && worksheet_filter(sheet).is_none() {
            must_save!(
                "filter-database",
                crate::patch::remove_filter_database(path, &sheet.name)
            );
        }
    }
    let has_new_sheet = fresh_base || wb.sheets.iter().any(|s| s.source_part.is_none());
    must_save!("outline", crate::patch::apply_outline_pr(path, wb));
    must_save!("scenarios", crate::patch::restore_scenarios(path, wb, has_new_sheet));
    must_save!("ignored-errors", crate::patch::apply_ignored_errors(path, wb));
    must_save!("tab-colors", crate::patch::apply_tab_colors(path, wb));
    must_save!("protection", crate::patch::apply_protection(path, wb));
    must_save!("sparkline", crate::sparkline::apply(path, wb));
    if !fresh_base && (!axis_shifts.is_empty() || !sheet_renames.is_empty()) {
        must_save!(
            "x14-ext",
            crate::patch::sync_worksheet_x14_extensions(
                path,
                wb,
                &sheet_renames,
                &axis_shifts,
            )
        );
    }

    must_save!("hyperlinks", crate::hyperlinks::apply_after_save(path, wb, has_new_sheet));
    must_save!("textbox", crate::textbox::apply(path, wb));
    must_save!("picture", crate::pic_write::apply(path, wb));

    must_save!("sheet-states", crate::patch::apply_sheet_states(path, wb));
    must_save!("sheet-views", crate::patch::apply_sheet_views(path, wb));
    must_save!("active-tab", crate::patch::apply_workbook_active_tab(path, wb));
    let need_write_prot = wb.protection_dirty || (fresh_base && wb.protection.is_some());
    let need_write_sharing = wb.file_sharing_dirty || (fresh_base && wb.file_sharing.is_some());
    if need_write_prot || need_write_sharing {
        let mut wb_prot_tmp;
        let wb_ref = if need_write_prot == wb.protection_dirty
            && need_write_sharing == wb.file_sharing_dirty
        {
            wb
        } else {
            wb_prot_tmp = wb.clone();
            wb_prot_tmp.protection_dirty = need_write_prot;
            wb_prot_tmp.file_sharing_dirty = need_write_sharing;
            &wb_prot_tmp
        };
        must_save!(
            "workbook-protection",
            crate::patch::apply_workbook_protection(path, wb_ref)
        );
    }
    // 确保 calcMode / 迭代计算 / 显示精度 / 兼容版本设置始终与内存模型一致
    // （纯增量保存已于 `write_delta_core` 单遍内完成时跳过，避免重复打开暂存 ZIP）
    let need_stage3_calc_props = !(patched
        && delta_summary.handled_workbook_calc_props
        && !wb.names_dirty
        && !wb.protection_dirty
        && !wb.file_sharing_dirty
        && !fail_step_active);
    if need_stage3_calc_props
        && let Some(wb_bytes) = crate::patch::stage_read_part(path, "xl/workbook.xml")
    {
        if let Ok(wb_xml) = patch_xml_text(&wb_bytes, "xl/workbook.xml") {
            let mode_xml = if crate::patch::calc_manual_xml(&wb_xml) == wb.calc_manual {
                std::borrow::Cow::Borrowed(wb_xml.as_ref())
            } else {
                std::borrow::Cow::Owned(crate::patch::set_calc_mode(&wb_xml, wb.calc_manual))
            };
            let mut next_xml = crate::patch::set_calc_iteration(
                &mode_xml,
                wb.calc_iterate,
                wb.calc_max_iterations,
                wb.calc_max_change,
            );
            crate::patch::set_displayed_precision(&mut next_xml, wb.precision_as_displayed)?;
            crate::patch::set_compatibility_version(&mut next_xml, wb.compatibility_version)?;
            if delta_summary.handled_page {
                for (idx, sheet) in wb.sheets.iter().enumerate() {
                    if sheet.page_dirty {
                        next_xml = crate::patch::set_print_names(
                            &next_xml,
                            idx as u32,
                            &sheet.name,
                            &sheet.page,
                        );
                    }
                }
            }
            let updated = if wb.needs_full_calc_on_load()
                && (fresh_base || wb.names_dirty || wb.sheets.iter().any(|s| s.cell_data_needs_save()))
            {
                delta::recalc_on_open(&next_xml, false)?
                    .context("workbook.xml: invalid calculation properties")?
            } else {
                next_xml.into_bytes()
            };
            if updated != wb_xml.as_bytes() {
                crate::patch::append_entry(path, "xl/workbook.xml", &updated)?;
            }
        }
    }
    if fail_step_active && !can_bypass {
        must_save!("rich", Ok(()));
    }
    if !delta_summary.handled_page {
        must_save!("page-setup", crate::patch::apply_page_setup(path, wb));
    }
    // 批注、线程批注与表格同步均已阶段感知并支持内存暂存合并，
    // 不再在批注前额外落盘拷贝整份 30 MiB ZIP。
    // 批注：原生写入 commentsN.xml + vmlDrawingN.vml，删空时清掉旧部件；
    // 已由 xlsx_delta 就地补丁的表不再整份覆写，避免毁掉线程批注与 VML 控件。
    for sheet in &wb.sheets {
        if !delta_summary.handled_note_sheets.contains(&sheet.identity) {
            if sheet.notes_dirty && sheet.notes.is_empty() {
                must_save!(
                    "notes-clear",
                    crate::notes::clear_note_parts(path, &sheet.name, sheet.threads.is_empty())
                );
            } else if (sheet.notes_dirty || sheet.source_part.is_none()) && !sheet.notes.is_empty()
            {
                must_save!(
                    "notes-write",
                    crate::notes::write_sheet_notes(path, &sheet.name, &sheet.notes)
                );
            }
        }
        // Traditional notes and discussion messages have different owners. A legacy
        // note edit or clear must not recreate a live discussion or its authors.
        if sheet.threads_dirty || (sheet.source_part.is_none() && !sheet.threads.is_empty()) {
            must_save!(
                "threaded-comments-write",
                crate::notes::write_sheet_threaded_comments(path, &sheet.name, &sheet.threads)
            );
        }
    }
    // 表格对象：`table::sync_with_tables` 及其底层 `rewrite_zip_skip_where` 已全面阶段感知，
    // 直接并入当前 Stage 3 暂存窗口，避免每张脏表各自整包重写 ZIP。
    for sheet in &wb.sheets {
        if sheet_needs_table_sync(sheet) {
            must_save!(
                "table-sync",
                crate::table::sync_with_tables(path, &sheet.name, &sheet.tables, &formula_names, Some(sheet))
            );
        }
    }
    if !crate::patch::stage_active_for(path) {
        crate::patch::begin_stage_for(path);
    }
    if !table_filters.is_empty() {
        must_save!("table-filters", write_table_filters(path, &table_filters));
    }
    // 将未由单遍直写/增量/重打包处理的审计部件合并进本次收尾 stage 窗口
    // （对骨架新建簿而言此时包仅 ~2 KB，随后的 `fresh::write` 会原样携带，彻底避免二次全包重写）。
    if !handled_audit && (wb.audit.log.is_some() || wb.audit.strip_on_save) {
        crate::audit::stage_package_audit(path, wb)?;
        handled_audit = true;
    }
    // 单元格图片（DISPIMG）并入同一 Stage 3 暂存窗口，避免在收尾落盘后再多写一整遍 350+ MiB ZIP。
    crate::cell_images::write_workbook(path, wb)?;
    if wb.save_compaction.media {
        must_save!(
            "prune-orphan-media",
            crate::fixups::prune_orphan_media_staged(path)
        );
    }
    let stage3_has_pending = !crate::patch::staged_names_at(path).is_empty()
        || !crate::patch::staged_deleted_at(path).is_empty();
    let skip_noop_final_ct = can_bypass
        && !fail_step_active
        && !stage3_has_pending
        && stage2_committed == 0
        && !any_rels_dirty
        && !wb.names_dirty
        && !wb.protection_dirty
        && !wb.file_sharing_dirty
        && !wants_macro
        && target_is_xlsx
        && base_ct_is_xlsx
        && prepared_base.path == original_base;
    if !skip_noop_final_ct {
        must_save!(
            "prune-content-types-final",
            crate::patch::prune_content_types_staged(path)
        );
    }
    if target_is_xlsx
        && (base_has_vba || wb.has_vba || had_vba_blob || fail_step_active)
        && crate::patch::stage_entries(path)
            .iter()
            .any(|n| n == "xl/vbaProject.bin")
    {
        anyhow::bail!("这份工作簿带 VBA 宏，只能另存为 .xlsm（写成 .xlsx 会丢宏）");
    }
    if (wants_macro || target_is_xlsx) && !skip_noop_final_ct {
        must_save!(
            "content-type-main",
            crate::patch::normalise_workbook_ct_staged(path, wants_macro)
        );
    }
    // 最后一步：外链关系按原文恢复，避免 URL 被归一、TargetMode 被丢
    if !external_rels.is_empty() || fail_step_active {
        must_save!(
            "restore-external-rels",
            crate::notes::restore_external_rels(path, &external_rels)
        );
    }
    let stage3_committed = commit_stage_fast_inner(
        path,
        None,
        wb,
        &mut trusted_parts,
        &mut updated_clean_shells,
        (defer_base_copy && has_verified_baseline).then_some(&prepared_base.modified_parts),
    )
    .context("保存收尾补丁落盘失败")?;
    if defer_base_copy && stage3_committed == 0 {
        if !prepared_base.try_move_into(path) {
            std::fs::copy(&restore_base, path)
                .with_context(|| format!("写入失败 {}", path.display()))?;
        }
        if has_verified_baseline {
            trusted_parts.extend(collect_baseline_raw_signatures(
                path,
                &prepared_base.modified_parts,
            ));
        }
    }
    if fresh_base && streamed.iter().any(|&s| s) {
        let fresh_res = fresh::write(path, wb, &streamed, true)?;
        if let Some(st) = fresh_res.styles {
            saved_styles = Some(st);
        }
        trusted_parts.extend(fresh_res.trusted_parts);
        rebuilt_non_canonical_xfs.extend(fresh_res.rebuilt_non_canonical_xfs);
    }
    // 透视表的 numFmtId 引用最终写入的样式表，须在流式工作表落盘后注册。
    // 将所有需要重建的透视表、计算字段与新建图表并入同一个 PATCH_STAGE 窗口，
    // 避免每张透视表/新图表各自整包重写一次 ZIP。
    let existing_pivot_parts: std::collections::HashSet<String> =
        if fresh_base || wb.pivots.is_empty() {
            std::collections::HashSet::new()
        } else {
            crate::fixups::entries_of(path)
                .into_iter()
                .filter(|n| n.starts_with("xl/pivot"))
                .collect()
        };
    let mut models_to_rebuild: Vec<(usize, &crate::pivot_engine::PivotTableModel)> = Vec::new();
    for (idx, model) in wb.pivots.iter().enumerate() {
        // 源工作表已被删除时，保留目标表静态数值而不阻断整个工作簿保存
        let source_exists = wb.sheets.iter().any(|s| {
            model.source_sheet_id == Some(s.identity)
                || s.name.eq_ignore_ascii_case(&model.source_sheet)
        });
        if !source_exists {
            continue;
        }
        let part_missing_or_stripped = model.imported_part.as_deref().is_none_or(|part| {
            let p = part.trim_start_matches('/');
            p.is_empty()
                || prepared_base.removed_pivot_parts.contains(p)
                || !existing_pivot_parts.contains(p)
        });
        let cache_missing_or_stripped = model.imported_cache.as_deref().is_some_and(|part| {
            let p = part.trim_start_matches('/');
            !p.is_empty()
                && (prepared_base.removed_pivot_parts.contains(p)
                    || !existing_pivot_parts.contains(p))
        });
        if model.needs_rebuild(wb) || part_missing_or_stripped || cache_missing_or_stripped {
            models_to_rebuild.push((idx, model));
        }
    }
    let mut pending_new_charts: Vec<(usize, Vec<(usize, &crate::charts::Chart)>)> = Vec::new();
    for (si, sheet) in wb.sheets.iter().enumerate() {
        let new_charts: Vec<_> = sheet
            .charts
            .iter()
            .enumerate()
            .filter(|(_, ch)| {
                !matches!(ch.kind, crate::charts::ChartKind::Unknown)
                    && (ch.part.is_empty()
                        || (!base_zip_parts.contains(&ch.part) && !ch.is_chartex))
            })
            .collect();
        if !new_charts.is_empty() {
            pending_new_charts.push((si, new_charts));
        }
    }
    let mut created_charts = std::collections::HashMap::new();
    let mut committed_pivots: Vec<SavedPivot> = Vec::new();
    if !models_to_rebuild.is_empty() || !pending_new_charts.is_empty() {
        crate::patch::begin_stage_for(path);
        let stage_res: Result<()> = (|| {
            // F10：按同源共享键对需重建的一等公民透视表分组，同组一次构建并共享单一 pivotCache 部件
            let mut grouped: Vec<(
                crate::pivot_parts2::CacheShareKey,
                Vec<(usize, &crate::pivot_engine::PivotTableModel)>,
            )> = Vec::new();
            for (idx, model) in &models_to_rebuild {
                let key = crate::pivot_parts2::cache_share_key(model, wb);
                if let Some((_, group)) = grouped.iter_mut().find(|(k, group)| {
                    *k == key && group.iter().all(|(_, other)| crate::pivot_parts2::can_share_cache(model, other, wb))
                }) {
                    group.push((*idx, *model));
                } else {
                    grouped.push((key, vec![(*idx, *model)]));
                }
            }
            for (_, group) in grouped {
                let attached = crate::pivot_xml::attach_shared_group_for_session_wb(
                    path,
                    wb,
                    &group,
                    wb.pivot_session.token(),
                )
                .context("数据透视表部件写入失败")?;
                for (model_idx, att) in attached {
                    let model = &wb.pivots[model_idx];
                    committed_pivots.push(SavedPivot {
                        id: model.id,
                        table_part: att.table_part,
                        cache_part: att.cache_part,
                        content_sig: crate::pivot_parts2::pivot_content_sig(model, wb),
                    });
                }
            }
            for (si, new_charts) in &pending_new_charts {
                let sheet = &wb.sheets[*si];
                for &(i, chart) in new_charts {
                    let mut committed = (*chart).clone();
                    if committed.series.iter().any(|series| !series.val_ref.is_empty()) {
                        let _ = crate::chart_write::refresh_series_from_refs(
                            wb,
                            &sheet.name,
                            &mut committed,
                        );
                    }
                    let (part, drawing) = crate::chart_write::insert_chart_returning(
                        path,
                        &sheet.name,
                        &committed,
                        wb.date_system,
                    )?;
                    created_charts.insert((sheet.identity, i), (part, drawing));
                }
            }
            Ok(())
        })();
        if let Err(e) = stage_res {
            crate::patch::clear_stage();
            return Err(e);
        }
        crate::patch::commit_stage(path).context("透视表与新图表补丁落盘失败")?;
    }
    let remapped_caches =
        crate::pivot_parse::controls::share(path, wb).context("共享透视缓存更新失败")?;
    if !remapped_caches.is_empty() {
        let mut affected_caches: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        for (table_part, canonical_cache) in &remapped_caches {
            for sp in &mut committed_pivots {
                if sp.table_part == *table_part {
                    sp.cache_part.clone_from(canonical_cache);
                }
            }
            affected_caches.insert(canonical_cache.clone());
        }
        let session_token = wb.pivot_session.token();
        for canonical_cache in affected_caches {
            let member_sigs: Vec<(&str, u64)> = committed_pivots
                .iter()
                .filter(|sp| sp.cache_part == canonical_cache)
                .map(|sp| (sp.table_part.as_str(), sp.content_sig))
                .collect();
            if !member_sigs.is_empty() {
                let group_sig = crate::pivot_parts2::cache_group_sig(&member_sigs);
                let marker = format!("sheetcore:{session_token}:{group_sig:016x}");
                crate::pivot_xml::update_cache_refreshed_by(path, &canonical_cache, &marker)?;
            }
        }
    }
    crate::pivot_parse::controls::prune(
        path,
        wb,
        has_restore_base
            .then_some((original_base.as_path(), &prepared_base.removed_pivot_parts)),
    )
    .context("透视表控件关系更新失败")?;
    let layout_sheets: Vec<(&crate::model::Sheet, Vec<crate::charts::Chart>)> = wb
        .sheets
        .iter()
        .filter(|sh| {
            !sh.charts.is_empty()
                && (fresh_base
                    || sh.charts_dirty
                    || sh.pictures_dirty
                    || created_charts.keys().any(|(id, _)| *id == sh.identity))
        })
        .map(|sh| {
            let on_disk = crate::charts::load_charts(path, &sh.name)?;
            Ok((sh, on_disk))
        })
        .collect::<Result<Vec<_>>>()?;
    if !wb.pivot_calc_fields.is_empty() || !layout_sheets.is_empty() {
        crate::patch::begin_stage_for(path);
        let post_share_res: Result<()> = (|| {
            // C12.4 计算字段：必须在 `controls::share` / `controls::prune` 重定向共享缓存之后写入，
            // 避免次透视表的计算字段被写到已孤立的旧缓存里。
            if !wb.pivot_calc_fields.is_empty() {
                let mut by_sheet: std::collections::BTreeMap<&str, Vec<(&str, &str)>> =
                    std::collections::BTreeMap::new();
                for (si, n, f) in &wb.pivot_calc_fields {
                    let name = wb
                        .sheets
                        .get(*si)
                        .map(|s| s.name.as_str())
                        .unwrap_or_default();
                    by_sheet
                        .entry(name)
                        .or_default()
                        .push((n.as_str(), f.as_str()));
                }
                for (sheet, refs) in by_sheet {
                    crate::pivot_xml::add_calculated_fields_on(path, sheet, &refs)
                        .context("计算字段写入失败")?;
                }
            }
            for (sheet, on_disk) in &layout_sheets {
                let drawings: std::collections::HashSet<_> =
                    on_disk.iter().map(|c| c.drawing.as_str()).collect();
                for drawing in drawings {
                    let original: Vec<_> =
                        on_disk.iter().filter(|ch| ch.drawing == drawing).collect();
                    let wanted: Vec<_> = sheet
                        .charts
                        .iter()
                        .enumerate()
                        .filter_map(|(i, ch)| {
                            let (part, owner) =
                                if let Some((part, owner)) = created_charts.get(&(sheet.identity, i))
                                {
                                    (part.as_str(), owner.as_str())
                                } else if !fresh_base
                                    && !ch.part.is_empty()
                                    && base_zip_parts.contains(&ch.part)
                                {
                                    (ch.part.as_str(), ch.drawing.as_str())
                                } else {
                                    return None;
                                };
                            (owner == drawing).then_some(
                                crate::chart_write::ChartLayoutWanted {
                                    part,
                                    anchor: ch.anchor,
                                    placement: ch.placement,
                                    lock_aspect: ch.lock_aspect,
                                    rotation: ch.rotation,
                                    picture_depth: ch.picture_depth,
                                },
                            )
                        })
                        .collect();
                    must_save!(
                        "chart-anchor",
                        crate::chart_write::write_chart_layout(path, drawing, &original, &wanted)
                    );
                }
            }
            Ok(())
        })();
        if let Err(e) = post_share_res {
            crate::patch::clear_stage();
            return Err(e);
        }
        crate::patch::commit_stage(path).context("计算字段与图表布局补丁落盘失败")?;
    }
    crate::excel_multiselect::sync(path, wb)?;
    if !handled_audit {
        crate::audit::sync_package_audit(path, wb)?;
    }
    let any_pivot_rebuilt = !committed_pivots.is_empty();
    if any_pivot_rebuilt {
        rebuilt_non_canonical_xfs.clear();
    }
    Ok(CellWrite {
        styles: saved_styles,
        used_delta: patched,
        cell_xfs_preserved: (can_bypass || rebuild_xfs_preserved) && !any_pivot_rebuilt,
        created_charts,
        committed_pivots,
        committed_removed_pivots: wb.pivots_removed_parts.clone(),
        trusted_parts,
        style_xf_updates: if patched {
            delta_summary.style_xf_updates
        } else {
            std::collections::HashMap::new()
        },
        rebuilt_non_canonical_xfs,
        updated_clean_shells,
    })
}

fn collect_baseline_raw_signatures(
    zip_path: &Path,
    excluded: &std::collections::HashSet<String>,
) -> std::collections::HashMap<String, (u32, u64)> {
    let mut trusted = std::collections::HashMap::new();
    let Ok(file) = std::fs::File::open(zip_path) else {
        return trusted;
    };
    let Ok(mut zip) = zip::ZipArchive::new(std::io::BufReader::with_capacity(64 * 1024, file))
    else {
        return trusted;
    };
    for i in 0..zip.len() {
        let Some(name) = zip.name_for_index(i).and_then(|r| r.ok()).map(|n| n.into_owned()) else {
            continue;
        };
        if matches!(
            name.as_str(),
            "[Content_Types].xml" | "_rels/.rels" | "xl/workbook.xml" | "xl/_rels/workbook.xml.rels"
        ) || excluded.contains(&name)
        {
            continue;
        }
        if let Ok(raw) = zip.by_index_raw(i)
            && (raw.size() == 0 || raw.compressed_size() > 0)
        {
            trusted.insert(name, (raw.crc32(), raw.size()));
        }
    }
    trusted
}

/// Commit staged parts in one ZIP pass:
/// - Worksheet XML parts use parallel level-2 deflate + speculative XML verification (`trusted_parts` + `updated_clean_shells`).
/// - Pre-compressed media parts (`.png`/`.jpg`/etc.) use `CompressionMethod::Stored` + CRC32 recorded in `trusted_parts`.
/// - Other staged writes use level-2 deflate and drop any stale `trusted_parts` entry so `verify_saved_zip_reader` verifies them.
/// - Untouched raw-copied entries preserve existing trust (and record baseline trust when reading directly from a verified baseline).
fn commit_stage_fast(
    path: &Path,
    raw_source: Option<&Path>,
    wb: &Workbook,
    trusted_parts: &mut std::collections::HashMap<String, (u32, u64)>,
    updated_clean_shells: &mut std::collections::HashMap<u64, ((u32, u64), std::sync::Arc<str>)>,
) -> Result<usize> {
    commit_stage_fast_inner(path, raw_source, wb, trusted_parts, updated_clean_shells, None)
}

fn commit_stage_fast_inner(
    path: &Path,
    raw_source: Option<&Path>,
    wb: &Workbook,
    trusted_parts: &mut std::collections::HashMap<String, (u32, u64)>,
    updated_clean_shells: &mut std::collections::HashMap<u64, ((u32, u64), std::sync::Arc<str>)>,
    trust_baseline_excluding: Option<&std::collections::HashSet<String>>,
) -> Result<usize> {
    use std::collections::{HashMap, hash_map::Entry};
    use std::io::{BufReader, BufWriter, Write};

    enum Part {
        Write(crate::patch::StagedBody),
        Remove,
        Copy(usize),
    }

    let taken = crate::patch::take_stage_for_commit(path, raw_source.is_some());
    let mut pending: HashMap<String, Part> =
        HashMap::with_capacity(taken.writes.len() + taken.deletes.len() + taken.raw_copies.len());
    for (name, body) in taken.writes {
        pending.insert(name, Part::Write(body));
    }
    for name in taken.deletes {
        pending.insert(name, Part::Remove);
    }
    let mut source_zip = None;
    if let Some(src) = raw_source
        && !taken.raw_copies.is_empty()
    {
        let zip = zip::ZipArchive::new(BufReader::with_capacity(64 * 1024, std::fs::File::open(src)?))?;
        for (from, to) in taken.raw_copies.into_iter().rev() {
            if let Entry::Vacant(dest) = pending.entry(to) {
                let index = zip
                    .index_for_name(&from)
                    .with_context(|| format!("源包里没有 {from}"))?;
                dest.insert(Part::Copy(index));
            }
        }
        source_zip = Some(zip);
    }
    let count = pending.len();
    if count == 0 {
        return Ok(0);
    }

    let input_path = taken.read_base.as_deref().unwrap_or(path);
    let mut zip = zip::ZipArchive::new(BufReader::with_capacity(
        64 * 1024,
        std::fs::File::open(input_path)?,
    ))?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let (file, temp) = tempfile::NamedTempFile::new_in(parent)?.into_parts();
    let mut out = zip::ZipWriter::new(BufWriter::with_capacity(256 * 1024, file));

    let write_part = |out: &mut zip::ZipWriter<BufWriter<std::fs::File>>,
                      source_zip: &mut Option<zip::ZipArchive<BufReader<std::fs::File>>>,
                      name: String,
                      part: Part,
                      trusted_parts: &mut std::collections::HashMap<String, (u32, u64)>,
                      updated_clean_shells: &mut std::collections::HashMap<
        u64,
        ((u32, u64), std::sync::Arc<str>),
    >|
     -> Result<()> {
        match part {
            Part::Remove => {
                trusted_parts.remove(&name);
            }
            Part::Copy(index) => {
                let src = source_zip.as_mut().context("缺少原样搬运的基准包")?;
                let raw = src.by_index_raw(index)?;
                if !wb.load_incomplete && (raw.size() == 0 || raw.compressed_size() > 0) {
                    trusted_parts.insert(name.clone(), (raw.crc32(), raw.size()));
                } else {
                    trusted_parts.remove(&name);
                }
                out.raw_copy_file_rename(raw, name)?;
            }
            Part::Write(crate::patch::StagedBody::Records(records)) => {
                out.start_file(&name, crate::patch::zip_options_for_part(&name, Some(2)))?;
                records.write(out)?;
                trusted_parts.remove(&name);
            }
            Part::Write(crate::patch::StagedBody::Bytes(body)) => {
                if name.starts_with("xl/worksheets/") && name.ends_with(".xml") {
                    let sig_opt = fresh::write_parallel_deflate_slice(
                        out,
                        &name,
                        2,
                        Some("worksheet"),
                        &body,
                    )?;
                    if let Some(sh) = wb
                        .sheets
                        .iter()
                        .find(|s| s.source_part.as_deref() == Some(name.as_str()))
                    {
                        if let (Some(sig), Some(shell)) =
                            (sig_opt, delta::extract_clean_shell_from_bytes(&body))
                        {
                            updated_clean_shells.insert(sh.identity, (sig, shell));
                        } else {
                            updated_clean_shells.remove(&sh.identity);
                        }
                    }
                    if let Some(sig) = sig_opt
                        && !wb.load_incomplete
                    {
                        trusted_parts.insert(name, sig);
                    } else {
                        trusted_parts.remove(&name);
                    }
                } else if crate::patch::is_precompressed_part(&name) {
                    let opts = crate::patch::zip_options_for_part(&name, Some(2));
                    let mut crc = flate2::Crc::new();
                    crc.update(&body);
                    let sig = (crc.sum(), body.len() as u64);
                    out.start_file(&name, opts)?;
                    out.write_all(&body)?;
                    if !wb.load_incomplete {
                        trusted_parts.insert(name, sig);
                    } else {
                        trusted_parts.remove(&name);
                    }
                } else {
                    let opts = crate::patch::zip_options_for_part(&name, Some(2));
                    out.start_file(&name, opts)?;
                    out.write_all(&body)?;
                    trusted_parts.remove(&name);
                }
            }
        }
        Ok(())
    };

    for i in 0..zip.len() {
        let name = zip.name_for_index(i).context("缺少 ZIP 条目名")??.into_owned();
        if let Some(part) = pending.remove(&name) {
            write_part(
                &mut out,
                &mut source_zip,
                name,
                part,
                trusted_parts,
                updated_clean_shells,
            )?;
        } else {
            let raw = zip.by_index_raw(i)?;
            if let Some(excluded) = trust_baseline_excluding
                && !wb.load_incomplete
                && !excluded.contains(&name)
                && (raw.size() == 0 || raw.compressed_size() > 0)
            {
                trusted_parts
                    .entry(name)
                    .or_insert((raw.crc32(), raw.size()));
            }
            out.raw_copy_file(raw)?;
        }
    }
    let mut extra_keys: Vec<String> = pending.keys().cloned().collect();
    extra_keys.sort_unstable();
    for name in extra_keys {
        if let Some(part) = pending.remove(&name) {
            write_part(
                &mut out,
                &mut source_zip,
                name,
                part,
                trusted_parts,
                updated_clean_shells,
            )?;
        }
    }
    out.finish()?.flush()?;
    drop(zip);
    drop(source_zip);
    #[cfg(unix)]
    if path.exists() {
        std::fs::set_permissions(&temp, std::fs::metadata(path)?.permissions())?;
    }
    crate::patch::persist_staged(temp, path)?;
    Ok(count)
}

/// A legacy table filter can occupy the worksheet slot. Only an exact
/// ListObject range belongs in a table part.
fn worksheet_filter(sheet: &Sheet) -> Option<&crate::sort_filter::Filter> {
    sheet.filter.as_ref().filter(|f| {
        !sheet.tables.iter().any(|t| t.filter_range() == Some(f.range))
    })
}

fn filter_xml_for_sheet(sheet: &Sheet) -> String {
    worksheet_filter(sheet).map(crate::patch::auto_filter_xml).unwrap_or_default()
}

// Table names need not be unique in imported or copied sheets. A ListObject
// occupies a unique rectangle within its owner, including any totals row.
type TableFilters = std::collections::HashMap<
    String, std::collections::HashMap<(u32, u32, u32, u32), String>,
>;

/// Update only the filter node, preserving the table's other OOXML metadata.
/// Table parts can be regenerated by table sync, so patch them after that step.
fn write_table_filters(path: &Path, filters: &TableFilters) -> Result<()> {
    let targets = crate::patch::sheet_targets(path)?;
    let mut by_part = std::collections::HashMap::new();
    for (sheet, by_range) in filters {
        let Some(part) = targets.get(sheet) else { continue };
        let rels = crate::hyperlinks::rels_part(part);
        let Some(bytes) = crate::patch::stage_read_part(path, &rels) else { continue };
        let xml = patch_xml_text(&bytes, &rels)?;
        for target in crate::table::related_parts(&rels, &xml)? {
            by_part.insert(target, by_range);
        }
    }
    crate::patch::rewrite_zip_borrowed(
        path,
        |part| by_part.contains_key(part),
        |part, bytes| {
            let xml = patch_xml_text(bytes, part)?;
            let doc = roxmltree::Document::parse(&xml)?;
            let table = doc.root_element();
            let Some(filter) = table.attribute("ref").and_then(crate::table::parse_a1)
                .and_then(|range| by_part[part].get(&range)) else {
                return Ok(None);
            };
            let range = if let Some(old) = table.children().find(|n| n.has_tag_name("autoFilter")) {
                old.range()
            } else if filter.is_empty() {
                return Ok(None);
            } else if let Some(first) = table.children().find(|n| n.is_element()) {
                let pos = first.range().start;
                pos..pos
            } else {
                return Ok(None);
            };
            // Imported tables can use a namespace prefix instead of a default namespace.
            let filter = filter.replacen("<autoFilter ", r#"<autoFilter xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" "#, 1);
            if xml[range.clone()] == filter {
                return Ok(None);
            }
            let mut updated = xml.into_owned();
            updated.replace_range(range, &filter);
            Ok(Some(updated.into_bytes()))
        },
    )
}

/// 把条件格式写进 xlsx（重写 sheet XML 与 styles.xml 的 dxfs）
#[allow(clippy::too_many_arguments)]
fn apply_cf_patch(
    path: &Path,
    wb: &Workbook,
    do_cf: bool,
    do_dv: bool,
    do_freeze: bool,
    do_filter: bool,
    do_page: bool,
    force_all_sheets: bool,
    handled_filter_sheets: &std::collections::HashSet<u64>,
    handled_freeze_sheets: &std::collections::HashSet<u64>,
    handled_cf_sheets: &std::collections::HashSet<u64>,
    handled_dv_sheets: &std::collections::HashSet<u64>,
    table_filters: &mut TableFilters,
) -> Result<()> {
    let targets = crate::patch::sheet_targets(path)?;
    // 数组公式：给锚点补 t="array" ref
    let arrays_by_sheet: std::collections::HashMap<String, Vec<crate::arr::ArrayFml>> = wb
        .sheets
        .iter()
        .filter(|s| !s.arrays.is_empty())
        .map(|s| {
            (
                s.name.clone(),
                s.arrays
                    .iter()
                    .filter(|(a,_)| s.get(a.row,a.col).is_some_and(|c| c.formula.is_some()))
                    .map(|(a, r)| crate::arr::ArrayFml {
                        range: *r,
                        anchor: (a.row, a.col),
                    })
                    .collect(),
            )
        })
        .collect();
    // 先把每张表要写的块算出来
    let mut per_sheet: std::collections::HashMap<
        String,
        (
            Option<String>,
            Option<String>,
            Option<(u32, u32)>,
            bool,
            String,
            Option<(&crate::layout::HiddenIndices, &crate::layout::HiddenIndices)>,
            bool,
            crate::page::PageSetup,
            bool,
            Vec<crate::arr::ArrayFml>,
        ),
    > = std::collections::HashMap::new();
    // The saved DXF indices are shared by CF, table/worksheet filters and
    // extensions. Never compact the original list, even when two entries
    // look identical to our model. A validation-only edit needs no DXFs.
    let needs_dxfs = do_cf || wb.sheets.iter().any(|s| {
        (do_filter || table_filters.contains_key(&s.name))
            && s.filters().any(|f| f.has_any_color_filter())
    });
    let mut dxfs = if needs_dxfs && !force_all_sheets
        && let Some(bytes) = crate::patch::stage_read_part(path, "xl/styles.xml")
    {
        let xml = patch_xml_text(&bytes, "xl/styles.xml")?;
        crate::cf::parse_dxfs_with_theme(&xml, &crate::style_theme::load(path, &[]))
    } else {
        Vec::new()
    };
    let saved_dxfs = dxfs.len();
    // 合并所有工作表的 dxfs 并按表建立 dxfId 重映射，防止跨表各自添加 dxf 后越界或串色
    let mut sheet_dxf_maps: Vec<Vec<usize>> = Vec::with_capacity(wb.sheets.len());
    for sheet in wb.sheets.iter() {
        if !do_cf {
            sheet_dxf_maps.push(Vec::new());
            continue;
        }
        let mut map = Vec::with_capacity(sheet.cf.dxfs.len());
        for (i, d) in sheet.cf.dxfs.iter().enumerate() {
            if dxfs.get(i) == Some(d) {
                map.push(i);
            } else if let Some(pos) = dxfs.iter().position(|x| x == d) {
                map.push(pos);
            } else {
                let pos = dxfs.len();
                dxfs.push(d.clone());
                map.push(pos);
            }
        }
        sheet_dxf_maps.push(map);
    }
    for sheet in &wb.sheets {
        for table in &sheet.tables {
            if let Some(filter) = table.filter_range().and_then(|range| sheet.filter_for_range(range))
                && filter.has_any_color_filter()
                && let Some(xml) = table_filters.get_mut(&sheet.name).and_then(|m| m.get_mut(&table.range))
            {
                *xml = crate::patch::auto_filter_xml_with_dxfs(filter, &mut dxfs);
            }
        }
    }
    let formula_names = crate::collect_formula_names(wb);
    for (si, sheet) in wb.sheets.iter().enumerate() {
        if let Some(t) = targets.get(&sheet.name) {
            let map = &sheet_dxf_maps[si];
            let identity = map.iter().enumerate().all(|(i, &m)| i == m);
            let write_cf = do_cf
                && !handled_cf_sheets.contains(&sheet.identity)
                && (sheet.cf_dirty
                    || crate::sheet_cf_needs_table_rewrite(sheet, &formula_names)
                    || force_all_sheets
                    || sheet.source_part.is_none()
                    || (!identity && !sheet.cf.blocks.is_empty()));
            let cf = if write_cf {
                Some(if identity {
                    crate::patch::cf_blocks_xml_with_tables(&sheet.cf.blocks, &formula_names)
                } else {
                    let mut remapped = sheet.cf.blocks.clone();
                    for blk in &mut remapped {
                        for rule in &mut blk.rules {
                            rule.kind.remap_dxf(map);
                        }
                    }
                    crate::patch::cf_blocks_xml_with_tables(&remapped, &formula_names)
                })
            } else {
                None
            };
            let write_dv = do_dv
                && !handled_dv_sheets.contains(&sheet.identity)
                && (sheet.dv_dirty
                    || crate::sheet_dv_needs_table_rewrite(sheet, &formula_names)
                    || ((force_all_sheets || sheet.source_part.is_none()) && !sheet.dv.is_empty()));
            let dv = if write_dv {
                Some(crate::patch::dv_xml_with_tables(&sheet.dv, &formula_names))
            } else {
                None
            };
            let filter = worksheet_filter(sheet);
            let has_color_filter = filter.is_some_and(|f| f.has_any_color_filter());
            let filter_needed = !handled_filter_sheets.contains(&sheet.identity)
                && (sheet.filter_dirty || (do_filter && has_color_filter));
            let af = if do_filter && filter_needed {
                filter.map(|f| crate::patch::auto_filter_xml_with_dxfs(f, &mut dxfs))
                    .unwrap_or_default()
            } else {
                String::new()
            };
            let freeze_needed = do_freeze
                && sheet.freeze_dirty
                && !handled_freeze_sheets.contains(&sheet.identity);
            if cf.is_some()
                || dv.is_some()
                || freeze_needed
                || filter_needed
                || sheet.page_dirty
                || arrays_by_sheet.contains_key(&sheet.name)
            {
                per_sheet.insert(
                    t.clone(),
                    (
                        cf,
                        dv,
                        sheet.freeze,
                        freeze_needed,
                        af,
                        // 屏蔽行两种来源必须合并：筛选条件命中的 hidden_rows 和用户手动隐藏的
                        // hidden_rows_user。直接借用压缩区间，不在 !filter_needed 时构造百万行 HashSet。
                        filter_needed.then_some((&sheet.hidden_rows, &sheet.hidden_rows_user)),
                        filter_needed,
                        sheet.page.clone(),
                        sheet.page_dirty,
                        arrays_by_sheet.get(&sheet.name).cloned().unwrap_or_default(),
                    ),
                );
            }
        }
    }
    let has_dxfs = dxfs.len() > saved_dxfs;
    let create_styles = has_dxfs && !crate::patch::stage_has_part(path, "xl/styles.xml");
    if create_styles {
        // Only a real new DXF requires a new part. Do not synthesize one for a data-only
        // edit, a validation rule, or a conditional rule without a style.
        let mut additions = Vec::new();
        for name in [dynamic::RELS, dynamic::TYPES] {
            let text = crate::package_rels::require(path, name)?;
            if let Some(next) = fresh::declare_styles(&text, name)? {
                additions.push((name.to_owned(), next.into_bytes()));
            }
        }
        let next = crate::patch::replace_dxfs(fresh::minimal_styles_xml(), &dxfs);
        additions.push(("xl/styles.xml".to_owned(), next.into_bytes()));
        crate::fixups::write_parts(path, &additions)?;
    }
    crate::patch::rewrite_zip_borrowed(
        path,
        |name| {
            per_sheet.contains_key(name)
                || name == "xl/workbook.xml"
                || (has_dxfs && !create_styles && name == "xl/styles.xml")
        },
        |name, buf| {
            if let Some((blocks, dv, freeze, freeze_dirty, af, hidden, f_dirty, page, page_dirty, arrs)) =
                per_sheet.get(name)
            {
                let touches_rows = (do_filter && *f_dirty) || !arrs.is_empty();
                return crate::patch::transform_worksheet(name,buf,!touches_rows,|xml| {
                    let mut x = xml.to_owned();
                    if let Some(cf_xml) = blocks {
                        x = crate::patch::try_insert_cf(&x, cf_xml)?;
                    }
                    if let Some(dv_xml) = dv {
                        x = crate::patch::try_insert_dv(&x, dv_xml)?;
                    }
                    if do_freeze && *freeze_dirty {
                        x = crate::patch::try_set_freeze_xml(&x, *freeze)?;
                    }
                    if do_filter && *f_dirty {
                        x = crate::patch::insert_auto_filter(&x, af);
                        if let Some((h_filter, h_user)) = hidden {
                            x = crate::patch::set_hidden_rows_indices(&x, h_filter, h_user);
                        }
                    }
                    if do_page && *page_dirty {
                        x = crate::patch::try_set_page_setup(&x, page)?;
                    }
                    if !arrs.is_empty() {
                        x = crate::arr::apply_xml(&x, arrs);
                    }
                    Ok(x)
                });
            }
            if name == "xl/workbook.xml" {
                {
                    let xml = patch_xml_text(buf,name)?;
                    let mut x = if crate::patch::calc_manual_xml(&xml) == wb.calc_manual { xml.to_string() }
                        else { crate::patch::set_calc_mode(&xml, wb.calc_manual) };
                    x = crate::patch::set_calc_iteration(
                        &x,
                        wb.calc_iterate,
                        wb.calc_max_iterations,
                        wb.calc_max_change,
                    );
                    crate::patch::set_displayed_precision(&mut x, wb.precision_as_displayed)?;
                    if do_page {
                        for (idx, sheet) in wb.sheets.iter().enumerate() {
                            if sheet.page_dirty {
                                x = crate::patch::set_print_names(&x, idx as u32, &sheet.name, &sheet.page);
                            }
                        }
                    }
                    return Ok((x != xml).then(|| x.into_bytes()));
                }
            }
            if name == "xl/styles.xml" {
                // 没有 dxfs 就别碰 styles.xml：改写反而会写坏（Excel 直接判损坏）
                if dxfs.is_empty() {
                    return Ok(None);
                }
                let xml = patch_xml_text(buf,name)?;
                let edited = if saved_dxfs == 0 {
                    crate::patch::replace_dxfs(&xml, &dxfs)
                } else {
                    crate::patch::append_dxfs(&xml, saved_dxfs, &dxfs[saved_dxfs..])?
                };
                return Ok((edited != xml).then(|| edited.into_bytes()));
            }
            Ok(None)
        },
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Cell, CellRef, Sheet, Value, Workbook};

    #[test]
    fn verify_worksheet_structure_with_a_valid_zip_checksum() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad-sheet.xlsx");
        save(&path,&Workbook::new_blank()).unwrap();
        let part = crate::patch::sheet_targets(&path).unwrap()["Sheet1"].clone();
        crate::fixups::write_parts(&path,&[("xl/worksheets/vendor/settings.xml".into(),b"<settings/>".to_vec())]).unwrap();
        verify_saved_package(&path).unwrap();
        for xml in ["<worksheet><row></worksheet>","<worksheet/><another/>","<other/>",
            "<worksheet><row r=1/></worksheet>","<worksheet duplicate='1' duplicate='2'/>"] {
            crate::fixups::write_parts(&path,&[(part.clone(),xml.as_bytes().to_vec())]).unwrap();
            assert!(format!("{:#}",verify_saved_package(&path).unwrap_err()).contains(&part));
        }
    }

    #[test]
    fn custom_border_patterns_and_diagonal_directions_survive_save_and_reopen() {
        use crate::style::{Border, CellStyle};
        let mut book = Workbook::new_blank();
        for kind in 1u8..=13 {
            let color = [40, 60, 90];
            let side = Border { style: kind, color };
            for row in 0..2 {
                let sid = book.styles.intern(CellStyle {
                    border: [side; 4],
                    diagonal: (row == 1).then(|| crate::style_ext::DiagBorder {
                        up: true, down: true, color, color_theme: None,
                        style: Border::ooxml_name(kind).to_owned(),
                    }),
                    ..CellStyle::default_dark()
                });
                book.sheets[0].set_style(row, u32::from(kind), sid);
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("borders.xlsx");
        save_atomic(&path, &book).unwrap();
        let saved = load(&path).unwrap();
        for kind in 1u8..=13 {
            for row in 0..2 {
                let col = u32::from(kind);
                let actual = saved.styles.get(saved.sheets[0].style_of(row, col));
                let expected = book.styles.get(book.sheets[0].style_of(row, col));
                assert_eq!(actual.border, expected.border, "row {row}, style {kind}");
                assert_eq!(actual.diagonal, expected.diagonal, "row {row}, style {kind}");
            }
        }
    }

    #[test]
    fn autosave_serializes_sheet_work_and_restores_budget() {
        let manual = save_parallelism(2);
        let expected_autosave = autosave_parallelism_for_cores(manual);
        assert_eq!(autosave_parallelism_for_cores(1), 1);
        assert_eq!(autosave_parallelism_for_cores(2), 1);
        assert_eq!(autosave_parallelism_for_cores(3), 1);
        assert_eq!(autosave_parallelism_for_cores(4), 2);
        assert_eq!(autosave_parallelism_for_cores(8), 2);
        assert_eq!(autosave_parallelism_for_cores(32), 2);
        assert!(!AUTOSAVE.get());
        with_autosave_budget(|| {
            assert_eq!(save_parallelism(2), expected_autosave);
            assert!(save_parallelism(2) <= 2);
            with_autosave_budget(|| assert!(AUTOSAVE.get()));
            assert!(AUTOSAVE.get());
            std::thread::spawn(|| assert!(!AUTOSAVE.get())).join().unwrap();

            // Unsupported streaming must discard only the tentative entry.
            let mut out = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
            for (part, accepted) in [("sheet.xml", true), ("declined.xml", false)] {
                let result = fresh::write_parallel_deflate_entry(
                    &mut out, part, 2, Some("worksheet"), |w| {
                        w.write_all(b"<worksheet/>")?;
                        Ok(accepted)
                    },
                ).unwrap();
                assert_eq!(result.flatten().is_some(), accepted);
            }
            let archive = zip::ZipArchive::new(out.finish().unwrap()).unwrap();
            assert_eq!(archive.len(), 1);
            assert!(archive.index_for_name("sheet.xml").is_some());
        });
        assert!(!AUTOSAVE.get());
        assert_eq!(save_parallelism(2), manual);
    }

    #[test]
    fn autosave_bounded_parallelism_uses_low_priority_helpers_and_restores_on_unwind() {
        #[cfg(windows)]
        let current_prio = || unsafe {
            windows_sys::Win32::System::Threading::GetThreadPriority(
                windows_sys::Win32::System::Threading::GetCurrentThread(),
            )
        };
        #[cfg(windows)]
        let prio_before = current_prio();
        let manual = save_parallelism(2);
        assert!(!AUTOSAVE.get());

        // 1. Panic unwind inside `with_autosave_budget` must restore both TLS and OS thread priority.
        #[cfg(windows)]
        let mut inside_prio = None;
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            with_autosave_budget(|| {
                assert!(AUTOSAVE.get());
                #[cfg(windows)]
                {
                    inside_prio = Some(current_prio());
                }
                panic!("simulated autosave unwind");
            });
        }));
        assert!(unwound.is_err());
        assert!(!AUTOSAVE.get(), "AUTOSAVE TLS must restore on unwind");
        assert_eq!(save_parallelism(2), manual);
        #[cfg(windows)]
        {
            use windows_sys::Win32::System::Threading::{
                THREAD_PRIORITY_BELOW_NORMAL, THREAD_PRIORITY_NORMAL,
            };
            if prio_before == THREAD_PRIORITY_NORMAL {
                assert_eq!(
                    inside_prio,
                    Some(THREAD_PRIORITY_BELOW_NORMAL),
                    "normal-priority autosave caller must drop to BELOW_NORMAL"
                );
            }
            assert_eq!(
                current_prio(),
                prio_before,
                "OS thread priority must restore after unwind"
            );
        }

        // 2. Bounded pool workers (<= 2) during autosave all run at BELOW_NORMAL priority.
        with_autosave_budget(|| {
            let cap = save_parallelism(2);
            assert!((1..=2).contains(&cap));
            let tids = std::sync::Mutex::new(std::collections::HashSet::new());
            let prios = std::sync::Mutex::new(Vec::<i32>::new());
            let work = std::sync::atomic::AtomicUsize::new(0);
            crate::formula::pool::run_parallel(cap, |_| {
                with_autosave_flag(true, || {
                    assert!(AUTOSAVE.get());
                    tids.lock().unwrap().insert(std::thread::current().id());
                    #[cfg(windows)]
                    prios.lock().unwrap().push(current_prio());
                    // Give helper threads a tiny window to join and claim work items.
                    while work.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 64 {
                        std::thread::yield_now();
                    }
                });
            });
            let seen = tids.into_inner().unwrap();
            assert!(!seen.is_empty() && seen.len() <= 2, "autosave must use <= 2 threads, got {}", seen.len());
            #[cfg(windows)]
            {
                use windows_sys::Win32::System::Threading::THREAD_PRIORITY_BELOW_NORMAL;
                for p in prios.into_inner().unwrap() {
                    assert!(
                        p <= THREAD_PRIORITY_BELOW_NORMAL,
                        "autosave worker priority must be <= BELOW_NORMAL, got {p}"
                    );
                }
            }

            // Exercise bounded 2-thread streaming parallel deflate during autosave on a >= 2 MiB XML part.
            let mut payload = String::from("<worksheet>");
            for i in 0..45_000u32 {
                use std::fmt::Write as _;
                let _ = write!(payload, "<row r=\"{}\"><c r=\"A{}\"><v>{i}</v></c></row>", i + 1, i + 1);
            }
            payload.push_str("</worksheet>");
            assert!(payload.len() >= 2 * 1024 * 1024);
            let mut zip_buf = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
            let sig = fresh::write_parallel_deflate_entry_hinted(
                &mut zip_buf,
                "xl/worksheets/sheet1.xml",
                2,
                Some("worksheet"),
                Some(payload.len() as u64),
                None,
                |w| {
                    w.write_all(payload.as_bytes())?;
                    Ok(true)
                },
            )
            .unwrap()
            .flatten()
            .expect("autosave parallel deflate must produce valid XML signature");
            assert_eq!(sig.1, payload.len() as u64);
            let mut archive = zip::ZipArchive::new(zip_buf.finish().unwrap()).unwrap();
            let mut roundtrip = String::new();
            std::io::Read::read_to_string(
                &mut archive.by_name("xl/worksheets/sheet1.xml").unwrap(),
                &mut roundtrip,
            )
            .unwrap();
            assert_eq!(roundtrip, payload);
        });
        assert!(!AUTOSAVE.get());

        // 3. End-to-end multi-sheet large autosave (fresh + 2-sheet delta) exercises bounded
        //    parallel writes and preserves exact values on reload.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bounded-parallel-autosave.xlsx");
        let mut wb = Workbook::new_blank();
        wb.sheets.push(Sheet::new("Sheet2"));
        for sheet in &mut wb.sheets {
            for r in 0..33_000u32 {
                sheet.set(r, 0, Cell { value: Value::Number(r as f64), formula: None });
                sheet.set(r, 1, Cell { value: Value::text(format!("R{r}")), formula: None });
            }
        }
        let target0 = SaveTarget::new_file(&path).unwrap();
        let (r0, mut wb) = save_autosave_snapshot_to_target(&target0, wb).unwrap();
        r0.adopt_document(&mut wb, &path, true);
        wb.sheets[0].set(10, 0, Cell { value: Value::Number(-111.0), formula: None });
        wb.sheets[1].set(20, 0, Cell { value: Value::Number(-222.0), formula: None });
        let target1 = SaveTarget::for_workbook(&wb, &path).unwrap();
        let (r1, mut wb) = save_autosave_snapshot_to_target(&target1, wb).unwrap();
        assert!(r1.used_cell_delta, "multi-sheet large autosave must use delta path");
        r1.adopt_document(&mut wb, &path, true);
        assert!(!AUTOSAVE.get());
        let reopened = load(&path).unwrap();
        assert_eq!(reopened.sheets[0].value(10, 0), Value::Number(-111.0));
        assert_eq!(reopened.sheets[1].value(20, 0), Value::Number(-222.0));
        assert_eq!(reopened.sheets[0].value(32_999, 1), Value::text("R32999"));
        assert_eq!(reopened.sheets[1].value(32_999, 1), Value::text("R32999"));
    }

    #[test]
    fn sweep_stale_saving_files_throttles_consecutive_clean_saves_and_runs_on_force_or_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("throttled.xlsx");
        let my_pid = std::process::id();
        let plant_stale = |seq: u64| {
            let p = dir.path().join(format!(".~throttled.xlsx.saving-{my_pid}-{seq}"));
            let f = std::fs::File::create(&p).unwrap();
            let old_time = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
            f.set_modified(old_time).unwrap();
            p
        };

        // 1. First save to directory sweeps pre-existing stale `.saving-*` files.
        let stale1 = plant_stale(900_001);
        assert!(stale1.exists());
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(1.0), formula: None });
        let r1 = save_atomic_with_receipt(&path, &wb).unwrap();
        r1.adopt_document(&mut wb, &path, true);
        assert!(!stale1.exists(), "first save to dir must sweep stale saving files");
        let stale_target_from_s1 = SaveTarget::capture(&path).unwrap();

        // 2. Immediate consecutive clean save skips redundant `read_dir` within 300s throttle window,
        //    while still cleaning up its own active `.saving-*` temp file deterministically.
        let stale2 = plant_stale(900_002);
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(2.0), formula: None });
        let r2 = save_atomic_with_receipt(&path, &wb).unwrap();
        r2.adopt_document(&mut wb, &path, true);
        assert!(
            stale2.exists(),
            "consecutive clean save within throttle interval must skip redundant read_dir"
        );
        assert!(
            !sweep_stale_saving_files_throttled(dir.path(), "throttled.xlsx", None, false),
            "unforced throttled sweep within window must return false"
        );
        let saving_files: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(".~throttled.xlsx.saving-"))
            .collect();
        assert_eq!(
            saving_files.len(),
            1,
            "save's own temp file must still be removed deterministically"
        );

        // 3. A failed save attempt (conflict error during replace) forces an immediate sweep.
        let mut stale_writer = Workbook::new_blank();
        stale_writer.sheets[0].set(0, 0, Cell { value: Value::Number(99.0), formula: None });
        assert!(
            save_snapshot_to_target(&stale_target_from_s1, stale_writer).is_err(),
            "conflicting save must fail"
        );
        assert!(
            !stale2.exists(),
            "save error/retry must force immediate stale-file sweep"
        );

        // 4. Explicit forced sweep cleans up immediately even inside the throttle window.
        let stale3 = plant_stale(900_003);
        assert!(sweep_stale_saving_files_throttled(
            dir.path(),
            "throttled.xlsx",
            None,
            true
        ));
        assert!(!stale3.exists(), "forced sweep must remove stale file immediately");
    }

    #[test]
    fn autosave_multisheet_roundtrip_preserves_target_guard() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("autosave.xlsx");
        let number = |v| Cell { value: Value::Number(v), formula: None };
        let mut wb = Workbook::new_blank();
        wb.sheets.push(Sheet::new("Summary"));
        for sheet in &mut wb.sheets {
            for row in 0..32_768 {
                sheet.set(row, 0, number(f64::from(row)));
            }
        }
        let target = SaveTarget::new_file(&path).unwrap();
        let (receipt, mut wb) = save_autosave_snapshot_to_target(&target, wb).unwrap();
        receipt.adopt_document(&mut wb, &path, true);
        wb.sheets[0].set(0, 0, number(-1.0));
        wb.sheets[1].set(1, 0, number(-2.0));
        let in_place = SaveTarget::for_workbook(&wb, &path).unwrap();
        let (_, mut wb) = save_autosave_snapshot_to_target(&in_place, wb).unwrap();
        wb.sheets[0].set(0, 0, number(-3.0));
        assert!(save_autosave_snapshot_to_target(&in_place, wb).is_err());
        assert!(!AUTOSAVE.get());
        let loaded = load(&path).unwrap();
        assert_eq!(loaded.sheets[0].value(0, 0), Value::Number(-1.0));
        assert_eq!(loaded.sheets[1].value(1, 0), Value::Number(-2.0));
        for sheet in &loaded.sheets {
            assert_eq!(sheet.value(32_767, 0), Value::Number(32_767.0));
        }
    }

    #[test]
    fn owned_save_restores_edit_flags_and_keeps_the_workers_sheet_storage() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snapshot.xlsx");
        let mut book = Workbook::new_blank();
        let sheet = &mut book.sheets[0];
        sheet.rows.set(1, 32.0);
        sheet.set(1, 0, Cell { value: Value::Number(7.0), formula: None });
        sheet.layout_dirty = false;
        sheet.notes_dirty = true;
        let before = OriginalSheetFlags::capture(sheet);
        let storage = book.sheets.as_ptr();
        let (_, worker) = save_snapshot_with_receipt(&path, book).unwrap();
        assert_eq!(storage, worker.sheets.as_ptr());
        assert_eq!(OriginalSheetFlags::capture(&worker.sheets[0]), before);
        let saved = load(&path).unwrap();
        assert_eq!(saved.sheets[0].rows.size(1), 32.0);
        assert_eq!(saved.sheets[0].value(1, 0), Value::Number(7.0));
    }

    #[test]
    fn fresh_stream_failure_rebuilds_from_model_in_a_separate_package() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("retry.xlsx");
        let mut wb = Workbook::new_blank();
        let sheet = &mut wb.sheets[0];
        for r in 0..16_384 { sheet.set(r,0,Cell { value: Value::Number(f64::from(r)),formula:None }); }
        sheet.set(0,1,Cell {value:Value::Number(3.),formula:Some("=1+2".into())});
        let anchor = (CellRef::new(0,1),(0,1,0,1));
        sheet.arrays.extend([anchor,anchor,(CellRef::new(1,0),(1,0,1,0))]);
        let before = OriginalSheetFlags::capture(sheet);
        let (_, returned) = save_snapshot_with_receipt(&path, wb).unwrap();
        assert_eq!(OriginalSheetFlags::capture(&returned.sheets[0]), before);
        let saved = load(&path).unwrap();
        assert_eq!(saved.sheets[0].arrays,vec![anchor]);
        assert_eq!(saved.sheets[0].value(1,0),Value::Number(1.));
        assert_eq!(saved.sheets[0].value(16_383,0),Value::Number(16_383.));
    }

    #[test]
    fn save_receipt_does_not_read_sheet_data_but_final_verification_detects_bad_crc() {
        use std::io::{Read, Seek, SeekFrom, Write};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sample.xlsx");
        let wb = Workbook::new_blank();
        save(&path, &wb).unwrap();
        let part = crate::patch::sheet_targets(&path).unwrap()["Sheet1"].clone();
        let offset = {
            let mut zip = zip::ZipArchive::new(std::fs::File::open(&path).unwrap()).unwrap();
            let entry = zip.by_name(&part).unwrap();
            entry.data_start().unwrap() + entry.compressed_size() / 2
        };
        let mut file = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
        file.seek(SeekFrom::Start(offset)).unwrap();
        let mut byte = [0];
        file.read_exact(&mut byte).unwrap();
        file.seek(SeekFrom::Start(offset)).unwrap();
        file.write_all(&[byte[0] ^ 0xff]).unwrap();
        drop(file);
        assert!(package_receipt(&path, &wb, CellWrite::default()).unwrap().sheets[&wb.sheets[0].identity].source_cells.is_some());
        let error = verify_saved_package(&path).unwrap_err();
        assert!(format!("{error:#}").contains(&part));
    }

    #[test]
    fn external_note_change_aborts_atomic_save_without_overwriting_either_note() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shared.xlsx");
        std::fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/qa02/notes.xlsx"),
            &path,
        ).unwrap();
        let mut wb = load(&path).unwrap();
        let notes = &mut wb.sheets[0].notes;
        notes.get_mut(&CellRef::new(1, 1)).unwrap().text = "本地修改 B2".into();
        wb.sheets[0].notes_dirty = true;

        let part = "xl/comments/comment1.xml";
        let original = String::from_utf8(read_part(&path, part).unwrap()).unwrap();
        let external = original.replace("客户确认过", "另一位用户改过 A3");
        assert_ne!(original, external);
        crate::patch::append_entry(&path, part, external.as_bytes()).unwrap();
        let before = std::fs::read(&path).unwrap();
        assert!(save_atomic(&path, &wb).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(wb.sheets[0].notes[&CellRef::new(1, 1)].text, "本地修改 B2");

        // Even a value-only edit must preserve an external save to an unrelated part.
        let mut wb = {
            std::fs::copy(
                Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/qa02/notes.xlsx"),
                &path,
            ).unwrap();
            load(&path).unwrap()
        };
        crate::patch::append_entry(&path, part, external.as_bytes()).unwrap();
        let committed = std::fs::read(&path).unwrap();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(99.0), formula: None });
        assert!(save_atomic_with_receipt(&path, &wb).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), committed);
        let copy = dir.path().join("local.xlsx");
        let receipt = save_atomic_with_receipt(&copy, &wb).unwrap();
        receipt.adopt_document(&mut wb, &copy, true);
        assert_eq!(read_part(&copy, part).unwrap(), original.as_bytes());
        assert_eq!(load(&copy).unwrap().sheets[0].value(0, 0), Value::Number(99.0));
        wb.sheets[0].notes.get_mut(&CellRef::new(1, 1)).unwrap().text = "本地再次修改".into();
        wb.sheets[0].notes_dirty = true;
        save_atomic(&copy, &wb).unwrap();
        assert_eq!(load(&copy).unwrap().sheets[0].notes[&CellRef::new(1, 1)].text, "本地再次修改");
        assert_eq!(std::fs::read(&path).unwrap(), committed);
    }

    #[test]
    fn import_respects_manual_mode_and_explicit_cache_validity() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("invoice.xlsx");
        let sample = include_bytes!("../tests/fixtures/release-192/uncalculated.xlsx");
        std::fs::write(&path, sample).unwrap();
        let workbook = String::from_utf8(read_part(&path, "xl/workbook.xml").unwrap()).unwrap();
        let doc = roxmltree::Document::parse(&workbook).unwrap();
        let calc_pr = doc.root_element().children()
            .find(|n| n.is_element() && n.tag_name().name() == "calcPr").unwrap().range();
        for (attrs, pending, current) in [
            ("calcId='191029' fullCalcOnLoad='0'", false, true),
            ("calcCompleted='true'", false, true),
            ("calcId='191029' calcMode='manual' fullCalcOnLoad='1'", false, false),
            ("calcId='191029' forceFullCalc='true'", true, false),
            ("calcId='191029' calcCompleted='false'", true, false),
            ("calcId='0' calcCompleted='1'", true, false),
            ("calcId='invalid'", false, false),
            ("", false, false),
        ] {
            let mut xml = workbook.clone();
            xml.replace_range(calc_pr.clone(), &format!("<calcPr {attrs}/>"));
            crate::patch::append_entry(&path, "xl/workbook.xml", xml.as_bytes()).unwrap();
            let (wb, diag) = load_diag(&path).unwrap();
            assert_eq!(wb.calc_pending, pending, "{attrs}");
            assert_eq!(diag.open_formula_cache.declared_current, current, "{attrs}");
        }
    }

    #[test]
    fn open_formula_cache_flags_survive_disk_and_decrypted_memory_loaders() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cache.xlsx");
        std::fs::write(&path, include_bytes!("../tests/fixtures/release-192/uncalculated.xlsx")).unwrap();
        let book = String::from_utf8(read_part(&path, "xl/workbook.xml").unwrap()).unwrap()
            .replace("fullCalcOnLoad=\"1\"", "fullCalcOnLoad=\"0\"");
        let ns = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
        for (cell_type, formula, cache, sheet_pr, dirty, full) in [
            ("", "<f ca='true'>1+2</f>", "<v>1</v>", "", true, false),
            (" t='str'", "<f ca='0'>\"\"</f>", "<v/>", "", false, false),
            (" t='str'", "<f>\"\"</f>", "", "", false, true),
            (" t='n'", "<f>1</f>", "<v/>", "", false, true),
            (" t='b'", "<f>TRUE()</f>", "<v></v>", "", false, true),
            ("", "<f>1</f>", "<v>bad-number</v>", "", false, true),
            (" t='n'", "<f>1</f>", "<v>bad-number</v>", "", false, true),
            (" t='b'", "<f>1</f>", "<v>bad-boolean</v>", "", false, true),
            (" t='e'", "<f>1</f>", "<v>bad-error</v>", "", false, true),
            (" t='d'", "<f>1</f>", "<v>bad-date</v>", "", false, true),
            (" t='s'", "<f>1</f>", "<v>bad-index</v>", "", false, true),
            (" t='s'", "<f>1</f>", "<v>999999</v>", "", false, true),
            ("", "<f>1</f>", "<v>1</v>", "<s:sheetCalcPr fullCalcOnLoad='true'/>", false, true),
            ("", "<f t='array' ref='A1:B1' aca='1'>1</f>", "<v>1</v>", "", false, true),
        ] {
            let sheet = format!(
                "<worksheet xmlns='{ns}' xmlns:s='{ns}'><sheetData><row r='1'><c r='A1'{cell_type}>{formula}{cache}</c></row><row r='2'><c r='C2'><v>42</v></c></row></sheetData>{sheet_pr}</worksheet>"
            );
            crate::fixups::write_parts(&path, &[
                ("xl/workbook.xml".into(), book.as_bytes().to_vec()),
                ("xl/worksheets/sheet1.xml".into(), sheet.into_bytes()),
            ]).unwrap();
            let bytes = std::fs::read(&path).unwrap();
            for (wb, diag) in [
                load_diag(&path).unwrap(),
                try_load_ooxml_from_memory(&path, &bytes, None).unwrap().unwrap(),
            ] {
                assert!(diag.is_complete(), "{:?}", diag.problems);
                assert!(diag.open_formula_cache.declared_current);
                assert_eq!(wb.calc_pending, full, "{formula} {cache} {sheet_pr}");
                assert!(wb.sheet(0).formula_of(0, 0).is_some());
                assert_eq!(wb.sheet(0).value(1, 2), Value::Number(42.0));
                let cells: &[(usize, u32, u32)] = if dirty { &[(0, 0, 0)] } else { &[] };
                assert_eq!(diag.open_formula_cache.dirty_formulas, cells, "{formula}");
            }
        }
    }

    #[test]
    fn xls_refuses_scalar_dynamic_declaration_without_replacing_the_destination() {
        let dir = tempfile::tempdir().unwrap();
        let existing = dir.path().join("source.xls");
        let fresh = dir.path().join("copy.XLS");
        let mut wb = Workbook::new_blank();
        wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(7.), formula: None });
        save_atomic(&existing, &wb).unwrap();
        let original = std::fs::read(&existing).unwrap();
        let mut wb = load(&existing).unwrap();
        wb.sheet_mut(0).set_with_dynamic_declaration(
            0, 1, Cell { value: Value::Number(7.), formula: Some("=A1".into()) }, true,
        );
        assert!(wb.sheet(0).spilled.is_empty());
        let err = save_atomic(&fresh, &wb).unwrap_err();
        assert!(format!("{err:#}").contains("动态数组"));
        assert!(!fresh.exists());
        // Also exercise the original-file dispatch used by BIFF8 packages.
        wb.biff8_source = Some(<sha2::Sha256 as sha2::Digest>::digest(&original).into());
        assert!(biff8::is_original(&wb, &existing));
        let err = save_atomic(&existing, &wb).unwrap_err();
        assert!(format!("{err:#}").contains("动态数组"));
        assert_eq!(std::fs::read(&existing).unwrap(), original);
        wb.sheet_mut(0).set_dynamic_formula_declaration(0, 1, false);
        save_atomic(&fresh, &wb).unwrap();
        let saved = load(&fresh).unwrap();
        assert_eq!(saved.sheet(0).value(0, 1), Value::Number(7.));
        assert!(saved.sheet(0).formula_of(0, 1).is_some());
    }

    #[test]
    fn declared_dynamic_formulas_survive_scalar_results_and_save_paths() {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("original.xlsx");
        let a = CellRef::new(0, 0);
        let b = CellRef::new(0, 1);
        let c = CellRef::new(0, 2);
        let mut seed = Workbook::new_blank();
        let sheet = &mut seed.sheets[0];
        let let_formula = "=LET(alpha,{-2,0,3},SUM(IF(alpha>0,alpha^2,-alpha)))";
        for (key, formula, value) in [(a, let_formula, 11.0), (b, "=1+1", 2.0), (c, "=1+1", 2.0)] {
            sheet.set(key.row, key.col, Cell { formula: Some(formula.into()), value: Value::Number(value) });
        }
        sheet.spill_shapes.insert(a, (1, 1));
        sheet.spill_shapes.insert(b, (1, 1));
        save_atomic(&original, &seed).unwrap();
        let check = |path: &Path, expected: &[CellRef]| {
            let (book, diag) = load_diag(path).unwrap();
            assert!(diag.is_complete(), "{:?}", diag.problems);
            let sheet = book.sheet(0);
            assert_eq!(sheet.declared_dynamic_formulas.len(), expected.len(), "{path:?}");
            for key in expected {
                assert!(sheet.declared_dynamic_formulas.contains(key), "{key:?}");
                assert_eq!(sheet.spill_shapes.get(key), Some(&(1, 1)));
            }
            book
        };
        let mut book = check(&original, &[a, b]);
        let untouched = dir.path().join("untouched.xlsx");
        save_atomic(&untouched, &book).unwrap();
        check(&untouched, &[a, b]);
        crate::formula::recalc_all_force(&mut book);
        assert_eq!(book.sheet(0).value(0, 0), Value::Number(11.0));
        assert!(!book.sheet(0).spill_shapes.contains_key(&a));
        book.sheets[0].set(3, 4, Cell { value: Value::Number(8.0), formula: None });
        let copy = dir.path().join("delta.xlsx");
        assert!(save_atomic_with_receipt(&copy, &book).unwrap().used_cell_delta);
        check(&copy, &[a, b]);
        let fresh = dir.path().join("fresh.xlsx");
        fresh::write_direct(&fresh, &book).unwrap();
        check(&fresh, &[a, b]);

        book.sheets[0].insert_rows(0, 2);
        let moved = dir.path().join("moved.xlsx");
        save_atomic(&moved, &book).unwrap();
        check(&moved, &[CellRef::new(2, 0), CellRef::new(2, 1)]);
        crate::cells::insert(&mut book.sheets[0], (2, 0, 2, 0), crate::cells::Shift::Horizontal, 1);
        assert!(book.sheet(0).declared_dynamic_formulas.contains(&CellRef::new(2, 2)));
        crate::cells::delete(&mut book.sheets[0], (2, 1, 2, 1), crate::cells::Shift::Vertical, 1);
        assert_eq!(book.sheet(0).declared_dynamic_formulas.len(), 1);
        let mut book = check(&copy, &[a, b]);
        book.sheets[0].set(0, 0, Cell { value: Value::Number(2.0), formula: Some("=1+1".into()) });
        book.sheets[0].clear_cells_rect(0, 1, 0, 1);
        book.sheets[0].set(0, 1, Cell { value: Value::Number(2.0), formula: Some("=1+1".into()) });
        let edited = dir.path().join("edited.xlsx");
        assert!(save_atomic_with_receipt(&edited, &book).unwrap().used_cell_delta);
        check(&edited, &[]);
    }

    #[test]
    fn replacing_declared_dynamic_formula_releases_only_owned_spill_cells() {
        let mut book = Workbook::new_blank();
        let sheet = &mut book.sheets[0];
        let formula = |text: &str| Cell { value: Value::Empty, formula: Some(text.into()) };
        sheet.set(0, 0, formula("=SEQUENCE(3)"));
        let anchor = CellRef::new(0, 0);
        sheet.declared_dynamic_formulas.insert(anchor);
        crate::formula::recalc_all_force(&mut book);
        let sheet = &mut book.sheets[0];
        assert_eq!(sheet.spill_shapes[&anchor], (3, 1));
        sheet.set(1, 0, Cell { value: Value::Number(99.0), formula: None });
        sheet.set(0, 0, formula("=2+3"));
        assert!(!sheet.declared_dynamic_formulas.contains(&anchor));
        assert!(!sheet.spill_shapes.contains_key(&anchor));
        assert_eq!(sheet.value(1, 0), Value::Number(99.0));
        assert_eq!(sheet.value(2, 0), Value::Empty);
    }

    #[test]
    fn open_formula_cache_checks_fixed_and_dynamic_array_tails() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("array.xlsx");
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 1, Cell { formula: Some("=SEQUENCE(2)".into()), value: Value::Empty });
        crate::formula::recalc_all(&mut wb);
        save_atomic(&path, &wb).unwrap();
        let ns = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
        for cm in ["", " cm='1'"] {
            for (tail, pending) in [
                ("", true),
                ("<c r='B2'/>", true),
                ("<c r='B2' t='str'><v/></c>", false),
                ("<c r='B2'><v>2</v></c>", false),
            ] {
                let xml = format!(
                    "<worksheet xmlns='{ns}'><sheetData><row r='1'><c r='B1'{cm}><f t='array' ref='B1:B2'>SEQUENCE(2)</f><v>1</v></c></row><row r='2'>{tail}</row></sheetData></worksheet>"
                );
                crate::fixups::write_parts(&path, &[("xl/worksheets/sheet1.xml".into(), xml.into_bytes())]).unwrap();
                let (mut imported, diag) = load_diag(&path).unwrap();
                assert!(diag.is_complete() && diag.open_formula_cache.declared_current);
                let sheet = imported.sheet(0);
                assert_eq!(sheet.arrays.len(), usize::from(cm.is_empty()));
                assert_eq!(sheet.spill_shapes.len(), usize::from(!cm.is_empty()));
                assert_eq!(imported.calc_pending, pending, "{cm} {tail}");
                if pending {
                    crate::formula::recalc_all(&mut imported);
                    assert_eq!(imported.sheet(0).value(1, 1), Value::Number(2.0));
                }
            }
        }
        // A blocked spill declares no materialized tails, even if the next cell is occupied.
        let blocked = format!(
            "<worksheet xmlns='{ns}'><sheetData><row r='1'><c r='B1' cm='1' t='e'><f t='array' ref='B1'>SEQUENCE(2)</f><v>#SPILL!</v></c></row><row r='2'><c r='B2'><v>10</v></c></row></sheetData></worksheet>"
        );
        crate::fixups::write_parts(&path, &[("xl/worksheets/sheet1.xml".into(), blocked.into_bytes())]).unwrap();
        let (imported, _) = load_diag(&path).unwrap();
        assert_eq!(imported.sheet(0).spill_shapes.get(&CellRef::new(0, 1)), Some(&(0, 0)));
        assert!(!imported.calc_pending);
    }

    #[test]
    fn ordinary_save_preserves_automatic_except_tables_and_recalculation_request() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.xlsx");
        save(&path, &Workbook::new_blank()).unwrap();
        let xml = String::from_utf8(read_part(&path, "xl/workbook.xml").unwrap()).unwrap();
        let doc = roxmltree::Document::parse(&xml).unwrap();
        let tag = "<calcPr calcMode=\"autoNoTable\" calcId=\"0\" fullCalcOnLoad=\"1\"/>";
        let range = if let Some(node) = doc.descendants().find(|n| n.tag_name().name() == "calcPr") {
            node.range()
        } else {
            let end = xml.rfind("</workbook>").unwrap();
            end..end
        };
        let mut source = xml.clone();
        source.replace_range(range, tag);
        crate::patch::append_entry(&path, "xl/workbook.xml", source.as_bytes()).unwrap();
        let mut wb = load(&path).unwrap();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(2.0), formula: None });
        let target = dir.path().join("saved.xlsx");
        save_atomic(&target, &wb).unwrap();
        let xml = String::from_utf8(read_part(&target, "xl/workbook.xml").unwrap()).unwrap();
        let doc = roxmltree::Document::parse(&xml).unwrap();
        let calc = doc.descendants().find(|n| n.tag_name().name() == "calcPr").unwrap();
        assert_eq!(calc.attribute("calcMode"), Some("autoNoTable"));
        assert_eq!(calc.attribute("fullCalcOnLoad"), Some("1"));
    }

    #[test]
    fn manual_page_breaks_round_trip() {
        let dir = std::env::temp_dir().join("sheets_native_test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("breaks_{}.xlsx", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut wb = Workbook::new_blank();
        for r in 0..30u32 {
            wb.sheets[0].set(r, 0, Cell { value: Value::Number(r as f64), formula: None });
        }
        wb.sheets[0].page.row_breaks = vec![4, 12];
        wb.sheets[0].page.col_breaks = vec![2];
        wb.sheets[0].page_dirty = true;
        save(&path, &wb).expect("save");
        let xml = crate::fixups::read_part_file(&path, "xl/worksheets/sheet1.xml")
            .and_then(|b| String::from_utf8(b).ok())
            .unwrap();
        assert!(xml.contains("<rowBreaks"), "应写出 rowBreaks");
        assert!(xml.contains("<colBreaks"), "应写出 colBreaks");
        let back = load(&path).expect("load");
        assert_eq!(back.sheets[0].page.row_breaks, vec![4, 12]);
        assert_eq!(back.sheets[0].page.col_breaks, vec![2]);
    }

    #[test]
    fn table_filter_conditions_survive_fresh_delta_and_rebuilt_table_parts() {
        use crate::sort_filter::{ColorFilter::Fill, Filter};
        let path = std::env::temp_dir().join(format!("table_conditions_{}.xlsx", std::process::id()));
        let mut wb = Workbook::new_blank();
        let colors = vec![Fill(Some([255, 0, 0])), Fill(Some([0, 0, 255]))];
        let sh = wb.sheet_mut(0);
        for (i, text) in ["Region", "华东", "华北", "华东"].into_iter().enumerate() {
            sh.set(i as u32, 1, Cell { value: Value::Text(text.into()), formula: None });
        }
        sh.tables.push(crate::table::Table {
            name: "Regions".into(), display: "Regions".into(), range: (0, 1, 3, 1),
            columns: vec!["Region".into()], header_row: true, ..Default::default()
        });
        sh.tables_dirty = true;
        let mut f = Filter::new(0, 1, 3, 1);
        f.allows.insert(1, ["华东".to_owned()].into_iter().collect());
        sh.filter = Some(f.clone());
        sh.filter_dirty = true;
        for step in 0..4 {
            if step == 1 {
                f.allows.clear();
                f.set_col_colors(1, colors.clone());
            } else if step == 3 {
                f.clear_col_all(1);
            }
            let sh = wb.sheet_mut(0);
            sh.filter = Some(f.clone());
            sh.filter_dirty = step != 2;
            sh.tables_dirty = step == 0 || step == 2;
            sh.hidden_rows = if step == 0 { [2].into_iter().collect() } else { Default::default() };
            save_atomic_with_receipt(&path, &wb).unwrap().adopt_document(&mut wb, &path, true);
            let back = load(&path).unwrap();
            let actual = back.sheet(0).filter.as_ref().unwrap();
            assert_eq!(actual, &f, "step {step}");
            if step == 0 {
                assert!(back.sheet(0).hidden_rows.contains(&2));
                assert!(!back.sheet(0).hidden_rows_user.contains(&2));
            }
            let xml = crate::fixups::read_part_file(&path, "xl/worksheets/sheet1.xml").unwrap();
            assert!(!String::from_utf8(xml).unwrap().contains("autoFilter"));
        }
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn table_filter_survives_save_without_duplicate_autofilter() {
        let dir = std::env::temp_dir().join("sheets_native_test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("tbl_filter_{}.xlsx", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut wb = Workbook::new_blank();
        {
            let sh = &mut wb.sheets[0];
            for c in 0..2u32 {
                sh.set(0, c, Cell { value: Value::Text(format!("h{c}").into()), formula: None });
                sh.set(1, c, Cell { value: Value::Text("a".into()), formula: None });
                sh.set(2, c, Cell { value: Value::Text("b".into()), formula: None });
            }
            sh.tables.push(crate::table::Table {
                column_ids: Vec::new(),
                name: "Table1".into(),
                display: "Table1".into(),
                range: (0, 0, 2, 1),
                columns: vec!["h0".into(), "h1".into()],
                header_row: true,
                totals_row: false,
                ..Default::default()
            });
            sh.tables_dirty = true;
            sh.filter = Some(crate::sort_filter::Filter::new(0, 0, 2, 1));
            sh.filter_dirty = true;
        }
        save(&path, &wb).expect("save");
        let xml = crate::fixups::read_part_file(&path, "xl/worksheets/sheet1.xml")
            .and_then(|b| String::from_utf8(b).ok())
            .unwrap();
        assert!(
            !xml.contains("<autoFilter"),
            "表格范围不应再写工作表级 autoFilter"
        );
        let back = load(&path).expect("load");
        assert_eq!(back.sheets[0].tables.len(), 1);
        assert_eq!(
            back.sheets[0].filter.as_ref().map(|f| f.range),
            Some((0, 0, 2, 1)),
            "表格自带筛选，载入后应有漏斗"
        );
    }

    /// UI-18：关闭筛选后保留手动隐藏行，并清掉 _FilterDatabase。
    #[test]
    fn disable_filter_keeps_manual_hidden_rows_and_removes_filter_name() {
        let dir = std::env::temp_dir().join("sheets_native_test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("disable_filter_{}.xlsx", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut wb = Workbook::new_blank();
        let sheet_name = wb.sheets[0].name.clone();
        {
            let sh = &mut wb.sheets[0];
            sh.set(0, 0, Cell { value: Value::Text("Name".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("Amount".into()), formula: None });
            sh.set(1, 0, Cell { value: Value::Text("A".into()), formula: None });
            sh.set(1, 1, Cell { value: Value::Number(10.0), formula: None });
            sh.set(2, 0, Cell { value: Value::Text("B".into()), formula: None });
            sh.set(2, 1, Cell { value: Value::Number(20.0), formula: None });
            sh.set(3, 0, Cell { value: Value::Text("C".into()), formula: None });
            sh.set(3, 1, Cell { value: Value::Number(30.0), formula: None });
            let mut f = crate::sort_filter::Filter::new(0, 0, 3, 1);
            f.criteria.insert(
                1,
                crate::sort_filter::Criterion::new(crate::sort_filter::CmpOp::Gt, "15"),
            );
            sh.hidden_rows = f.hidden_rows(sh).into();
            sh.hidden_rows_user.insert(2);
            sh.filter = Some(f);
            sh.filter_dirty = true;
        }
        save(&path, &wb).expect("base save");
        // 模拟 Excel 留下的内部名称；umya 不会自己创造它。
        crate::patch::rewrite_zip(&path, |n, buf| {
            if n != "xl/workbook.xml" {
                return buf;
            }
            let Ok(xml) = String::from_utf8(buf.clone()) else { return buf };
            let name = format!(
                "<definedName name=\"_xlnm._FilterDatabase\" localSheetId=\"0\" hidden=\"1\">'{sheet_name}'!$A$1:$B$4</definedName>"
            );
            if let Some(i) = xml.find("</definedNames>") {
                let mut out = xml;
                out.insert_str(i, &name);
                out.into_bytes()
            } else if let Some(i) = xml.find("</sheets>") {
                let mut out = xml;
                out.insert_str(i + "</sheets>".len(), &format!("<definedNames>{name}</definedNames>"));
                out.into_bytes()
            } else {
                xml.into_bytes()
            }
        })
        .expect("inject filter database");
        let mut back = load(&path).expect("load base");
        assert!(back.sheets[0].filter.is_some());
        assert!(back.sheets[0].hidden_rows_user.contains(&2));
        {
            let sh = &mut back.sheets[0];
            sh.filter = None;
            sh.hidden_rows.clear();
            sh.filter_dirty = true;
        }
        save(&path, &back).expect("disable save");
        let reloaded = load(&path).expect("reload");
        assert!(reloaded.sheets[0].filter.is_none(), "filter must be removed");
        assert!(reloaded.sheets[0].hidden_rows_user.contains(&2), "manual hidden row must survive");
        assert!(!reloaded.sheets[0].hidden_rows_user.contains(&1), "filter-hidden row2 must not become manual");
        assert!(!reloaded.sheets[0].hidden_rows.contains(&1));
        assert!(!reloaded.sheets[0].hidden_rows.contains(&2));
        let sheet_xml = crate::fixups::read_part_file(&path, "xl/worksheets/sheet1.xml")
            .and_then(|b| String::from_utf8(b).ok())
            .unwrap();
        let row_tag = |n: u32| {
            sheet_xml
                .split(&format!("<row r=\"{n}\""))
                .nth(1)
                .and_then(|s| s.split('>').next())
                .unwrap_or("")
        };
        assert!(!row_tag(2).contains("hidden=\"1\""), "row2 must be visible after disabling filter");
        assert!(row_tag(3).contains("hidden=\"1\""), "row3 manual hidden must remain");
        let wb_xml = crate::fixups::read_part_file(&path, "xl/workbook.xml")
            .and_then(|b| String::from_utf8(b).ok())
            .unwrap();
        assert!(!wb_xml.contains("_xlnm._FilterDatabase"), "filter database name must be removed");
    }

    #[test]
    fn clear_filter_restores_filter_hidden_and_keeps_manual_hidden() {
        let dir = std::env::temp_dir().join("sheets_native_test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("clear_filter_source_{}.xlsx", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut wb = Workbook::new_blank();
        {
            let sh = &mut wb.sheets[0];
            sh.set(0, 0, Cell { value: Value::Text("Name".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("Amount".into()), formula: None });
            sh.set(1, 0, Cell { value: Value::Text("A".into()), formula: None });
            sh.set(1, 1, Cell { value: Value::Number(10.0), formula: None });
            sh.set(2, 0, Cell { value: Value::Text("B".into()), formula: None });
            sh.set(2, 1, Cell { value: Value::Number(20.0), formula: None });
            sh.set(3, 0, Cell { value: Value::Text("C".into()), formula: None });
            sh.set(3, 1, Cell { value: Value::Number(30.0), formula: None });
            let mut f = crate::sort_filter::Filter::new(0, 0, 3, 1);
            f.criteria.insert(
                1,
                crate::sort_filter::Criterion::new(crate::sort_filter::CmpOp::Gt, "15"),
            );
            sh.hidden_rows = f.hidden_rows(sh).into();
            sh.hidden_rows_user.insert(2);
            sh.filter = Some(f);
            sh.filter_dirty = true;
        }
        save(&path, &wb).expect("base save");
        let mut back = load(&path).expect("load base");
        assert!(!back.sheets[0].hidden_rows_user.contains(&1));
        assert!(back.sheets[0].hidden_rows.contains(&1));
        {
            let sh = &mut back.sheets[0];
            let f = sh.filter.as_mut().expect("filter");
            f.allows.clear();
            f.criteria.clear();
            sh.hidden_rows.clear();
            sh.filter_dirty = true;
        }
        save(&path, &back).expect("clear save");
        let reloaded = load(&path).expect("reload");
        let sh = &reloaded.sheets[0];
        assert!(sh.filter.is_some(), "clear keeps filter arrows");
        assert!(!sh.hidden_rows_user.contains(&1));
        assert!(sh.hidden_rows_user.contains(&2), "manual row survives clear");
        assert!(sh.hidden_rows.is_empty());
        let xml = crate::fixups::read_part_file(&path, "xl/worksheets/sheet1.xml")
            .and_then(|b| String::from_utf8(b).ok())
            .unwrap();
        assert!(xml.contains("<autoFilter"), "autoFilter must stay after clear");
        let row_tag = |n: u32| {
            xml.split(&format!("<row r=\"{n}\""))
                .nth(1)
                .and_then(|s| s.split('>').next())
                .unwrap_or("")
        };
        assert!(!row_tag(2).contains("hidden=\"1\""), "filter-hidden row restores");
        assert!(row_tag(3).contains("hidden=\"1\""), "manual hidden row stays");
    }

    #[test]
    fn remove_filter_database_matches_escaped_sheet_name_and_keeps_other() {
        let dir = std::env::temp_dir().join("sheets_native_test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("filter_db_escape_{}.xlsx", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "A&B".into();
        wb.sheets.push(Sheet::new("Other"));
        save(&path, &wb).expect("base save");
        crate::patch::rewrite_zip(&path, |n, buf| {
            if n != "xl/workbook.xml" {
                return buf;
            }
            let Ok(xml) = String::from_utf8(buf.clone()) else { return buf };
            let names = concat!(
                "<definedNames>",
                "<definedName name=\"_xlnm._FilterDatabase\" localSheetId=\"0\" hidden=\"1\">'A&amp;B'!$A$1:$B$4</definedName>",
                "<definedName name=\"_xlnm._FilterDatabase\" localSheetId=\"1\" hidden=\"1\">'Other'!$A$1:$B$4</definedName>",
                "</definedNames>"
            );
            if let Some(i) = xml.find("</sheets>") {
                let mut out = xml;
                out.insert_str(i + "</sheets>".len(), names);
                out.into_bytes()
            } else {
                xml.into_bytes()
            }
        })
        .expect("inject names");
        crate::patch::remove_filter_database(&path, "A&B").expect("remove filter database");
        let xml = crate::fixups::read_part_file(&path, "xl/workbook.xml")
            .and_then(|b| String::from_utf8(b).ok())
            .unwrap();
        assert_eq!(xml.matches("_xlnm._FilterDatabase").count(), 1, "only other sheet keeps its filter name");
        assert!(xml.contains("'Other'!$A$1:$B$4"), "other sheet must remain");
        assert!(!xml.contains("'A&amp;B'!$A$1:$B$4"), "escaped target reference must be removed");
    }

    #[test]
    fn manual_filter_overlap_survives_save_load_clear_and_disable() {
        let dir = std::env::temp_dir().join("sheets_native_test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("manual_filter_overlap_{}.xlsx", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut wb = Workbook::new_blank();
        {
            let sh = &mut wb.sheets[0];
            sh.set(0, 0, Cell { value: Value::Text("Name".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("Amount".into()), formula: None });
            sh.set(1, 0, Cell { value: Value::Text("A".into()), formula: None });
            sh.set(1, 1, Cell { value: Value::Number(100.0), formula: None });
            sh.set(2, 0, Cell { value: Value::Text("B".into()), formula: None });
            sh.set(2, 1, Cell { value: Value::Number(200.0), formula: None });
            sh.set(3, 0, Cell { value: Value::Text("C".into()), formula: None });
            sh.set(3, 1, Cell { value: Value::Number(300.0), formula: None });
            sh.set(4, 0, Cell { value: Value::Text("D".into()), formula: None });
            sh.set(4, 1, Cell { value: Value::Number(50.0), formula: None });
            let mut f = crate::sort_filter::Filter::new(0, 0, 4, 1);
            f.criteria.insert(
                1,
                crate::sort_filter::Criterion::new(crate::sort_filter::CmpOp::Gt, "150"),
            );
            sh.hidden_rows = f.hidden_rows(sh).into();
            // row1 既手动隐藏又被筛选隐藏（overlap），row2 只手动隐藏，row4 只筛选隐藏。
            sh.hidden_rows_user.insert(1);
            sh.hidden_rows_user.insert(2);
            sh.filter = Some(f);
            sh.filter_dirty = true;
        }
        save(&path, &wb).expect("base save");
        assert!(
            crate::patch::read_manual_hidden(&path).is_some(),
            "app save must persist manual hidden source"
        );
        // 反向：把本应用的来源去掉，只剩 OOXML row hidden 时，overlap
        // 不能再被识别为 manual，证明上面测试依赖来源元数据而非偶然。
        let legacy = dir.join(format!("manual_filter_overlap_legacy_{}.xlsx", std::process::id()));
        std::fs::copy(&path, &legacy).expect("copy legacy");
        crate::patch::write_manual_hidden(&legacy, &std::collections::BTreeMap::new())
            .expect("strip metadata");
        let legacy_wb = load(&legacy).expect("load legacy");
        assert!(!legacy_wb.sheets[0].hidden_rows_user.contains(&1));
        assert!(legacy_wb.sheets[0].hidden_rows.contains(&1));
        let mut back = load(&path).expect("load base");
        assert!(back.sheets[0].hidden_rows_user.contains(&1), "overlap manual source survives load");
        assert!(back.sheets[0].hidden_rows_user.contains(&2), "manual-only source survives load");
        assert!(back.sheets[0].hidden_rows.contains(&1));
        assert!(back.sheets[0].hidden_rows.contains(&4));
        assert!(!back.sheets[0].hidden_rows_user.contains(&4), "filter-only row is not manual");
        {
            let sh = &mut back.sheets[0];
            let f = sh.filter.as_mut().expect("filter");
            f.allows.clear();
            f.criteria.clear();
            sh.hidden_rows.clear();
            sh.filter_dirty = true;
        }
        save(&path, &back).expect("clear save");
        let cleared = load(&path).expect("reload cleared");
        let sh = &cleared.sheets[0];
        assert!(sh.filter.is_some(), "clear keeps filter");
        assert!(sh.hidden_rows_user.contains(&1), "overlap manual row stays after clear");
        assert!(sh.hidden_rows_user.contains(&2), "manual row stays after clear");
        assert!(!sh.hidden_rows_user.contains(&4), "filter-only row stays non-manual");
        assert!(sh.hidden_rows.is_empty());
        let xml = crate::fixups::read_part_file(&path, "xl/worksheets/sheet1.xml")
            .and_then(|b| String::from_utf8(b).ok())
            .unwrap();
        let row_tag = |n: u32| {
            xml.split(&format!("<row r=\"{n}\""))
                .nth(1)
                .and_then(|s| s.split('>').next())
                .unwrap_or("")
        };
        assert!(row_tag(2).contains("hidden=\"1\""), "overlap row stays hidden");
        assert!(row_tag(3).contains("hidden=\"1\""), "manual row stays hidden");
        assert!(!row_tag(5).contains("hidden=\"1\""), "filter-only row restores after clear");
        {
            let mut disabled = cleared.clone();
            let sh = &mut disabled.sheets[0];
            sh.filter = None;
            sh.hidden_rows.clear();
            sh.filter_dirty = true;
            save(&path, &disabled).expect("disable save");
            let reloaded = load(&path).expect("reload disabled");
            assert!(reloaded.sheets[0].filter.is_none());
            assert!(reloaded.sheets[0].hidden_rows_user.contains(&1));
            assert!(reloaded.sheets[0].hidden_rows_user.contains(&2));
            assert!(!reloaded.sheets[0].hidden_rows_user.contains(&4));
        }
    }

    #[test]
    fn in_place_advanced_filter_survives_xlsx_roundtrip_alongside_manual_hidden_rows() {
        let dir = std::env::temp_dir().join("sheets_native_test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("adv_filter_manual_rt_{}.xlsx", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut wb = Workbook::new_blank();
        {
            let sh = &mut wb.sheets[0];
            sh.set(0, 0, Cell { value: Value::Text("Amount".into()), formula: None });
            sh.set(1, 0, Cell { value: Value::Number(10.0), formula: None });
            sh.set(2, 0, Cell { value: Value::Number(20.0), formula: None });
            sh.set(3, 0, Cell { value: Value::Number(30.0), formula: None });
            sh.set(0, 2, Cell { value: Value::Text("Amount".into()), formula: None });
            sh.set(1, 2, Cell { value: Value::Text(">15".into()), formula: None });
            sh.hidden_rows_user.insert(5);
        }
        let (rep, vis_changed) = wb
            .run_in_place_advanced_filter(0, (0, 0, 3, 0), Some((0, 2, 1, 2)), false)
            .expect("in-place advanced filter");
        assert_eq!((rep.matched, rep.total), (2, 3));
        assert!(vis_changed);
        save(&path, &wb).expect("save adv filter");

        let back = load(&path).expect("reload adv filter");
        let sh = &back.sheets[0];
        assert!(sh.ordinary_filter().is_none());
        assert!(sh.hidden_rows.contains(&1), "in-place advanced filter hidden row must survive reload");
        assert!(!sh.hidden_rows.contains(&2));
        assert!(!sh.hidden_rows.contains(&3));
        assert!(sh.hidden_rows_user.contains(&5), "manual hidden row must remain separate");
        assert!(!sh.hidden_rows_user.contains(&1), "filter-hidden row must not turn into manual hidden");
    }

    #[test]
    fn in_place_advanced_filter_survives_xlsx_roundtrip_without_manual_hidden_rows() {
        let dir = std::env::temp_dir().join("sheets_native_test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("adv_filter_zero_manual_rt_{}.xlsx", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut wb = Workbook::new_blank();
        {
            let sh = &mut wb.sheets[0];
            sh.set(0, 0, Cell { value: Value::Text("Amount".into()), formula: None });
            sh.set(1, 0, Cell { value: Value::Number(10.0), formula: None });
            sh.set(2, 0, Cell { value: Value::Number(25.0), formula: None });
            sh.set(3, 0, Cell { value: Value::Number(5.0), formula: None });
            sh.set(0, 2, Cell { value: Value::Text("Amount".into()), formula: None });
            sh.set(1, 2, Cell { value: Value::Text(">15".into()), formula: None });
        }
        assert!(wb.sheets[0].hidden_rows_user.is_empty());
        wb.run_in_place_advanced_filter(0, (0, 0, 3, 0), Some((0, 2, 1, 2)), false)
            .expect("in-place advanced filter");
        save(&path, &wb).expect("fresh save adv filter without manual hidden rows");

        let mut back = load(&path).expect("reload adv filter without manual hidden rows");
        assert!(back.has_in_place_advanced_filter(0));
        assert!(back.sheets[0].hidden_rows.contains(&1));
        assert!(!back.sheets[0].hidden_rows.contains(&2));
        assert!(back.sheets[0].hidden_rows.contains(&3));
        assert!(back.sheets[0].hidden_rows_user.is_empty(), "advanced filter rows must not become manual hidden");

        // Clearing the reloaded in-place Advanced Filter and delta-saving removes the marker cleanly.
        assert_eq!(back.clear_in_place_advanced_filter(0), Some(true));
        save(&path, &back).expect("delta save after clear");
        let cleared = load(&path).expect("reload after clear");
        assert!(!cleared.has_in_place_advanced_filter(0));
        assert!(cleared.sheets[0].hidden_rows.is_empty());
        assert!(cleared.sheets[0].hidden_rows_user.is_empty());
    }

    #[test]
    fn stale_table_filter_beside_manual_hidden_rows_reopens_as_table_filter() {
        let dir = std::env::temp_dir().join("sheets_native_test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("stale_table_filter_rt_{}.xlsx", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut wb = Workbook::new_blank();
        {
            let sh = &mut wb.sheets[0];
            for (r, v) in [(0, "Tag"), (1, "Keep"), (2, "Drop"), (3, "Keep")] {
                sh.set(r, 0, Cell { value: Value::Text(v.into()), formula: None });
            }
            let mut tf = crate::sort_filter::Filter::new(0, 0, 3, 0);
            tf.allows.insert(0, ["Keep".to_string()].into_iter().collect());
            sh.tables.push(crate::table::Table {
                name: "T1".into(),
                display: "T1".into(),
                range: tf.range,
                columns: vec!["Tag".into()],
                column_ids: vec![1],
                header_row: true,
                filter: Some(Box::new(tf)),
                ..Default::default()
            });
            sh.hidden_rows_user.insert(9);
        }
        wb.refresh_table_filter_rows(0);
        // The hidden row now passes the filter, but nobody reapplied it before saving.
        wb.sheets[0].set(2, 0, Cell { value: Value::Text("Keep".into()), formula: None });
        save(&path, &wb).expect("save stale table filter");

        let mut back = load(&path).expect("reload stale table filter");
        assert_eq!(back.sheets[0].hidden_rows.intervals(), &[(2, 2)]);
        assert!(back.sheets[0].hidden_rows_user.contains(&9));
        assert!(!back.sheets[0].in_place_advanced_filter);
        assert!(!back.has_in_place_advanced_filter(0));
        back.refresh_table_filter_rows(0);
        assert!(back.sheets[0].hidden_rows.is_empty(), "the table filter must still recompute");
    }

    #[test]
    fn in_place_advanced_filter_coexisting_with_table_survives_xlsx_roundtrip() {
        let dir = std::env::temp_dir().join("sheets_native_test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("adv_filter_table_coexist_rt_{}.xlsx", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut wb = Workbook::new_blank();
        {
            let sh = &mut wb.sheets[0];
            // Data B1:B5 + criteria D1:D2 -> Area = "East" (hides rows 2, 3)
            sh.set(0, 1, Cell { value: Value::Text("Area".into()), formula: None });
            for (r, area) in [(1, "East"), (2, "West"), (3, "West"), (4, "East")] {
                sh.set(r, 1, Cell { value: Value::Text(area.into()), formula: None });
            }
            sh.set(0, 3, Cell { value: Value::Text("Area".into()), formula: None });
            sh.set(1, 3, Cell { value: Value::Text("East".into()), formula: None });
            // Coexisting Table in F1:F5 hiding rows 1 & 3 (all adv rows lie inside 1..=4!)
            for (r, tag) in [(0, "Tag"), (1, "skip"), (2, "keep"), (3, "skip"), (4, "keep")] {
                sh.set(r, 5, Cell { value: Value::Text(tag.into()), formula: None });
            }
            let mut tf = crate::sort_filter::Filter::new(0, 5, 4, 5);
            tf.allows.insert(5, ["keep".to_string()].into_iter().collect());
            sh.tables.push(crate::table::Table {
                name: "SideTable".into(),
                display: "SideTable".into(),
                range: tf.range,
                columns: vec!["Tag".into()],
                column_ids: vec![1],
                header_row: true,
                filter: Some(Box::new(tf)),
                ..Default::default()
            });
            sh.hidden_rows_user.insert(7);
        }
        wb.refresh_table_filter_rows(0);
        wb.run_in_place_advanced_filter(0, (0, 1, 4, 1), Some((0, 3, 1, 3)), false)
            .expect("in-place advanced filter");
        assert!(wb.sheets[0].in_place_advanced_filter);
        save(&path, &wb).expect("save coexisting adv filter + table");

        let mut back = load(&path).expect("reload coexisting adv filter + table");
        assert!(back.sheets[0].in_place_advanced_filter);
        assert!(back.has_in_place_advanced_filter(0));
        assert_eq!(back.sheets[0].hidden_rows.intervals(), &[(1, 3)]);
        assert!(back.sheets[0].hidden_rows_user.contains(&7));

        assert_eq!(back.clear_in_place_advanced_filter(0), Some(true));
        save(&path, &back).expect("delta save after clear");
        let cleared = load(&path).expect("reload after clear");
        assert!(!cleared.sheets[0].in_place_advanced_filter);
        assert!(!cleared.has_in_place_advanced_filter(0));
        assert_eq!(cleared.sheets[0].hidden_rows.intervals(), &[(1, 1), (3, 3)]);
        assert!(cleared.sheets[0].hidden_rows_user.contains(&7));
    }

    #[test]
    fn sheet_protection_survives_save_and_verifies() {
        let dir = std::env::temp_dir().join("sheets_native_test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("prot_{}.xlsx", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Text("x".into()), formula: None });
        save(&path, &wb).expect("first save");

        let mut wb = load(&path).expect("load");
        wb.sheets[0].protection =
            Some(crate::protection::SheetProtection::new_with_password("pw"));
        wb.sheets[0].protect_dirty = true;
        save(&path, &wb).expect("protect save");

        let back = load(&path).expect("reload");
        let p = back.sheets[0].protection.clone().expect("应带保护");
        assert!(p.verify("pw"));
        assert!(!p.verify("bad"));

        let mut wb = back;
        wb.sheets[0].protection = None;
        wb.sheets[0].protect_dirty = true;
        save(&path, &wb).expect("unprotect save");
        assert!(load(&path).expect("reload2").sheets[0].protection.is_none());
    }

    #[test]
    fn tab_color_survives_save() {
        let dir = std::env::temp_dir().join("sheets_native_test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("tabcolor_{}.xlsx", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Text("x".into()), formula: None });
        save(&path, &wb).expect("first save");
        let mut wb = load(&path).expect("load");
        {
            let s = &mut wb.sheets[0];
            s.tab_color = Some([0x70, 0xAD, 0x47]);
            s.tab_color_dirty = true;
        }
        save(&path, &wb).expect("second save");
        let back = load(&path).expect("reload");
        assert_eq!(back.sheets[0].tab_color, Some([0x70, 0xAD, 0x47]));
        // 再改回无颜色
        let mut wb = back;
        {
            let s = &mut wb.sheets[0];
            s.tab_color = None;
            s.tab_color_dirty = true;
        }
        save(&path, &wb).expect("third save");
        let back = load(&path).expect("reload2");
        assert_eq!(back.sheets[0].tab_color, None);
    }

    #[test]
    fn wps_theme_indexed_and_tinted_tab_colors_load_and_roundtrip() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wps_tab_colors.xlsx");
        let file = std::fs::File::create(&path).unwrap();
        let mut zw = zip::ZipWriter::new(file);
        let opts = zip::write::SimpleFileOptions::default();

        zw.start_file("[Content_Types].xml", opts).unwrap();
        zw.write_all(br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
  <Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/>
  <Override PartName="/xl/Theme/CustomTheme.xml" ContentType="application/vnd.openxmlformats-officedocument.theme+xml"/>
  <Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
  <Override PartName="/xl/worksheets/sheet2.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
  <Override PartName="/xl/worksheets/sheet3.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
  <Override PartName="/xl/worksheets/sheet4.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
  <Override PartName="/xl/worksheets/sheet5.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
  <Override PartName="/xl/worksheets/sheet6.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
</Types>"#).unwrap();

        zw.start_file("_rels/.rels", opts).unwrap();
        zw.write_all(br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>"#).unwrap();

        zw.start_file("xl/workbook.xml", opts).unwrap();
        zw.write_all(br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets>
    <sheet name="ThemeBase" sheetId="1" r:id="rId1"/>
    <sheet name="ThemeTint" sheetId="2" r:id="rId2"/>
    <sheet name="IndexedCustom" sheetId="3" r:id="rId3"/>
    <sheet name="RgbTint" sheetId="4" r:id="rId4"/>
    <sheet name="AutoNone" sheetId="5" r:id="rId5"/>
    <sheet name="SysIndexed" sheetId="6" r:id="rId6"/>
  </sheets>
</workbook>"#).unwrap();

        zw.start_file("xl/_rels/workbook.xml.rels", opts).unwrap();
        zw.write_all(br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet2.xml"/>
  <Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet3.xml"/>
  <Relationship Id="rId4" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet4.xml"/>
  <Relationship Id="rId5" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet5.xml"/>
  <Relationship Id="rId6" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet6.xml"/>
  <Relationship Id="rId7" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>
  <Relationship Id="rId8" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/theme" Target="Theme/CustomTheme.xml"/>
</Relationships>"#).unwrap();

        zw.start_file("xl/Theme/CustomTheme.xml", opts).unwrap();
        zw.write_all(br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<a:theme xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" name="WPSCustom">
  <a:themeElements>
    <a:clrScheme name="WPSCustom">
      <a:dk1><a:srgbClr val="101010"/></a:dk1>
      <a:lt1><a:srgbClr val="FFFFFF"/></a:lt1>
      <a:dk2><a:srgbClr val="44546A"/></a:dk2>
      <a:lt2><a:srgbClr val="E7E6E6"/></a:lt2>
      <a:accent1><a:srgbClr val="12AB34"/></a:accent1>
      <a:accent2><a:srgbClr val="E05A2B"/></a:accent2>
      <a:accent3><a:srgbClr val="A5A5A5"/></a:accent3>
      <a:accent4><a:srgbClr val="FFC000"/></a:accent4>
      <a:accent5><a:srgbClr val="4472C4"/></a:accent5>
      <a:accent6><a:srgbClr val="70AD47"/></a:accent6>
      <a:hlink><a:srgbClr val="0563C1"/></a:hlink>
      <a:folHlink><a:srgbClr val="954F72"/></a:folHlink>
    </a:clrScheme>
  </a:themeElements>
</a:theme>"#).unwrap();

        let mut idx_xml = String::from(r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <fonts count="1"><font><sz val="11"/><name val="Calibri"/></font></fonts>
  <fills count="2"><fill><patternFill patternType="none"/></fill><fill><patternFill patternType="gray125"/></fill></fills>
  <borders count="1"><border><left/><right/><top/><bottom/><diagonal/></border></borders>
  <cellStyleXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0"/></cellStyleXfs>
  <cellXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/></cellXfs>
  <colors><indexedColors>"#);
        for i in 0..16 {
            if i == 10 {
                idx_xml.push_str(r#"<rgbColor rgb="0033CC99"/>"#);
            } else {
                idx_xml.push_str(r#"<rgbColor rgb="00000000"/>"#);
            }
        }
        idx_xml.push_str("</indexedColors></colors></styleSheet>");
        zw.start_file("xl/styles.xml", opts).unwrap();
        zw.write_all(idx_xml.as_bytes()).unwrap();

        let sheet_tags = [
            (1, r#"<tabColor theme="4"/>"#),
            (2, r#"<tabColor theme="5" tint="0.4"/>"#),
            (3, r#"<tabColor indexed="10"/>"#),
            (4, r#"<tabColor rgb="FFFF0000" tint="-0.25"/>"#),
            (5, r#"<tabColor auto="1"/>"#),
            (6, r#"<tabColor indexed="64"/>"#),
        ];
        for (i, tc) in sheet_tags {
            zw.start_file(format!("xl/worksheets/sheet{i}.xml"), opts).unwrap();
            let xml = format!(
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetPr>{tc}</sheetPr><sheetData><row r="1"><c r="A1"><v>{i}</v></c></row></sheetData></worksheet>"#
            );
            zw.write_all(xml.as_bytes()).unwrap();
        }
        zw.finish().unwrap();

        let expected_tint = crate::style_theme::tint_rgb([0xE0, 0x5A, 0x2B], 0.4);
        let expected_rgb_tint = crate::style_theme::tint_rgb([0xFF, 0x00, 0x00], -0.25);

        let mut wb = load(&path).expect("load WPS theme/indexed tabColor workbook");
        assert_eq!(wb.sheets[0].tab_color, Some([0x12, 0xAB, 0x34]));
        assert_eq!(wb.sheets[1].tab_color, Some(expected_tint));
        assert_eq!(wb.sheets[2].tab_color, Some([0x33, 0xCC, 0x99]));
        assert_eq!(wb.sheets[3].tab_color, Some(expected_rgb_tint));
        assert_eq!(wb.sheets[4].tab_color, None);
        assert_eq!(wb.sheets[5].tab_color, None);
        assert!(wb.sheets.iter().all(|s| !s.tab_color_dirty));

        let lay_map = crate::merges::load_layout(&path).expect("load_layout");
        assert_eq!(lay_map["ThemeBase"].tab_color, Some([0x12, 0xAB, 0x34]));
        assert_eq!(lay_map["ThemeTint"].tab_color, Some(expected_tint));
        assert_eq!(lay_map["IndexedCustom"].tab_color, Some([0x33, 0xCC, 0x99]));

        // Unrelated cell edit must keep original <tabColor theme="4"/> untouched on disk
        wb.sheets[0].set(0, 1, Cell { value: Value::Number(42.0), formula: None });
        save(&path, &wb).expect("save unrelated edit");
        let s1_xml = String::from_utf8(crate::fixups::read_part_file(&path, "xl/worksheets/sheet1.xml").unwrap()).unwrap();
        assert!(s1_xml.contains(r#"<tabColor theme="4"/>"#), "original theme tabColor should remain untouched: {s1_xml}");
        let reopened = load(&path).expect("reload after unrelated edit");
        assert_eq!(reopened.sheets[0].tab_color, Some([0x12, 0xAB, 0x34]));
        assert_eq!(reopened.sheets[1].tab_color, Some(expected_tint));
        assert_eq!(reopened.sheets[2].tab_color, Some([0x33, 0xCC, 0x99]));

        // Explicit edit & clear replace/strip theme tabColor cleanly
        let mut wb = reopened;
        wb.sheets[0].tab_color = None;
        wb.sheets[0].tab_color_dirty = true;
        wb.sheets[1].tab_color = Some([0xC0, 0x00, 0x00]);
        wb.sheets[1].tab_color_dirty = true;
        save(&path, &wb).expect("save tabColor edits");
        let after = load(&path).expect("reload after tabColor edits");
        assert_eq!(after.sheets[0].tab_color, None);
        assert_eq!(after.sheets[1].tab_color, Some([0xC0, 0x00, 0x00]));
        assert_eq!(after.sheets[2].tab_color, Some([0x33, 0xCC, 0x99]));
    }

    #[test]
    fn column_widths_heights_and_hidden_state_survive_save() {
        let dir = std::env::temp_dir().join("sheets_native_test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("layout_rt_{}.xlsx", std::process::id()));
        let _ = std::fs::remove_file(&path);

        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Text("a".into()), formula: None });
        wb.sheets[0].set(4, 0, Cell { value: Value::Text("e5".into()), formula: None });
        save(&path, &wb).expect("first save");

        let mut wb = load(&path).expect("load");
        {
            let s = &mut wb.sheets[0];
            s.cols.set(0, 170.0);
            s.cols.set(2, 40.0);
            s.rows.set(4, 44.0);
            s.hidden_cols.insert(1);
            s.hidden_rows_user.insert(2);
            s.layout_dirty = true;
        }
        save(&path, &wb).expect("second save");

        let back = load(&path).expect("reload");
        let s = &back.sheets[0];
        assert!((s.cols.size(0) - 170.0).abs() < 1.0, "A 列宽 {}", s.cols.size(0));
        assert!((s.cols.size(2) - 40.0).abs() < 1.0, "C 列宽 {}", s.cols.size(2));
        assert!((s.rows.size(4) - 44.0).abs() < 1.0, "第 5 行高 {}", s.rows.size(4));
        assert!(s.hidden_cols.contains(&1), "B 列应隐藏: {:?}", s.hidden_cols);
        assert!(s.hidden_rows_user.contains(&2), "第 3 行应隐藏: {:?}", s.hidden_rows_user);
        assert_eq!(s.value(4, 0), Value::Text("e5".into()));
    }
    use std::collections::HashMap;

    #[test]
    fn clean_hyperlinks_keep_original_xml_and_rebuilt_sheets_keep_targets() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base.xlsx");
        let copy = dir.path().join("copy.xlsx");
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Text("Link".into()), formula: None });
        wb.sheets[0].hyperlinks.insert((0, 0), crate::hyperlinks::Hyperlink {
            target: "https://example.org/?a=1&b=2".into(), location: "target".into(),
            tooltip: "A & B".into(), external: true,
            span: (3, 0),
            ..Default::default()
        });
        wb.sheets[0].hyperlinks_dirty = true;
        save(&base, &wb).unwrap();
        let part = crate::patch::sheet_targets(&base).unwrap()[&wb.sheets[0].name].clone();
        let original = String::from_utf8(read_part(&base, &part).unwrap()).unwrap()
            .replace("<hyperlink ref=", "<hyperlink display=\"extra metadata\" ref=");
        crate::patch::append_entry(&base, &part, original.as_bytes()).unwrap();
        let mut loaded = load(&base).unwrap();
        assert!(!loaded.sheets[0].hyperlinks_dirty);
        wb.sheets[0].hyperlinks.get_mut(&(0, 0)).unwrap().attributes
            .push(("display".into(), "extra metadata".into()));
        assert_eq!(loaded.sheets[0].hyperlinks, wb.sheets[0].hyperlinks);
        save_atomic(&copy, &loaded).unwrap();
        assert_eq!(read_part(&copy, &part).unwrap(), original.as_bytes());

        loaded.sheets[0].merges.push((1, 0, 1, 1));
        loaded.sheets[0].merges_dirty = true;
        save_atomic(&copy, &loaded).unwrap();
        assert_eq!(load(&copy).unwrap().sheets[0].hyperlinks, wb.sheets[0].hyperlinks);

        loaded.sheets[0].insert_rows(1, 2);
        loaded.sheets[0].delete_rows(0, 1);
        save_atomic(&copy, &loaded).unwrap();
        let shifted = load(&copy).unwrap();
        assert_eq!(shifted.sheets[0].hyperlinks[&(0, 0)].span, (4, 0));
        assert_eq!(shifted.sheets[0].hyperlinks[&(0, 0)].attributes,
            wb.sheets[0].hyperlinks[&(0, 0)].attributes);

        loaded.sheets[0].hyperlinks.clear();
        loaded.sheets[0].hyperlinks_dirty = true;
        save_atomic(&copy, &loaded).unwrap();
        assert!(load(&copy).unwrap().sheets[0].hyperlinks.is_empty());
    }

    fn check_chart_layout_receipt(
        rotation: i32,
        picture_depth: usize,
        snapshot_title: Option<&str>,
        new_title: Option<&str>,
    ) {
        use crate::canvas_sync::CanvasObjectsPatch;
        use crate::charts::ChartKind;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chart-layout.xlsx");
        let mut seed = Workbook::new_blank();
        let sh = &mut seed.sheets[0];
        sh.set(0, 1, Cell { value: Value::text("金额"), formula: None });
        sh.set(1, 0, Cell { value: Value::text("一月"), formula: None });
        sh.set(1, 1, Cell { value: Value::Number(12.0), formula: None });
        let mut chart = crate::chart_write::chart_from_selection(
            sh, &sh.name, (0, 0, 1, 1), "销售", ChartKind::Column,
        );
        chart.picture_depth = 1;
        sh.charts.push(chart);
        let png = include_bytes!("../tests/fixtures/c16/logo.png");
        sh.pictures.push(crate::pic::Picture {
            rect: (4, 5, 7, 8),
            off: [0; 4],
            part: crate::pic_write::memory_part(png, "png"),
            data: Some(std::sync::Arc::new(png.to_vec())),
            ext: "png".into(),
            name: "图片".into(),
            rot_deg: 0.0,
            crop: [0.0; 4],
            ..Default::default()
        });
        save_atomic(&path, &seed).unwrap();
        let mut live = load(&path).unwrap();
        assert_eq!(live.sheets[0].pictures.len(), 1);
        assert_eq!(live.sheets[0].charts[0].picture_depth, 1);

        // Move an existing chart, then start a background save as DocumentTasks does.
        let mut moved = live.sheets[0].charts[0].clone();
        let anchor = (2, 4, 14, 11);
        moved.anchor = anchor;
        if let Some(title) = snapshot_title {
            moved.title = title.into();
        }
        let move_patch = CanvasObjectsPatch::prepare_charts(&live, 0, &[moved], &[], "移动图表").unwrap();
        assert!(move_patch.apply(&mut live, true));
        let snapshot = live.clone();
        live.dirty = false;

        // Only the title changes chart XML. Rotation and stacking change the drawing.
        let changed = (rotation, picture_depth) != (0, 1) || new_title.is_some();
        if changed {
            let mut edited = live.sheets[0].charts[0].clone();
            edited.rotation = rotation;
            edited.picture_depth = picture_depth;
            if let Some(title) = new_title {
                edited.title = title.into();
            }
            let edit = CanvasObjectsPatch::prepare_charts(&live, 0, &[edited], &[], "调整图表").unwrap();
            assert!(edit.apply(&mut live, true));
        }
        assert!(live.sheets[0].charts_dirty);
        assert_eq!(live.sheets[0].charts[0].content_dirty, snapshot_title.is_some() || new_title.is_some());
        assert!(!live.sheets[0].pictures_dirty);
        let (receipt, _) = save_snapshot_with_receipt(&path, snapshot).unwrap();
        // No formulas need recalculating, so calculation_matches is true even with later edits.
        receipt.adopt_document(&mut live, &path, true);
        assert_eq!(live.sheets[0].charts_dirty, changed);
        assert_eq!(live.sheets[0].charts[0].content_dirty, new_title.is_some());
        assert_eq!(live.dirty, changed);

        if changed {
            let snapshot = live.clone();
            live.dirty = false;
            let (receipt, _) = save_snapshot_with_receipt(&path, snapshot).unwrap();
            receipt.adopt_document(&mut live, &path, true);
            assert!(!live.sheets[0].charts_dirty && !live.dirty);
            assert!(!live.sheets[0].charts[0].content_dirty);
        }
        let reopened = load(&path).unwrap();
        let sh = &reopened.sheets[0];
        assert_eq!(sh.pictures.len(), 1);
        assert_eq!(sh.charts.len(), 1);
        assert_eq!(sh.charts[0].title, new_title.or(snapshot_title).unwrap_or("销售"));
        assert_eq!(sh.charts[0].anchor, anchor);
        assert_eq!(sh.charts[0].rotation, rotation);
        assert_eq!(sh.charts[0].picture_depth, picture_depth);
    }

    #[test]
    fn chart_layout_receipt_preserves_post_snapshot_rotation() {
        check_chart_layout_receipt(90 * 60_000, 1, None, None);
    }

    #[test]
    fn chart_layout_receipt_preserves_post_snapshot_picture_depth() {
        check_chart_layout_receipt(0, 0, None, None);
    }

    #[test]
    fn chart_layout_receipt_preserves_post_snapshot_title_and_layout() {
        check_chart_layout_receipt(90 * 60_000, 0, None, Some("季度销售"));
        // A title already in the snapshot can retire even while the newer layout remains dirty.
        check_chart_layout_receipt(90 * 60_000, 0, Some("季度销售"), None);
    }

    #[test]
    fn chart_layout_receipt_clears_unchanged_snapshot() {
        check_chart_layout_receipt(0, 1, None, None);
    }

    #[test]
    fn chart_layout_receipt_preserves_post_snapshot_placement_and_lock_aspect() {
        use crate::canvas_sync::CanvasObjectsPatch;
        use crate::charts::{ChartKind, ChartPlacement};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chart-placement-receipt.xlsx");
        let mut seed = Workbook::new_blank();
        let sh = &mut seed.sheets[0];
        sh.set(0, 1, Cell { value: Value::text("金额"), formula: None });
        sh.set(1, 0, Cell { value: Value::text("一月"), formula: None });
        sh.set(1, 1, Cell { value: Value::Number(42.0), formula: None });
        let mut chart = crate::chart_write::chart_from_selection(
            sh,
            &sh.name,
            (0, 0, 1, 1),
            "布局回执",
            ChartKind::Column,
        );
        chart.placement = ChartPlacement::default_free();
        sh.charts.push(chart);
        sh.charts_dirty = true;
        save_atomic(&path, &seed).unwrap();

        let mut live = load(&path).unwrap();
        assert!(live.sheets[0].charts[0].placement.is_free());
        assert!(!live.sheets[0].charts[0].lock_aspect);

        // Snapshot taken before a post-snapshot FreeSize resize + lock_aspect toggle.
        let snapshot = live.clone();
        let mut edited = live.sheets[0].charts[0].clone();
        edited.placement = ChartPlacement::FreeSize {
            col_off: 95_250,
            row_off: 47_625,
            width_emu: ChartPlacement::cm_to_emu(16.0),
            height_emu: ChartPlacement::cm_to_emu(9.0),
        };
        edited.lock_aspect = true;
        let patch = CanvasObjectsPatch::prepare_charts(&live, 0, &[edited.clone()], &[], "调整图表尺寸").unwrap();
        assert!(patch.apply(&mut live, true));
        assert!(live.sheets[0].charts_dirty);
        assert!(!live.sheets[0].charts[0].content_dirty);

        // Stale save receipt MUST keep charts_dirty and wb.dirty true for the newer layout.
        let (receipt, _) = save_snapshot_with_receipt(&path, snapshot).unwrap();
        receipt.adopt_document(&mut live, &path, true);
        assert!(live.sheets[0].charts_dirty, "stale receipt must not clear newer placement/lock_aspect");
        assert!(live.dirty);

        // Next save persists the post-snapshot placement and lock_aspect cleanly.
        let snapshot2 = live.clone();
        live.dirty = false;
        let (receipt2, _) = save_snapshot_with_receipt(&path, snapshot2).unwrap();
        receipt2.adopt_document(&mut live, &path, true);
        assert!(!live.sheets[0].charts_dirty && !live.dirty);

        let reopened = load(&path).unwrap();
        assert_eq!(reopened.sheets[0].charts[0].placement, edited.placement);
        assert!(reopened.sheets[0].charts[0].lock_aspect);
    }

    #[test]
    fn receipt_distinguishes_two_cell_snapshots_with_equal_revision_numbers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("branch.xlsx");
        let mut live = Workbook::new_blank();
        let mut worker = live.clone();
        live.sheets[0].set(0, 0, Cell { value: Value::Number(1.0), formula: None });
        worker.sheets[0].set(0, 0, Cell { value: Value::Number(2.0), formula: None });
        assert_eq!(live.sheets[0].cell_revision(), worker.sheets[0].cell_revision());
        assert_ne!(live.sheets[0].cell_version(), worker.sheets[0].cell_version());
        let receipt = save_atomic_with_receipt(&path, &worker).unwrap();
        receipt.adopt_document(&mut live, &path, false);
        assert!(!crate::fixups::can_restore_sheet_xml(&live.sheets[0]));
        save_atomic(&path, &live).unwrap();
        assert_eq!(load(&path).unwrap().sheets[0].value(0, 0), Value::Number(1.0));
    }

    #[test]
    fn second_save_reuses_committed_sheet_and_rewrites_a_changed_formula_cache() {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("original.xlsx");
        let copy = dir.path().join("copy.xlsx");
        let mut wb = Workbook::new_blank();
        wb.sheets.push(Sheet::new("Summary"));
        let number = |value| Cell { value: Value::Number(value), formula: None };
        for row in 0..2_000 {
            wb.sheets[0].set(row, 0, number(row as f64));
        }
        wb.sheets[1].set(0, 0, number(5.0));
        wb.sheets[0].set(0, 1, Cell { value: Value::Empty, formula: Some("=Summary!A1+1".into()) });
        crate::formula::recalc_all(&mut wb);
        let receipt = save_atomic_with_receipt(&original, &wb).unwrap();
        receipt.adopt_document(&mut wb, &original, true);
        assert!(crate::fixups::can_restore_sheet_xml(&wb.sheets[0]));
        let part = wb.sheets[0].source_part.clone().unwrap();
        let baseline = read_part(&original, &part).unwrap();

        // Editing only an unrelated summary cell must keep the saved detail
        // sheet eligible for XML reuse even if a full calculation runs.
        wb.sheets[1].set(1, 0, number(7.0));
        crate::formula::recalc_all(&mut wb);
        assert!(crate::fixups::can_restore_sheet_xml(&wb.sheets[0]));
        let receipt = save_atomic_with_receipt(&copy, &wb).unwrap();
        receipt.adopt_document(&mut wb, &copy, true);
        assert_eq!(read_part(&copy, &part).unwrap(), baseline);

        wb.sheets[1].set(0, 0, number(9.0));
        crate::formula::recalc_all(&mut wb);
        assert!(!wb.sheets[0].edited);
        assert!(!crate::fixups::can_restore_sheet_xml(&wb.sheets[0]));
        save_atomic(&copy, &wb).unwrap();
        assert_eq!(load(&copy).unwrap().sheets[0].value(0, 1), Value::Number(10.0));
        assert_eq!(load(&original).unwrap().sheets[0].value(0, 1), Value::Number(6.0));
    }

    #[test]
    fn untouched_large_sheet_recovers_its_original_xml_and_shared_strings() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base.xlsx");
        let copy = dir.path().join("edited.xlsx");
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Text("first shared string".into()), formula: None });
        let mut second = Sheet::new("Large");
        second.set(0, 0, Cell { value: Value::Text("string only on the large sheet".into()), formula: None });
        wb.sheets.push(second);
        save(&base, &wb).unwrap();
        let part = crate::patch::sheet_targets(&base).unwrap()["Large"].clone();
        let original = String::from_utf8(read_part(&base, &part).unwrap()).unwrap()
            .replace("</sheetData>", &format!("<!--{}--></sheetData>",
                "x".repeat(crate::fixups::RAW_SHEET_MIN_BYTES as usize)));
        crate::patch::append_entry(&base, &part, original.as_bytes()).unwrap();
        let mut loaded = load(&base).unwrap();
        loaded.sheets[0].set(0, 0, Cell { value: Value::Text("new shared string".into()), formula: None });
        save_atomic(&copy, &loaded).unwrap();
        assert_eq!(crate::fixups::read_part_file(&copy, &part).unwrap(), original.as_bytes());
        let back = load(&copy).unwrap();
        assert_eq!(back.sheets[1].value(0, 0), wb.sheets[1].value(0, 0));
        assert_eq!(back.sheets[0].value(0, 0), loaded.sheets[0].value(0, 0));
    }

    #[test]
    fn metadata_only_save_retains_reused_sst_index_and_package_declarations() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.xlsx");
        let mut wb = Workbook::new_blank();
        for row in 0..800 {
            wb.sheets[0].set(row,0,Cell {value:Value::Text("Shared".into()),formula:None});
        }
        save_atomic(&path,&wb).unwrap();
        let part = crate::patch::sheet_targets(&path).unwrap()["Sheet1"].clone();
        let read = |part: &str| read_zip_text(
            &mut zip::ZipArchive::new(std::fs::File::open(&path).unwrap()).unwrap(),part).unwrap();
        let original_strings = read(delta::sst::PART);
        let large = read(&part).replace("</sheetData>", &format!("<!--{}--></sheetData>",
            "x".repeat(crate::fixups::RAW_SHEET_MIN_BYTES as usize)));
        crate::patch::append_entry(&path,&part,large.as_bytes()).unwrap();
        let mut loaded = load(&path).unwrap();
        let note = crate::notes::Note {r:3,c:2,author:"Reviewer".into(),text:"Review".into()};
        loaded.sheets[0].notes.insert(CellRef::new(3,2),note.clone());
        loaded.sheets[0].notes_dirty = true;
        save_atomic(&path,&loaded).unwrap();
        let xml = read(&part);
        assert_eq!(xml.matches("t=\"s\"").count(),800);
        assert!(!xml.contains("inlineStr"));
        assert_eq!(read(delta::sst::PART),original_strings);
        assert!(read("xl/_rels/workbook.xml.rels").contains("/sharedStrings"));
        assert!(read("[Content_Types].xml").contains("spreadsheetml.sharedStrings+xml"));
        let check = load(&path).unwrap();
        assert_eq!(check.sheets[0].value(799,0),Value::Text("Shared".into()));
        assert_eq!(check.sheets[0].notes.get(&CellRef::new(3,2)),Some(&note));
    }

    #[test]
    fn existing_large_grid_and_new_note_survive_metadata_only_dom_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("original.xlsx");
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Number(73.0),
                formula: None,
            },
        );
        wb.sheets[0].set(
            1,
            0,
            Cell {
                value: Value::Number(5.0),
                formula: None,
            },
        );
        wb.sheets[0].set(
            1,
            1,
            Cell {
                value: Value::Number(10.0),
                formula: Some("=A2*2".into()),
            },
        );
        wb.sheets[0].set(
            2,
            0,
            Cell {
                value: Value::Text("Rich text".into()),
                formula: None,
            },
        );
        // The metadata writer uses index 0 for the new text on another sheet.
        // The raw-copied sheet and the restored grid still use 0 for the rich SI.
        wb.sheets.push(Sheet::new("Edited"));
        wb.sheets.push(Sheet::new("Untouched"));
        for sheet in &mut wb.sheets[1..] {
            sheet.set(0,0,Cell {value:Value::Text("Rich text".into()),formula:None});
        }
        save_atomic(&path, &wb).unwrap();
        let part = crate::patch::sheet_targets(&path).unwrap()["Sheet1"].clone();
        let xml = read_zip_text(
            &mut zip::ZipArchive::new(std::fs::File::open(&path).unwrap()).unwrap(),
            &part,
        )
        .unwrap();
        let marker = "<?keep data?><v>0073.000</v>";
        let rich = "<r><rPr><b/></rPr><t xml:space=\"preserve\">Rich </t></r><r><t>text</t></r><rPh sb=\"0\" eb=\"1\"><t>R</t></rPh>";
        assert!(xml.contains("t=\"s\""));
        crate::patch::append_entry(&path,"xl/sharedStrings.xml",format!("<sst xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" count=\"1\" uniqueCount=\"1\"><si>{rich}</si></sst>").as_bytes()).unwrap();
        let raw = xml.replace("<v>73</v>", marker).replace(
            "</sheetData>",
            &format!(
                "<!--{}--></sheetData>",
                "grid".repeat(crate::fixups::RAW_SHEET_MIN_BYTES as usize / 4)
            ),
        );
        assert!(raw.contains(marker));
        crate::patch::append_entry(&path, &part, raw.as_bytes()).unwrap();
        let mut model = load(&path).unwrap();
        let note = crate::notes::Note {
            r: 5,
            c: 7,
            author: "Review".into(),
            text: "first note".into(),
        };
        model.sheets[0]
            .notes
            .insert(CellRef::new(5, 7), note.clone());
        model.sheets[0].notes_dirty = true;
        model.sheets[0].set(
            1,
            0,
            Cell {
                value: Value::Number(6.0),
                formula: None,
            },
        );
        for row in [0,1] {
            model.sheets[1].set(row,0,Cell {value:Value::Text("New".into()),formula:None});
        }
        crate::formula::recalc_all(&mut model);
        let s = &model.sheets[0];
        assert!(s.source_cells.as_ref().is_some_and(|src| src.reusable_grid(
            &mut zip::ZipArchive::new(std::fs::File::open(&path).unwrap()).unwrap(),
            &part,
            s
        )));
        assert!(
            !s.layout_dirty
                && !s.filter_dirty
                && !s.rich_dirty
                && !s.merges_dirty
                && !s.styles_dirty
                && s.style_edits.is_empty(),
            "layout={}, filter={}, rich={}, merges={}, styles={}",
            s.layout_dirty,
            s.filter_dirty,
            s.rich_dirty,
            s.merges_dirty,
            s.styles_dirty
        );
        assert!(
            crate::patch::entry_size(&path, &part) > crate::fixups::RAW_SHEET_MIN_BYTES,
            "source size: {}, {}",
            crate::patch::entry_size(&path, &part),
            part
        );
        let receipt = save_atomic_with_receipt(&path, &model).unwrap();
        assert!(!receipt.used_cell_delta);
        receipt.adopt_document(&mut model, &path, true);
        let mut reloaded = load(&path).unwrap();
        assert_eq!(reloaded.sheets[1].value(0,0),Value::Text("New".into()));
        assert_eq!(reloaded.sheets[1].value(1,0),Value::Text("New".into()));
        assert_eq!(reloaded.sheets[2].value(0,0),Value::Text("Rich text".into()));
        let sheet = reloaded.sheets.remove(0);
        assert_eq!(sheet.value(0, 0), Value::Number(73.0));
        assert_eq!(sheet.value(1, 1), Value::Number(12.0));
        assert_eq!(sheet.value(1, 0), Value::Number(6.0));
        assert_eq!(sheet.notes.get(&CellRef::new(5, 7)), Some(&note));
        let saved =
            String::from_utf8(crate::fixups::read_part_file(&path, &part).unwrap()).unwrap();
        assert!(saved.contains(marker) && saved.contains("gridgrid"));
        assert!(saved.contains("t=\"s\"") && !saved.contains("inlineStr"));
        let strings = read_zip_text(&mut zip::ZipArchive::new(std::fs::File::open(&path).unwrap()).unwrap(),delta::sst::PART).unwrap();
        assert!(strings.contains(rich));
        let doc = roxmltree::Document::parse(&strings).unwrap();
        assert_eq!(doc.descendants().filter(|n| n.has_tag_name("t") && n.text()==Some("New")).count(),1);
        assert_eq!(doc.root_element().children().filter(|n| n.has_tag_name("si")).count(),2);
        assert_eq!(sheet.value(2, 0), Value::Text("Rich text".into()));
        model.sheets[0].set(
            1,
            0,
            Cell {
                value: Value::Number(8.0),
                formula: None,
            },
        );
        crate::formula::recalc_all(&mut model);
        let second = save_atomic_with_receipt(&path, &model).unwrap();
        assert!(second.used_cell_delta);
        assert_eq!(
            load(&path).unwrap().sheets[0].value(1, 1),
            Value::Number(16.0)
        );
    }

    #[test]
    fn roundtrip_save_then_load() {
        let workspace = tempfile::tempdir().unwrap();
        let dir = workspace.path();
        let path = dir.join("roundtrip.xlsx");
        let _ = std::fs::remove_file(&path);

        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Text("hello".into()), formula: None });
        wb.sheets[0].set(1, 0, Cell { value: Value::Number(42.0), formula: None });
        wb.sheets[0].set(2, 1, Cell { value: Value::Number(3.5), formula: None });

        save(&path, &wb).expect("save");
        assert!(path.exists());

        let back = load(&path).expect("load");
        assert_eq!(back.sheets.len(), 1);
        let s = &back.sheets[0];
        assert_eq!(s.value(0, 0), Value::Text("hello".into()));
        assert_eq!(s.value(1, 0), Value::Number(42.0));
        assert_eq!(s.value(2, 1), Value::Number(3.5));
        assert_eq!(s.value(9, 9), Value::Empty);
    }

    #[test]
    fn multi_color_filter_retains_all_matches_across_fresh_and_delta_saves() {
        use crate::sort_filter::{ColorFilter::{Fill, Font}, Filter};
        let workspace = tempfile::tempdir().unwrap();
        let path = workspace.path().join("cellan_multi_color_filter_rt.xlsx");
        let mut wb = Workbook::new_blank();
        let red = [255, 0, 0];
        let blue = [0, 0, 255];
        let green = [0, 128, 0];
        for (row, fill) in [None, Some(red), Some(blue), Some(green), None].into_iter().enumerate() {
            let sid = wb.styles.intern(crate::style::CellStyle {
                fill, color: if row == 2 { blue } else { [0, 0, 0] }, ..Default::default()
            });
            wb.sheet_mut(0).set(row as u32, 1, Cell { value: Value::Number(row as f64), formula: None });
            wb.sheet_mut(0).set_style(row as u32, 1, sid);
        }
        wb.sheet_mut(0).filter = Some(Filter::new(0, 1, 4, 1));
        for (colors, hidden_rows) in [
            (vec![Fill(Some(red)), Fill(Some(blue))], vec![3, 4]),
            (vec![Font(blue), Fill(None)], vec![1, 3]),
            (vec![Fill(None), Fill(Some(green))], vec![1, 2]),
        ] {
            let sh = wb.sheet_mut(0);
            sh.filter.as_mut().unwrap().set_col_colors(1, colors.clone());
            sh.filter_dirty = true;
            save_atomic_with_receipt(&path, &wb).unwrap().adopt_document(&mut wb, &path, true);
            let back = load(&path).unwrap();
            let sh = back.sheet(0);
            let filter = sh.filter.as_ref().unwrap();
            assert_eq!(filter.col_colors(1), colors);
            let hidden = filter.hidden_row_intervals_with_styles(sh, &back.styles, back.date_system);
            assert_eq!((1..=4).filter(|r| hidden.contains(r)).collect::<Vec<_>>(), hidden_rows);
        }
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn date_group_and_color_filter_roundtrip_fresh_and_delta_saves() {
        let workspace = tempfile::tempdir().unwrap();
        let dir = workspace.path();
        let path = dir.join("date_color_filter.xlsx");
        let _ = std::fs::remove_file(&path);

        let mut wb = Workbook::new_blank();
        let fill_sid = wb.styles.intern(crate::style::CellStyle {
            fill: Some([255, 240, 200]),
            ..Default::default()
        });
        let font_sid = wb.styles.intern(crate::style::CellStyle {
            color: [192, 0, 0],
            ..Default::default()
        });
        {
            let sh = wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("日期".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("底色".into()), formula: None });
            sh.set(0, 2, Cell { value: Value::Text("字色".into()), formula: None });
            sh.set(1, 0, Cell { value: Value::Number(46351.0), formula: None });
            sh.set(1, 1, Cell { value: Value::Text("A".into()), formula: None });
            sh.set_style(1, 1, fill_sid);
            sh.set(1, 2, Cell { value: Value::Text("B".into()), formula: None });
            sh.set_style(1, 2, font_sid);
            let mut flt = crate::sort_filter::Filter::new(0, 0, 1, 2);
            flt.date_groups.insert(
                0,
                vec![
                    crate::sort_filter::DateGroupItem {
                        year: 2026,
                        month: Some(11),
                        day: None,
                        clock: Default::default(),
                    },
                    crate::sort_filter::DateGroupItem {
                        year: 2025,
                        month: None,
                        day: None,
                        clock: Default::default(),
                    },
                ],
            );
            flt.color_filters
                .insert(1, crate::sort_filter::ColorFilter::Fill(Some([255, 240, 200])));
            flt.color_filters
                .insert(2, crate::sort_filter::ColorFilter::Font([192, 0, 0]));
            sh.filter = Some(flt);
            sh.filter_dirty = true;
        }
        let receipt = save_atomic_with_receipt(&path, &wb).expect("fresh save");
        receipt.adopt_document(&mut wb, &path, true);

        let back = load(&path).expect("reload fresh");
        let flt = back.sheet(0).filter.as_ref().expect("filter preserved");
        let mut expected_dates = vec![
            crate::sort_filter::DateGroupItem {
                year: 2025,
                month: None,
                day: None,
                clock: Default::default(),
            },
            crate::sort_filter::DateGroupItem {
                year: 2026,
                month: Some(11),
                day: None,
                clock: Default::default(),
            },
        ];
        expected_dates.sort();
        assert_eq!(flt.date_groups.get(&0), Some(&expected_dates));
        assert_eq!(
            flt.color_filters.get(&1),
            Some(&crate::sort_filter::ColorFilter::Fill(Some([255, 240, 200])))
        );
        assert_eq!(
            flt.color_filters.get(&2),
            Some(&crate::sort_filter::ColorFilter::Font([192, 0, 0]))
        );

        // 二次增量保存修改为“无填充”颜色筛选与单日筛选
        {
            let sh = wb.sheet_mut(0);
            let f = sh.filter.as_mut().unwrap();
            f.date_groups.insert(
                0,
                vec![crate::sort_filter::DateGroupItem {
                    year: 2026,
                    month: Some(11),
                    day: Some(25),
                    clock: Default::default(),
                }],
            );
            f.color_filters
                .insert(1, crate::sort_filter::ColorFilter::Fill(None));
            sh.filter_dirty = true;
        }
        let r2 = save_atomic_with_receipt(&path, &wb).expect("delta save");
        r2.adopt_document(&mut wb, &path, true);
        let back2 = load(&path).expect("reload delta");
        let flt2 = back2.sheet(0).filter.as_ref().expect("filter preserved after delta");
        assert_eq!(
            flt2.date_groups.get(&0),
            Some(&vec![crate::sort_filter::DateGroupItem {
                year: 2026,
                month: Some(11),
                day: Some(25),
                clock: Default::default(),
            }])
        );
        assert_eq!(
            flt2.color_filters.get(&1),
            Some(&crate::sort_filter::ColorFilter::Fill(None))
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn formulas_keep_their_position_after_roundtrip() {
        let workspace = tempfile::tempdir().unwrap();
        let dir = workspace.path();
        let path = dir.join("formula_pos.xlsx");
        let _ = std::fs::remove_file(&path);

        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(20.0), formula: None });
        wb.sheets[0].set(0, 1, Cell { value: Value::Number(23.5), formula: None });
        wb.sheets[0].set(1, 3, Cell { value: Value::Empty, formula: Some("=A1*B1".into()) });
        save(&path, &wb).unwrap();

        let mut back = load(&path).unwrap();
        // 公式必须还在 D2，而不是被挪到别的格子
        let cell = back.sheets[0].get(1, 3).expect("D2 应该存在");
        assert_eq!(cell.formula.as_deref(), Some("=A1*B1"));
        crate::formula::recalc_all(&mut back);
        assert_eq!(back.sheets[0].value(1, 3), Value::Number(470.0));
    }

    #[test]
    fn deleted_cells_disappear_after_save() {
        let workspace = tempfile::tempdir().unwrap();
        let dir = workspace.path();
        let path = dir.join("delete_cell.xlsx");
        let _ = std::fs::remove_file(&path);

        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Text("keep".into()), formula: None });
        wb.sheets[0].set(0, 1, Cell { value: Value::Text("remove".into()), formula: None });
        save(&path, &wb).unwrap();

        let mut wb2 = load(&path).unwrap();
        wb2.sheets[0].set(0, 1, Cell::default()); // 清空 B1
        save(&path, &wb2).unwrap();

        let back = load(&path).unwrap();
        assert_eq!(back.sheets[0].value(0, 0), Value::Text("keep".into()));
        assert_eq!(back.sheets[0].value(0, 1), Value::Empty);
    }

    #[test]
    fn preserves_cells_when_saving_over_existing() {
        let workspace = tempfile::tempdir().unwrap();
        let dir = workspace.path();
        let path = dir.join("overwrite.xlsx");
        let _ = std::fs::remove_file(&path);

        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Text("first".into()), formula: None });
        save(&path, &wb).unwrap();

        // 重新读入、改一格、再存
        let mut wb2 = load(&path).unwrap();
        wb2.sheets[0].set(0, 0, Cell { value: Value::Text("second".into()), formula: None });
        wb2.sheets[0].set(1, 0, Cell { value: Value::Number(7.0), formula: None });
        save(&path, &wb2).unwrap();

        let back = load(&path).unwrap();
        assert_eq!(back.sheets[0].value(0, 0), Value::Text("second".into()));
        assert_eq!(back.sheets[0].value(1, 0), Value::Number(7.0));
        let _ = HashMap::<u8, u8>::new();
        let _ = CellRef::new(0, 0);
        let _ = Sheet::new("x");
    }
    #[test]
    fn col_row_styles_alignment_shrink_and_dbnum_roundtrip() {
        let dir = std::env::temp_dir().join(format!("sc_wps_styles_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("wps_roundtrip.xlsx");

        let mut wb = Workbook { styles: crate::style::StyleTable::new(), ..Workbook::default() };
        let mut sh = Sheet::new("Sheet1");

        let mut st_col = crate::style::CellStyle::default();
        st_col.fill = Some([255, 242, 0]);
        let col_sid = wb.styles.intern(st_col);
        sh.set_col_style(1, col_sid);

        let mut st_row = crate::style::CellStyle::default();
        st_row.bold = true;
        let row_sid = wb.styles.intern(st_row);
        sh.set_row_style(2, row_sid);

        // 显式单元格样式覆盖行列，及 CenterContinuous / Distributed / shrink_to_fit / wrap
        let mut st_cc = crate::style::CellStyle::default();
        st_cc.halign = 4;
        st_cc.wrap = true;
        st_cc.shrink_to_fit = true;
        let cc_sid = wb.styles.intern(st_cc);
        sh.set(0, 0, Cell { value: Value::Text("标题".into()), formula: None });
        sh.set_style(0, 0, cc_sid);

        let mut st_dist = crate::style::CellStyle::default();
        st_dist.halign = 5;
        st_dist.format = "[DBNum2][$￥-804]#,##0.00".into();
        let dist_sid = wb.styles.intern(st_dist);
        sh.set(1, 0, Cell { value: Value::Number(12345.67), formula: None });
        sh.set_style(1, 0, dist_sid);

        sh.set(2, 1, Cell { value: Value::Text("RowWinsCol".into()), formula: None });
        assert_eq!(sh.style_of(2, 1), row_sid);
        assert_eq!(sh.style_of(5, 1), col_sid);

        sh.set_style(6, 1, 0);
        assert_eq!(sh.style_of(6, 1), 0);

        wb.sheets = vec![sh];
        save(&path, &wb).unwrap();
        let back = load(&path).unwrap();
        let bsh = &back.sheets[0];

        assert_eq!(back.styles.get(bsh.style_of(0, 0)).halign, 4);
        assert!(back.styles.get(bsh.style_of(0, 0)).wrap);
        assert!(back.styles.get(bsh.style_of(0, 0)).shrink_to_fit);
        assert_eq!(back.styles.get(bsh.style_of(1, 0)).halign, 5);
        assert_eq!(
            crate::style::format_value(&Value::Number(12345.67), &back.styles.get(bsh.style_of(1, 0)).format),
            "壹万贰仟叁佰肆拾伍元陆角柒分"
        );
        assert_eq!(
            crate::style::format_value(&Value::Number(-88.08), &back.styles.get(bsh.style_of(1, 0)).format),
            "负捌拾捌元零捌分"
        );
        assert_eq!(back.styles.get(bsh.style_of(5, 1)).fill, Some([255, 242, 0]));
        assert!(back.styles.get(bsh.style_of(2, 1)).bold);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A plain workbook has no spare base package, as when it was just opened.
    #[test]
    fn m314x_a_lost_private_copy_is_taken_again_or_the_original_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let owner = |path: &Path| read_part(path, "docProps/custom.xml")
            .is_some_and(|b| String::from_utf8_lossy(&b).contains("OwnerCode"));
        for password in [None, Some("pw")] {
            let original = dir.path().join(format!("original-{}.xlsx", password.is_some()));
            let mut wb = Workbook::new_blank();
            wb.sheets[0].set(0, 0, Cell { value: Value::Number(123.0), formula: None });
            save(&original, &wb).unwrap();
            add_custom_property(&original);
            assert!(owner(&original));
            if let Some(password) = password {
                let mut wb = load(&original).unwrap();
                wb.encryption = Some(crate::crypto::EncryptionSettings { password: password.into(), spin: 64 });
                save_atomic(&original, &wb).unwrap();
            }
            let open = |path: &Path| match password {
                Some(password) => load_with_password(path, password).unwrap(),
                None => load(path).unwrap(),
            };
            for mode in ["cleaned", "never written", "replaced"] {
                let path = dir.path().join(format!("{mode}-{}.xlsx", password.is_some()));
                std::fs::copy(&original, &path).unwrap();
                let mut wb = open(&path);
                assert!(wb.base_package.is_none());
                let source = wb.package_revision.snapshot(Some(&path)).unwrap();
                let digest = source.wait_digest().unwrap();
                let kept = source.preserved.ready_path().unwrap();
                drop(source);
                if mode == "cleaned" {
                    std::fs::remove_file(&kept).unwrap();
                } else {
                    // What a full temp drive leaves behind.
                    let missing = dir.path().join("no-such-dir").join("base.xlsx");
                    wb.package_revision.set(Some(crate::model::PackageSource::new(
                        path.clone(),
                        digest,
                        true,
                        crate::model::BasePackage::retained_temp_async(missing, vec![1]),
                    )));
                }
                decrypted_cache_invalidate(&path);
                if let Ok(mut cache) = decrypted_cache().lock() {
                    cache.clear();
                }
                wb.sheets[0].set(0, 1, Cell { value: Value::Number(550.0), formula: None });
                if mode == "replaced" {
                    let mut other = Workbook::new_blank();
                    other.sheets[0].set(0, 0, Cell { value: Value::Number(9.0), formula: None });
                    std::fs::remove_file(&path).unwrap();
                    save(&path, &other).unwrap();
                    let before = std::fs::read(&path).unwrap();
                    assert!(save_atomic(&path, &wb).is_err());
                    assert_eq!(std::fs::read(&path).unwrap(), before);
                    continue;
                }
                save_atomic(&path, &wb).unwrap();
                let back = open(&path);
                assert_eq!(back.sheets[0].value(0, 0), Value::Number(123.0), "{mode}");
                assert_eq!(back.sheets[0].value(0, 1), Value::Number(550.0), "{mode}");
                let plain = dir.path().join("plain.xlsx");
                let mut back = back;
                back.encryption = None;
                save_atomic(&plain, &back).unwrap();
                assert!(owner(&plain), "{mode} {password:?}");
            }
        }
    }

    fn add_custom_property(path: &Path) {
        use std::io::Write;
        let mut old = zip::ZipArchive::new(std::fs::File::open(path).unwrap()).unwrap();
        let next = path.with_extension("next");
        let mut out = zip::ZipWriter::new(std::fs::File::create(&next).unwrap());
        let options: zip::write::SimpleFileOptions = Default::default();
        for i in 0..old.len() {
            let mut part = old.by_index(i).unwrap();
            let name = part.name().unwrap().into_owned();
            let mut bytes = Vec::new();
            std::io::Read::read_to_end(&mut part, &mut bytes).unwrap();
            let add = match name.as_str() {
                "[Content_Types].xml" => Some(("</Types>", r#"<Override PartName="/docProps/custom.xml" ContentType="application/vnd.openxmlformats-officedocument.custom-properties+xml"/>"#)),
                "_rels/.rels" => Some(("</Relationships>", r#"<Relationship Id="rIdOwner" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/custom-properties" Target="docProps/custom.xml"/>"#)),
                _ => None,
            };
            if let Some((end, xml)) = add {
                bytes = String::from_utf8(bytes).unwrap().replace(end, &format!("{xml}{end}")).into_bytes();
            }
            out.start_file(name, options).unwrap();
            out.write_all(&bytes).unwrap();
        }
        out.start_file("docProps/custom.xml", options).unwrap();
        out.write_all(br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Properties xmlns="http://schemas.openxmlformats.org/officeDocument/2006/custom-properties" xmlns:vt="http://schemas.openxmlformats.org/officeDocument/2006/docPropsVTypes"><property fmtid="{D5CDD505-2E9C-101B-9397-08002B2CF9AE}" pid="2" name="OwnerCode"><vt:lpwstr>A-17</vt:lpwstr></property></Properties>"#).unwrap();
        out.finish().unwrap();
        drop(old);
        std::fs::remove_file(path).unwrap();
        std::fs::rename(next, path).unwrap();
    }

    #[test]
    fn m314x_an_unloaded_picture_always_comes_from_the_opened_version() {
        let dir = tempfile::tempdir().unwrap();
        let make = |path: &Path, bytes: &[u8]| {
            let mut wb = Workbook::new_blank();
            wb.sheets[0].pictures.push(crate::pic::Picture {
                part: "xl/media/image1.png".into(),
                data: Some(std::sync::Arc::new(bytes.to_vec())),
                rect: (0, 0, 3, 3),
                ext: "png".into(),
                ..Default::default()
            });
            wb.sheets[0].pictures_dirty = true;
            save(path, &wb).unwrap();
        };
        const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
        let png = || base64::Engine::decode(&base64::engine::general_purpose::STANDARD, PNG).unwrap();
        let (red, blue) = (png(), {
            let mut other = png();
            other.extend_from_slice(b"second version");
            other
        });
        for (first, second) in [(&red, &blue), (&blue, &red)] {
            for lost in [false, true] {
                let path = dir.path().join("book.xlsx");
                let _ = std::fs::remove_file(&path);
                make(&path, first);
                let wb = load(&path).unwrap();
                let pic = wb.sheets[0].pictures[0].clone();
                assert!(pic.data.is_none());
                assert_eq!(wb.read_picture_bytes(&pic).as_ref(), Some(first));
                let kept = wb.package_revision.snapshot(None).unwrap().preserved.ready_path().unwrap();
                if lost {
                    std::fs::remove_file(kept).unwrap();
                    // The original is still that version, so it can stand in for the lost copy.
                    assert_eq!(wb.read_picture_bytes(&pic).as_ref(), Some(first));
                }
                let next = dir.path().join("next.xlsx");
                make(&next, second);
                std::fs::rename(&next, &path).unwrap();
                assert_eq!(wb.read_picture_bytes(&pic).as_ref(), (!lost).then_some(first));
                if !lost {
                    let out = dir.path().join("copy.xlsx");
                    let _ = std::fs::remove_file(&out);
                    save_atomic(&out, &wb).unwrap();
                    let copy = load(&out).unwrap();
                    assert_eq!(copy.read_picture_bytes(&copy.sheets[0].pictures[0]).as_ref(), Some(first));
                }
            }
        }
    }

    #[test]
    fn failed_async_base_package_returns_no_ready_path_and_falls_back_on_save() {
        let dir = tempfile::tempdir().unwrap();
        // Path inside a non-existent subdirectory guarantees background std::fs::write fails.
        let missing_dst = dir.path().join("no-such-dir").join("base.xlsx");
        let failed_pkg = crate::model::BasePackage::retained_temp_async(missing_dst, b"hello".to_vec());
        assert!(!failed_pkg.wait_ready());
        assert!(failed_pkg.ready_path().is_none());

        // Saving a workbook whose package_revision points to a failed async temp must fall back
        // to wb.base_package / wb.path instead of short-circuiting with a missing file.
        let src_path = dir.path().join("orig.xlsx");
        let mut wb0 = Workbook::new_blank();
        wb0.sheets[0].set(0, 0, Cell { value: Value::Number(42.0), formula: None });
        save(&src_path, &wb0).unwrap();

        let (mut loaded, diag) = load_diag(&src_path).unwrap();
        assert!(diag.is_complete());
        let expected_digest = binary::native::digest(&src_path).unwrap();
        let bad_preserved = crate::model::BasePackage::retained_temp_async(
            dir.path().join("missing-parent").join("base.xlsx"),
            b"bad".to_vec(),
        );
        assert!(bad_preserved.ready_path().is_none());
        loaded.package_revision.set(Some(crate::model::PackageSource::new(
            src_path.clone(),
            expected_digest,
            true,
            bad_preserved,
        )));
        loaded.base_package = Some(crate::model::BasePackage::borrowed(src_path.clone()));
        loaded.sheets[0].set(0, 1, Cell { value: Value::Text("fallback-ok".into()), formula: None });

        let out_path = dir.path().join("saved-copy.xlsx");
        save_atomic_with_receipt(&out_path, &loaded).unwrap();
        let (reopened, diag2) = load_diag(&out_path).unwrap();
        assert!(diag2.is_complete());
        assert_eq!(reopened.sheets[0].value(0, 0), Value::Number(42.0));
        assert_eq!(reopened.sheets[0].value(0, 1), Value::Text("fallback-ok".into()));
    }

    fn save_c17_with_validation(path: &Path, fixture: &str) -> String {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/c17").join(fixture);
        std::fs::copy(src, path).unwrap();
        let mut wb = load(path).unwrap();
        assert!(!wb.sheets[0].cf_dirty);
        wb.sheets[0].dv.push(crate::dv::DataValidation {
            ranges: vec![(1, 4, 3, 4)],
            kind: crate::dv::DvKind::List,
            f1: "甲,乙".into(),
            ..Default::default()
        });
        wb.sheets[0].dv_dirty = true;
        save_atomic(path, &wb).unwrap();
        let reopened = load(path).unwrap();
        assert_eq!(reopened.sheets[0].dv.len(), 1);
        assert_eq!(reopened.sheets[0].dv[0].ranges, [(1, 4, 3, 4)]);
        assert_eq!(reopened.sheets[0].cf.dxfs, wb.sheets[0].cf.dxfs);
        String::from_utf8(read_part(path, "xl/worksheets/sheet1.xml").unwrap()).unwrap()
    }

    #[test]
    fn validation_only_save_preserves_duplicate_dxf_indices() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("priority.xlsx");
        let sheet = save_c17_with_validation(&path, "priority.xlsx");
        let styles = String::from_utf8(read_part(&path, "xl/styles.xml").unwrap()).unwrap();
        let styles = roxmltree::Document::parse(&styles).unwrap();
        let list = styles.root_element().children().find(|n| n.has_tag_name("dxfs")).unwrap();
        assert_eq!(list.attribute("count"), Some("4"));
        let count = list.children().filter(|n| n.has_tag_name("dxf")).count();
        assert_eq!(count, 4);
        let doc = roxmltree::Document::parse(&sheet).unwrap();
        let ids: Vec<usize> = doc.descendants().filter(|n| n.has_tag_name("cfRule"))
            .filter_map(|n| n.attribute("dxfId")).map(|id| id.parse().unwrap()).collect();
        assert_eq!(ids, [3, 2, 1, 0]);
        assert!(ids.iter().all(|&id| id < count));
    }

    #[test]
    fn validation_only_save_skips_nested_data_bar_extensions() {
        let dir = tempfile::tempdir().unwrap();
        let sheet = save_c17_with_validation(&dir.path().join("bar.xlsx"), "x14bar.xlsx");
        let doc = roxmltree::Document::parse(&sheet).unwrap();
        let root = doc.root_element();
        let lists: Vec<_> = doc.descendants().filter(|n| n.has_tag_name("dataValidations")).collect();
        assert_eq!(lists.len(), 1);
        assert_eq!(lists[0].parent(), Some(root));
        assert_eq!(lists[0].tag_name().namespace(), root.tag_name().namespace());
        let rule = lists[0].children().find(|n| n.has_tag_name("dataValidation")).unwrap();
        assert_eq!(rule.attribute("sqref"), Some("E2:E4"));
        let cf = root.children().find(|n| n.has_tag_name("conditionalFormatting")).unwrap();
        let margins = root.children().find(|n| n.has_tag_name("pageMargins")).unwrap();
        assert!(cf.range().end <= lists[0].range().start && lists[0].range().end <= margins.range().start);
        assert!(cf.descendants().any(|n| n.has_tag_name("extLst")
            && n.parent().is_some_and(|p| p.has_tag_name("cfRule"))));
    }

    #[test]
    fn saving_new_dxf_skips_nested_xf_extensions_and_keeps_empty_slots() {
        let dir = tempfile::tempdir().unwrap();
        for (count, original) in [
            (0, ""),
            (2, r#"<dxfs count="2"><dxf/><dxf><font><b/></font></dxf></dxfs>"#),
        ] {
            let path = dir.path().join(format!("slots-{count}.xlsx"));
            save(&path, &Workbook::new_blank()).unwrap();
            let mut styles = String::from_utf8(read_part(&path, "xl/styles.xml").unwrap()).unwrap();
            let doc = roxmltree::Document::parse(&styles).unwrap();
            let list = doc.root_element().children().find(|n| n.has_tag_name("dxfs")).unwrap();
            styles.replace_range(list.range(), original);
            let doc = roxmltree::Document::parse(&styles).unwrap();
            let xf = doc.root_element().children().find(|n| n.has_tag_name("cellXfs")).unwrap()
                .children().find(|n| n.has_tag_name("xf")).unwrap();
            let styles = crate::patch::append_to_node(&styles, xf, r#"<extLst><ext uri="test"/></extLst>"#).unwrap();
            crate::fixups::write_parts(&path, &[("xl/styles.xml".into(), styles.into_bytes())]).unwrap();

            let mut wb = load(&path).unwrap();
            let sh = &mut wb.sheets[0];
            assert_eq!(sh.cf.dxfs.len(), count);
            sh.cf.dxfs.push(crate::cf::Dxf { fill: Some([11, 22, 33]), ..Default::default() });
            sh.cf.blocks.push(crate::cf::CfBlock {
                ranges: vec![(0, 0, 1, 0)],
                rules: vec![crate::cf::CfRule {
                    kind: crate::cf::CfKind::CellIs {
                        op: crate::cf::CfOp::Greater, a: "1".into(), b: String::new(), dxf: count,
                    },
                    stop: false,
                    priority: 1,
                }],
                pivot: false,
            });
            sh.cf_dirty = true;
            save_atomic(&path, &wb).unwrap();

            let styles = String::from_utf8(read_part(&path, "xl/styles.xml").unwrap()).unwrap();
            let doc = roxmltree::Document::parse(&styles).unwrap();
            let lists: Vec<_> = doc.descendants().filter(|n| n.has_tag_name("dxfs")).collect();
            assert_eq!(lists.len(), 1);
            assert_eq!(lists[0].parent(), Some(doc.root_element()));
            assert_eq!(lists[0].attribute("count").unwrap().parse::<usize>().unwrap(), count + 1);
            assert!(doc.descendants().any(|n| n.has_tag_name("extLst")
                && n.parent().is_some_and(|p| p.has_tag_name("xf"))));
            let reopened = load(&path).unwrap();
            let cf = &reopened.sheets[0].cf;
            assert_eq!(cf.dxfs, wb.sheets[0].cf.dxfs);
            assert_eq!(cf.blocks[0].rules[0].kind.dxf_id(), Some(count));
        }
    }

    #[test]
    fn preexisting_dxfs_survive_when_sheet_without_cf_blocks_adds_new_cf_rule() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("preexisting-dxf.xlsx");
        let mut wb0 = Workbook::new_blank();
        wb0.sheets[0].set(0, 0, Cell { value: Value::Number(10.0), formula: None });
        wb0.sheets[0].set(1, 0, Cell { value: Value::Number(50.0), formula: None });
        save(&path, &wb0).unwrap();

        // Inject a pre-existing <dxfs count="1"> in xl/styles.xml while leaving zero standard
        // <conditionalFormatting> blocks on Sheet1 (e.g., referenced by x14 CF or AutoFilter).
        let styles_xml = String::from_utf8(read_part(&path, "xl/styles.xml").unwrap()).unwrap();
        let orig_dxf = crate::cf::Dxf {
            fill: Some([17, 34, 51]),
            color: Some([200, 210, 220]),
            bold: true,
            ..Default::default()
        };
        let patched_styles = crate::patch::replace_dxfs(&styles_xml, &[orig_dxf.clone()]);
        crate::fixups::write_parts(
            &path,
            &[("xl/styles.xml".into(), patched_styles.into_bytes())],
        )
        .unwrap();

        // Load (disk path and memory path): Sheet1 has no cf.blocks, yet must retain original dxfs.
        let (mut loaded, diag) = load_diag(&path).unwrap();
        assert!(diag.is_complete());
        assert!(loaded.sheets[0].cf.blocks.is_empty());
        assert_eq!(loaded.sheets[0].cf.dxfs.len(), 1);
        assert_eq!(loaded.sheets[0].cf.dxfs[0].fill, Some([17, 34, 51]));

        let bytes = std::fs::read(&path).unwrap();
        let (mem_loaded, mem_diag) = try_load_ooxml_from_memory(&path, &bytes, None)
            .unwrap()
            .unwrap();
        assert!(mem_diag.is_complete());
        assert_eq!(mem_loaded.sheets[0].cf.dxfs.len(), 1);
        assert_eq!(mem_loaded.sheets[0].cf.dxfs[0].fill, Some([17, 34, 51]));

        // Add one new CF rule referencing a new dxf (index 1) and save.
        let new_dxf = crate::cf::Dxf {
            fill: Some([255, 0, 0]),
            ..Default::default()
        };
        let new_idx = loaded.sheets[0].cf.dxfs.len();
        loaded.sheets[0].cf.dxfs.push(new_dxf);
        loaded.sheets[0].cf.blocks.push(crate::cf::CfBlock {
            ranges: vec![(0, 0, 1, 0)],
            rules: vec![crate::cf::CfRule {
                kind: crate::cf::CfKind::CellIs {
                    op: crate::cf::CfOp::Greater,
                    a: "20".into(),
                    b: String::new(),
                    dxf: new_idx,
                },
                stop: false,
                priority: 1,
            }],
            pivot: false,
        });
        loaded.sheets[0].cf_dirty = true;

        let out_path = dir.path().join("preexisting-dxf-out.xlsx");
        save_atomic_with_receipt(&out_path, &loaded).unwrap();

        let (back, diag2) = load_diag(&out_path).unwrap();
        assert!(diag2.is_complete());
        assert_eq!(
            back.sheets[0].cf.dxfs.len(),
            2,
            "original pre-existing dxf must be preserved alongside newly added CF dxf"
        );
        assert_eq!(back.sheets[0].cf.dxfs[0].fill, Some([17, 34, 51]));
        assert_eq!(back.sheets[0].cf.dxfs[0].color, Some([200, 210, 220]));
        assert_eq!(back.sheets[0].cf.dxfs[1].fill, Some([255, 0, 0]));
    }

    #[test]
    fn encrypted_in_place_save_preserves_integrity_and_rejects_external_edit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("encrypted_in_place.xlsx");
        let password = "secret-password-42";

        let mut wb = Workbook::new_blank();
        for r in 0..200u32 {
            wb.sheets[0].set(r, 0, Cell { value: Value::Number(r as f64), formula: None });
            wb.sheets[0].set(r, 1, Cell { value: Value::Text(format!("row-{r}").into()), formula: None });
        }
        wb.encryption = Some(crate::crypto::EncryptionSettings::new(password));

        // 1. Initial save-as -> encrypted CFB package.
        let r1 = save_atomic_with_receipt(&path, &wb).unwrap();
        r1.adopt_document(&mut wb, &path, true);
        assert_eq!(Some(binary::native::digest(&path).unwrap()), r1.package_revision.as_ref().unwrap().wait_digest());

        // 2. Reopen encrypted file, edit, and perform two consecutive in-place saves.
        let mut opened = load_with_password(&path, password).unwrap();
        assert_eq!(opened.sheets[0].value(42, 0), Value::Number(42.0));
        opened.sheets[0].set(42, 0, Cell { value: Value::Number(4242.0), formula: None });
        let r2 = save_atomic_with_receipt(&path, &opened).unwrap();
        r2.adopt_document(&mut opened, &path, true);
        assert_eq!(Some(binary::native::digest(&path).unwrap()), r2.package_revision.as_ref().unwrap().wait_digest());

        opened.sheets[0].set(99, 1, Cell { value: Value::Text("updated-99".into()), formula: None });
        let r3 = save_atomic_with_receipt(&path, &opened).unwrap();
        r3.adopt_document(&mut opened, &path, true);
        assert_eq!(Some(binary::native::digest(&path).unwrap()), r3.package_revision.as_ref().unwrap().wait_digest());

        let verified = load_with_password(&path, password).unwrap();
        assert_eq!(verified.sheets[0].value(42, 0), Value::Number(4242.0));
        assert_eq!(verified.sheets[0].value(99, 1), Value::Text("updated-99".into()));
        assert_eq!(verified.sheets[0].value(0, 1), Value::Text("row-0".into()));

        // 3. External edit to the encrypted file must be rejected without overwriting disk bytes.
        let mut external = load_with_password(&path, password).unwrap();
        external.sheets[0].set(0, 0, Cell { value: Value::Number(999.0), formula: None });
        save_atomic_with_receipt(&path, &external).unwrap();
        let disk_after_external = std::fs::read(&path).unwrap();

        opened.sheets[0].set(1, 0, Cell { value: Value::Number(111.0), formula: None });
        assert!(
            save_atomic_with_receipt(&path, &opened).is_err(),
            "in-place encrypted save must detect external file replacement"
        );
        assert_eq!(std::fs::read(&path).unwrap(), disk_after_external);
    }

    #[test]
    fn biff8_save_receipt_keeps_post_snapshot_metadata_and_style_edits_dirty() {
        let mut live = Workbook::new_blank();
        live.biff8_source = Some([0x11; 32]);
        live.names.push(("Rate".into(), None, "0.1".into()));
        live.names_dirty = true;

        let s1 = live.styles.intern(crate::style::CellStyle {
            bold: true,
            ..Default::default()
        });
        let s2 = live.styles.intern(crate::style::CellStyle {
            italic: true,
            ..Default::default()
        });
        {
            let sh = &mut live.sheets[0];
            sh.dv.push(crate::dv::DataValidation {
                ranges: vec![(0, 0, 5, 0)],
                kind: crate::dv::DvKind::Whole,
                op: crate::dv::DvOp::Between,
                f1: "1".into(),
                f2: "10".into(),
                ..Default::default()
            });
            sh.dv_dirty = true;
            sh.cf.blocks.push(crate::cf::CfBlock {
                ranges: vec![(0, 1, 5, 1)],
                rules: Vec::new(),
                pivot: false,
            });
            sh.cf_dirty = true;
            sh.freeze = Some((1, 0));
            sh.freeze_dirty = true;
            sh.set_style(2, 3, s1);
            sh.set_style(2, 4, s1);
            sh.style_edits.insert(crate::model::CellRef { row: 2, col: 3 });
            sh.style_edits.insert(crate::model::CellRef { row: 2, col: 4 });
            sh.styles_dirty = true;
        }

        // Capture receipt as if `save_atomic_model` committed this snapshot.
        let receipt = SaveReceipt {
            biff8_source: Some([0x22; 32]),
            biff8_committed_row_ops: live.biff8_row_ops.clone(),
            biff8_committed_pivot_shifts: live.pivot_shifts.clone(),
            biff8_committed_names: live
                .names_dirty
                .then(|| (live.names.clone(), live.hidden_names.clone())),
            biff8_committed_sheet_dirty: live
                .sheets
                .iter()
                .map(|sh| (sh.identity, Biff8SheetDirtySnapshot::capture(sh)))
                .collect(),
            ..Default::default()
        };

        // Simulate async save starting (live.dirty cleared), followed by post-snapshot mutations
        // on `names`, `dv`, and cell `(2, 3)`'s style — while `cf`, `freeze`, and `(2, 4)` stay unchanged.
        live.dirty = false;
        live.names[0].2 = "0.2".into();
        live.sheets[0].dv[0].f2 = "99".into();
        live.sheets[0].set_style(2, 3, s2);
        live.sheets[0]
            .style_edits
            .insert(crate::model::CellRef { row: 2, col: 3 });

        receipt.apply_to(&mut live);

        assert!(live.dirty, "post-snapshot metadata edits must keep wb.dirty = true");
        assert!(live.names_dirty, "post-snapshot wb.names edit must keep names_dirty = true");
        assert!(live.sheets[0].dv_dirty, "post-snapshot dv edit must keep dv_dirty = true");
        assert!(
            live.sheets[0].styles_dirty,
            "post-snapshot cell style edit must keep styles_dirty = true"
        );
        assert!(
            live.sheets[0]
                .style_edits
                .contains(&crate::model::CellRef { row: 2, col: 3 }),
            "same-cell post-snapshot style edit must stay in style_edits"
        );
        assert!(
            !live.sheets[0]
                .style_edits
                .contains(&crate::model::CellRef { row: 2, col: 4 }),
            "unchanged committed cell style edit must be retired from style_edits"
        );
        assert!(!live.sheets[0].cf_dirty, "unchanged cf_dirty must be cleared");
        assert!(!live.sheets[0].freeze_dirty, "unchanged freeze_dirty must be cleared");
    }

    #[test]
    fn ooxml_adopt_clears_all_17_metadata_flags_and_preserves_fast_baselines_across_saves() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("meta-fast-baselines.xlsx");

        // Create and load a 2-sheet canonical workbook with Sheet1 >= 1 MiB XML so `load()`
        // exercises the real streaming loader and populates both `clean_shell` and `non_canonical_xfs`.
        let mut init = Workbook::new_blank();
        init.sheets.push(Sheet::new("Sheet2"));
        for row in 0..8 {
            init.sheets[0].set(
                row,
                0,
                Cell {
                    value: Value::Number((row + 1) as f64),
                    formula: None,
                },
            );
            init.sheets[0].set(
                row,
                1,
                Cell {
                    value: Value::text(format!("Item{row}")),
                    formula: None,
                },
            );
        }
        for row in 10..6_500 {
            for col in 0..6 {
                init.sheets[0].set(
                    row,
                    col,
                    Cell {
                        value: Value::Number((row * 10 + col) as f64),
                        formula: None,
                    },
                );
            }
        }
        init.sheets[0].set(0, 5, Cell { value: Value::text("ColA"), formula: None });
        init.sheets[0].set(0, 6, Cell { value: Value::text("ColB"), formula: None });
        init.sheets[0].set(1, 5, Cell { value: Value::Number(10.0), formula: None });
        init.sheets[0].set(1, 6, Cell { value: Value::Number(20.0), formula: None });
        init.sheets[1].set(0, 0, Cell { value: Value::Number(42.0), formula: None });
        save_atomic(&path, &init).unwrap();

        let mut wb = load(&path).unwrap();
        let s1_part = wb.sheets[0].source_part.clone().unwrap();
        let s2_part = wb.sheets[1].source_part.clone().unwrap();
        assert!(
            wb.sheets[0]
                .source_cells
                .as_ref()
                .and_then(|s| s.clean_shell())
                .is_some(),
            "loaded canonical sheet must have clean_shell"
        );
        assert!(
            wb.sheets[0]
                .source_cells
                .as_ref()
                .and_then(|s| s.non_canonical_xfs())
                .is_some(),
            "loaded canonical sheet must have non_canonical_xfs"
        );
        assert!(collect_trusted_signatures(&wb).contains_key(&s1_part));
        assert!(collect_trusted_signatures(&wb).contains_key(&s2_part));

        // 1. Consecutive saves editing styles -> layout/col widths -> merges -> filters -> CF/DV -> tables & names.
        let base_sid = wb.sheets[0].style_of(0, 0);
        let mut bold_style = wb.styles.get(base_sid).clone();
        bold_style.bold = true;
        let bold_sid = wb.styles.intern_derived(base_sid, bold_style);
        wb.sheets[0].set_style(0, 0, bold_sid);
        let r = save_atomic_with_receipt(&path, &wb).unwrap();
        assert!(r.used_cell_delta, "single cell bold edit must take delta fast path");
        r.adopt_document(&mut wb, &path, true);
        assert!(!wb.sheets[0].styles_dirty && wb.sheets[0].style_edits.is_empty() && !wb.sheets[0].edited);
        assert!(
            wb.sheets[0].source_cells.as_ref().and_then(|s| s.clean_shell()).is_some(),
            "style edit must preserve clean_shell"
        );
        assert!(
            wb.sheets[0].source_cells.as_ref().and_then(|s| s.non_canonical_xfs()).is_some(),
            "delta cell-style edit must preserve non_canonical_xfs"
        );
        assert!(collect_trusted_signatures(&wb).contains_key(&s1_part));

        // 2. Layout / column width edit.
        wb.sheets[0].cols.set(0, 180.0);
        wb.sheets[0].layout_dirty = true;
        let r = save_atomic_with_receipt(&path, &wb).unwrap();
        r.adopt_document(&mut wb, &path, true);
        assert!(!wb.sheets[0].layout_dirty, "layout_dirty must be cleared");
        assert!(
            wb.sheets[0]
                .source_cells
                .as_ref()
                .and_then(|s| s.clean_shell())
                .is_some_and(|sh| sh.contains("<cols>")),
            "layout edit must refresh clean_shell with updated <cols>"
        );
        assert!(
            wb.sheets[0].source_cells.as_ref().and_then(|s| s.non_canonical_xfs()).is_some(),
            "layout edit must preserve non_canonical_xfs"
        );
        assert!(collect_trusted_signatures(&wb).contains_key(&s1_part));

        // 3. Merges edit.
        wb.sheets[0].merges.push((2, 2, 3, 3));
        wb.sheets[0].merges_dirty = true;
        let r = save_atomic_with_receipt(&path, &wb).unwrap();
        r.adopt_document(&mut wb, &path, true);
        assert!(!wb.sheets[0].merges_dirty, "merges_dirty must be cleared");
        assert!(
            wb.sheets[0]
                .source_cells
                .as_ref()
                .and_then(|s| s.clean_shell())
                .is_some_and(|sh| sh.contains("mergeCells")),
            "merges edit must refresh clean_shell with <mergeCells>"
        );
        assert!(wb.sheets[0].source_cells.as_ref().and_then(|s| s.non_canonical_xfs()).is_some());
        assert!(collect_trusted_signatures(&wb).contains_key(&s1_part));

        // 4. Filter + freeze + page edit.
        wb.sheets[0].filter = Some(crate::sort_filter::Filter::new(0, 0, 7, 1));
        wb.sheets[0].filter_dirty = true;
        wb.sheets[0].freeze = Some((1, 0));
        wb.sheets[0].freeze_dirty = true;
        wb.sheets[0].page.landscape = true;
        wb.sheets[0].page_dirty = true;
        let r = save_atomic_with_receipt(&path, &wb).unwrap();
        r.adopt_document(&mut wb, &path, true);
        assert!(!wb.sheets[0].filter_dirty && !wb.sheets[0].freeze_dirty && !wb.sheets[0].page_dirty);
        assert!(
            wb.sheets[0]
                .source_cells
                .as_ref()
                .and_then(|s| s.clean_shell())
                .is_some_and(|sh| sh.contains("autoFilter")),
            "filter edit must refresh clean_shell with <autoFilter>"
        );
        assert!(wb.sheets[0].source_cells.as_ref().and_then(|s| s.non_canonical_xfs()).is_some());
        assert!(collect_trusted_signatures(&wb).contains_key(&s1_part));

        // 5. CF + DV edit (including a DXF that modifies xl/styles.xml without touching cellXfs).
        wb.sheets[0].cf.dxfs.push(crate::cf::Dxf {
            bold: true,
            ..Default::default()
        });
        wb.sheets[0].cf.blocks.push(crate::cf::CfBlock {
            ranges: vec![(0, 0, 7, 0)],
            rules: vec![crate::cf::CfRule {
                kind: crate::cf::CfKind::CellIs {
                    op: crate::cf::CfOp::Greater,
                    a: "3".into(),
                    b: String::new(),
                    dxf: 0,
                },
                stop: false,
                priority: 1,
            }],
            pivot: false,
        });
        wb.sheets[0].cf_dirty = true;
        wb.sheets[0].dv.push(crate::dv::DataValidation {
            ranges: vec![(0, 0, 7, 0)],
            kind: crate::dv::DvKind::Whole,
            op: crate::dv::DvOp::Between,
            f1: "1".into(),
            f2: "100".into(),
            ..Default::default()
        });
        wb.sheets[0].dv_dirty = true;
        let r = save_atomic_with_receipt(&path, &wb).unwrap();
        r.adopt_document(&mut wb, &path, true);
        assert!(!wb.sheets[0].cf_dirty && !wb.sheets[0].dv_dirty);
        assert!(
            wb.sheets[0]
                .source_cells
                .as_ref()
                .and_then(|s| s.clean_shell())
                .is_some_and(|sh| sh.contains("conditionalFormatting") && sh.contains("dataValidations")),
            "CF/DV edit must refresh clean_shell with CF and DV XML"
        );
        assert!(
            wb.sheets[0].source_cells.as_ref().and_then(|s| s.non_canonical_xfs()).is_some(),
            "CF DXF append must preserve non_canonical_xfs"
        );
        assert!(collect_trusted_signatures(&wb).contains_key(&s1_part));

        // 6. Tables + all remaining 17 metadata dirty flags + workbook protection/names.
        wb.sheets[0].tables.push(crate::table::Table {
            name: "SalesTable".into(),
            display: "SalesTable".into(),
            range: (0, 5, 1, 6),
            columns: vec!["ColA".into(), "ColB".into()],
            column_ids: vec![1, 2],
            ..Default::default()
        });
        wb.sheets[0].tables_dirty = true;
        wb.sheets[0].hyperlinks.insert(
            (0, 1),
            crate::hyperlinks::Hyperlink {
                target: "https://example.com".into(),
                external: true,
                ..Default::default()
            },
        );
        wb.sheets[0].hyperlinks_dirty = true;
        wb.sheets[0].threads.insert(
            crate::model::CellRef::new(1, 1),
            crate::notes::ThreadedComment {
                r: 1,
                c: 1,
                resolved: false,
                entries: vec![crate::notes::ThreadEntry {
                    id: crate::notes::new_ooxml_guid(),
                    author: "Alice".into(),
                    timestamp: "2026-01-01T00:00:00Z".into(),
                    text: "Check value".into(),
                }],
            },
        );
        wb.sheets[0].threads_dirty = true;
        // Minimal valid 1x1 PNG bytes for picture save roundtrip.
        const PNG_1X1: &[u8] = &[
            0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H',
            b'D', b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00,
            0x00, 0x90, 0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, b'I', b'D', b'A', b'T', 0x08,
            0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D,
            0xB0, 0x00, 0x00, 0x00, 0x00, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82,
        ];
        wb.sheets[0].pictures.push(crate::pic::Picture {
            rect: (4, 4, 5, 5),
            data: Some(std::sync::Arc::new(PNG_1X1.to_vec())),
            ext: "png".into(),
            name: "Pic1".into(),
            ..Default::default()
        });
        wb.sheets[0].pictures_dirty = true;
        wb.sheets[0].textboxes.push(crate::textbox::TextBox {
            id: 10,
            name: "Box1".into(),
            from: (4, 0, 6, 0),
            to: (6, 0, 8, 0),
            text: "Summary".into(),
            ..Default::default()
        });
        wb.sheets[0].textboxes_dirty = true;
        wb.sheets[0].foreign_anchors_dirty = true;
        wb.sheets[0].sparklines.push(crate::sparkline::Sparkline {
            r: 0,
            c: 3,
            rect: (0, 0, 7, 0),
            ..Default::default()
        });
        wb.sheets[0].sparklines_dirty = true;
        wb.sheets[0].protection = Some(crate::protection::SheetProtection::new_with_password(""));
        wb.sheets[0].protect_dirty = true;
        wb.sheets[0]
            .protected_ranges
            .push(crate::protection::ProtectedRange::new(
                "EditableArea",
                vec![(0, 0, 7, 1)],
                "",
            ));
        wb.sheets[0].protected_ranges_dirty = true;
        wb.sheets[0].zoom_scale = 120;
        wb.sheets[0].show_gridlines = false;
        wb.sheets[0].view_dirty = true;
        wb.sheets[0].tab_color = Some([0x11, 0x22, 0x33]);
        wb.sheets[0].tab_color_dirty = true;
        wb.sheets[0].outline_summary_below = false;
        wb.sheets[0].outline_pr_dirty = true;
        let mut sc = crate::scenarios::Scenario::new("BaseCase");
        sc.cells.push(((0, 0), "10".into()));
        wb.sheets[0].scenarios.push(sc);
        wb.sheets[0].scenarios_dirty = true;
        wb.sheets[0].ignored_errors.insert((0, 0));
        wb.sheets[0].ignored_errors_dirty = true;
        wb.sheets[1].set_visibility(crate::model::SheetVisibility::Hidden);
        assert!(wb.sheets[1].hidden_dirty);
        wb.names.push(("TaxRate".into(), None, "0.13".into()));
        wb.names_dirty = true;
        wb.protection = Some(crate::protection::WorkbookProtection::new_with_password(
            "", true, false,
        ));
        wb.protection_dirty = true;

        let r = save_atomic_with_receipt(&path, &wb).unwrap();
        r.adopt_document(&mut wb, &path, true);

        let sh0 = &wb.sheets[0];
        assert!(!sh0.layout_dirty, "layout_dirty leaked");
        assert!(!sh0.tables_dirty, "tables_dirty leaked");
        assert!(!sh0.hyperlinks_dirty, "hyperlinks_dirty leaked");
        assert!(!sh0.threads_dirty, "threads_dirty leaked");
        assert!(!sh0.pictures_dirty, "pictures_dirty leaked");
        assert!(!sh0.textboxes_dirty, "textboxes_dirty leaked");
        assert!(!sh0.foreign_anchors_dirty, "foreign_anchors_dirty leaked");
        assert!(!sh0.sparklines_dirty, "sparklines_dirty leaked");
        assert!(!sh0.protect_dirty, "protect_dirty leaked");
        assert!(!sh0.protected_ranges_dirty, "protected_ranges_dirty leaked");
        assert!(!sh0.view_dirty, "view_dirty leaked");
        assert!(!sh0.tab_color_dirty, "tab_color_dirty leaked");
        assert!(!sh0.outline_pr_dirty, "outline_pr_dirty leaked");
        assert!(!sh0.scenarios_dirty, "scenarios_dirty leaked");
        assert!(!sh0.ignored_errors_dirty, "ignored_errors_dirty leaked");
        assert!(!wb.sheets[1].hidden_dirty, "hidden_dirty leaked");
        assert!(!wb.names_dirty, "wb.names_dirty leaked");
        assert!(!wb.protection_dirty, "wb.protection_dirty leaked");
        assert!(!sh0.has_pending_sheet_metadata(), "Sheet1 must have zero pending metadata flags");
        assert!(
            !wb.sheets[1].has_pending_sheet_metadata(),
            "Sheet2 must have zero pending metadata flags"
        );
        assert!(
            sh0.source_cells.as_ref().and_then(|s| s.clean_shell()).is_some(),
            "clean_shell must remain available after all metadata saves"
        );
        assert!(
            sh0.source_cells
                .as_ref()
                .and_then(|s| s.non_canonical_xfs())
                .is_some(),
            "non_canonical_xfs must remain available after metadata saves"
        );
        let trusted = collect_trusted_signatures(&wb);
        assert!(
            trusted.contains_key(&s1_part) && trusted.contains_key(&s2_part),
            "both sheets must qualify for trusted_signatures once all dirty flags clear"
        );

        // 7. Subsequent edit to Sheet2 alone must NOT re-serialize Sheet1's worksheet XML bytes.
        let s1_bytes_before = read_part(&path, &s1_part).unwrap();
        wb.sheets[1].set(0, 0, Cell { value: Value::Number(99.0), formula: None });
        let r_next = save_atomic_with_receipt(&path, &wb).unwrap();
        assert!(r_next.used_cell_delta, "subsequent Sheet2 edit must stay on delta fast path");
        r_next.adopt_document(&mut wb, &path, true);
        assert_eq!(
            read_part(&path, &s1_part).unwrap(),
            s1_bytes_before,
            "untouched Sheet1 must be raw-copied verbatim without re-serialization"
        );

        // Reload and verify every single persisted edit roundtripped cleanly.
        let reopened = load(&path).unwrap();
        assert_eq!(reopened.sheets[1].value(0, 0), Value::Number(99.0));
        assert!(reopened.sheets[1].hidden);
        assert!(reopened.names.iter().any(|(n, _, f)| n == "TaxRate" && f == "0.13"));
        assert!(reopened.protection.as_ref().is_some_and(|p| p.lock_structure));
        assert_eq!(reopened.sheets[0].merges.as_slice(), &[(2, 2, 3, 3)]);
        assert_eq!(reopened.sheets[0].freeze, Some((1, 0)));
        assert!(reopened.sheets[0].filter.is_some());
        assert!(!reopened.sheets[0].cf.blocks.is_empty());
        assert!(!reopened.sheets[0].dv.is_empty());
        assert_eq!(reopened.sheets[0].tables.len(), 1);
        assert_eq!(reopened.sheets[0].zoom_scale, 120);
        assert!(!reopened.sheets[0].show_gridlines);
        assert_eq!(reopened.sheets[0].tab_color, Some([0x11, 0x22, 0x33]));
        assert!(!reopened.sheets[0].outline_summary_below);
        assert!(reopened.sheets[0].protection.is_some());
        assert_eq!(reopened.sheets[0].protected_ranges.len(), 1);
        assert_eq!(reopened.sheets[0].sparklines.len(), 1);
        assert_eq!(reopened.sheets[0].hyperlinks.len(), 1);
        assert_eq!(reopened.sheets[0].threads.len(), 1);
        assert_eq!(reopened.sheets[0].pictures.len(), 1);
        assert_eq!(reopened.sheets[0].textboxes.len(), 1);
        assert_eq!(reopened.sheets[0].scenarios.len(), 1);
        assert!(reopened.sheets[0].ignored_errors.contains(&(0, 0)));
    }

    #[test]
    fn ooxml_multi_sheet_concurrent_save_clears_sheet1_while_preserving_sheet2_edits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("multi-sheet-concurrent.xlsx");

        let mut init = Workbook::new_blank();
        init.sheets.push(Sheet::new("Sheet2"));
        init.sheets[0].set(0, 0, Cell { value: Value::Number(1.0), formula: None });
        init.sheets[0].set(0, 1, Cell { value: Value::text("remove_me"), formula: None });
        init.sheets[1].set(0, 0, Cell { value: Value::Number(10.0), formula: None });
        save_atomic(&path, &init).unwrap();

        let mut live = load(&path).unwrap();
        let s1_part = live.sheets[0].source_part.clone().unwrap();
        let s2_part = live.sheets[1].source_part.clone().unwrap();
        // Attach a verified clean_shell on Sheet1 to assert preservation across concurrent saves
        // without needing a >1 MiB fixture for this fast multi-sheet concurrency test.
        if let Some(src) = live.sheets[0].source_cells.as_mut() {
            let shell = format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
                 <worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\">\
                 <dimension ref=\"A1:B1\"/><sheetData/></worksheet>"
            );
            src.set_clean_fast_meta(
                Some(std::sync::Arc::from(shell)),
                None,
                Some(std::sync::Arc::new(crate::store::CellStyles::default())),
            );
        }

        // Pre-snapshot edits on Sheet1 + workbook defined names.
        let s_bold = live.styles.intern(crate::style::CellStyle {
            bold: true,
            ..Default::default()
        });
        live.sheets[0].set(0, 0, Cell { value: Value::Number(2.0), formula: None });
        live.sheets[0].remove(0, 1);
        live.sheets[0].set_style(0, 0, s_bold);
        live.sheets[0].cols.set(0, 150.0);
        live.sheets[0].layout_dirty = true;
        live.sheets[0].merges.push((1, 0, 1, 1));
        live.sheets[0].merges_dirty = true;
        live.sheets[0].cf.blocks.push(crate::cf::CfBlock {
            ranges: vec![(0, 0, 0, 0)],
            rules: Vec::new(),
            pivot: false,
        });
        live.sheets[0].cf_dirty = true;
        live.names.push(("Margin".into(), None, "0.2".into()));
        live.names_dirty = true;

        // Clone snapshot for background save and clear `live.dirty`.
        let snapshot = live.clone();
        live.dirty = false;

        // Concurrent post-snapshot edits hit Sheet2 while Sheet1's save is in flight.
        let s_italic = live.styles.intern(crate::style::CellStyle {
            italic: true,
            ..Default::default()
        });
        live.sheets[1].set(0, 0, Cell { value: Value::Number(999.0), formula: None });
        live.sheets[1].set_style(0, 0, s_italic);
        live.sheets[1].cols.set(0, 200.0);
        live.sheets[1].layout_dirty = true;
        live.dirty = true;

        let (receipt, _) = save_snapshot_with_receipt(&path, snapshot).unwrap();
        receipt.adopt_document(&mut live, &path, true);

        // Sheet1 must be completely clean despite `live.dirty == true` from Sheet2!
        let sh1 = &live.sheets[0];
        assert!(!sh1.edited, "Sheet1 edited must clear independently of Sheet2");
        assert!(sh1.cleared.is_empty(), "Sheet1 cleared journal must be pruned");
        assert!(sh1.style_edits.is_empty(), "Sheet1 style_edits must be pruned");
        assert!(!sh1.styles_dirty, "Sheet1 styles_dirty must clear");
        assert!(!sh1.layout_dirty, "Sheet1 layout_dirty must clear");
        assert!(!sh1.merges_dirty, "Sheet1 merges_dirty must clear");
        assert!(!sh1.cf_dirty, "Sheet1 cf_dirty must clear");
        assert!(!sh1.has_pending_sheet_metadata(), "Sheet1 must have no pending metadata");
        assert!(
            sh1.source_cells.as_ref().and_then(|s| s.clean_shell()).is_some(),
            "Sheet1 clean_shell must be preserved"
        );
        assert!(!live.names_dirty, "unchanged wb.names_dirty must clear");

        // Sheet2's concurrent edits must remain dirty and intact.
        let sh2 = &live.sheets[1];
        assert!(live.dirty, "wb.dirty must stay true for Sheet2's concurrent edit");
        assert!(sh2.edited, "Sheet2 edited must stay true");
        assert!(sh2.styles_dirty, "Sheet2 styles_dirty must stay true");
        assert!(sh2.style_edits.contains(&crate::model::CellRef::new(0, 0)));
        assert!(sh2.layout_dirty, "Sheet2 layout_dirty must stay true");
        let trusted = collect_trusted_signatures(&live);
        assert!(trusted.contains_key(&s1_part), "Sheet1 must be trusted on next save");
        assert!(!trusted.contains_key(&s2_part), "Sheet2 must NOT be trusted while dirty");

        // Next save persists Sheet2's concurrent edits without touching Sheet1.
        let s1_bytes_before = read_part(&path, &s1_part).unwrap();
        let r2 = save_atomic_with_receipt(&path, &live).unwrap();
        r2.adopt_document(&mut live, &path, true);
        assert_eq!(read_part(&path, &s1_part).unwrap(), s1_bytes_before);
        let reopened = load(&path).unwrap();
        assert_eq!(reopened.sheets[0].value(0, 0), Value::Number(2.0));
        assert!(reopened.sheets[0].get(0, 1).is_none());
        assert_eq!(reopened.sheets[1].value(0, 0), Value::Number(999.0));
        assert!(reopened.styles.get(reopened.sheets[1].style_of(0, 0)).italic);
        assert!((reopened.sheets[1].cols.size(0) - 200.0).abs() < 1.5);
    }

    #[test]
    fn ooxml_same_sheet_concurrent_save_preserves_post_snapshot_edits_and_prunes_journals() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("same-sheet-concurrent.xlsx");

        let mut init = Workbook::new_blank();
        let sh = &mut init.sheets[0];
        sh.set(0, 0, Cell { value: Value::text("keep"), formula: None });
        sh.set(0, 1, Cell { value: Value::text("del_before"), formula: None });
        sh.set(0, 2, Cell { value: Value::text("del_after"), formula: None });
        sh.set(0, 3, Cell { value: Value::text("style_keep"), formula: None });
        sh.set(0, 4, Cell { value: Value::text("style_reedit"), formula: None });
        sh.set(0, 5, Cell { value: Value::text("val_edit"), formula: None });
        sh.set(0, 6, Cell { value: Value::text("remapped_occ"), formula: None });
        save_atomic(&path, &init).unwrap();

        let mut live = load(&path).unwrap();
        let s1 = live.styles.intern(crate::style::CellStyle {
            bold: true,
            ..Default::default()
        });
        let s2 = live.styles.intern(crate::style::CellStyle {
            italic: true,
            ..Default::default()
        });

        // Pre-snapshot mutations on Sheet1.
        {
            let sh = &mut live.sheets[0];
            sh.remove(0, 1); // B1 committed delete
            // Also simulate a coordinate present in `cleared` while still occupied on disk
            // (as happens after row/column remapping): G1 stays occupied in snapshot!
            sh.cleared.insert(crate::model::CellRef::new(0, 6));
            sh.set_style(0, 3, s1); // D1 committed style
            sh.set_style(0, 4, s1); // E1 committed style (will be re-edited post-snapshot)
            sh.cols.set(0, 140.0);
            sh.layout_dirty = true;
            sh.tab_color = Some([10, 20, 30]);
            sh.tab_color_dirty = true;
            sh.cf.blocks.push(crate::cf::CfBlock {
                ranges: vec![(0, 0, 0, 0)],
                rules: Vec::new(),
                pivot: false,
            });
            sh.cf_dirty = true;
            sh.dv.push(crate::dv::DataValidation {
                ranges: vec![(0, 0, 5, 0)],
                kind: crate::dv::DvKind::Whole,
                op: crate::dv::DvOp::Between,
                f1: "1".into(),
                f2: "10".into(),
                ..Default::default()
            });
            sh.dv_dirty = true;
        }
        live.names.push(("Rate".into(), None, "0.1".into()));
        live.names_dirty = true;

        let snapshot = live.clone();
        live.dirty = false;

        // Post-snapshot concurrent mutations on the SAME sheet while save is in flight.
        {
            let sh = &mut live.sheets[0];
            sh.set(
                0,
                5,
                Cell {
                    value: Value::text("post_snapshot_val"),
                    formula: None,
                },
            );
            sh.remove(0, 2); // C1 post-snapshot delete
            sh.remove(0, 6); // G1 post-snapshot delete of a cell that was occupied in snapshot!
            sh.set_style(0, 4, s2); // E1 post-snapshot style re-edit
            sh.set_style(0, 0, s2); // A1 new post-snapshot style edit
            sh.dv[0].f2 = "99".into(); // post-snapshot DV edit
            sh.freeze = Some((2, 0)); // previously clean category dirtied post-snapshot
            sh.freeze_dirty = true;
            sh.show_gridlines = false; // previously clean view category dirtied post-snapshot
            sh.view_dirty = true;
        }
        live.names[0].2 = "0.25".into();
        live.dirty = true;

        let (receipt, _) = save_snapshot_with_receipt(&path, snapshot).unwrap();
        // Adopt even with `calculation_matches = false` to cover concurrent recalc fallback too.
        receipt.adopt_document(&mut live, &path, false);

        let sh = &live.sheets[0];
        assert!(live.dirty, "post-snapshot edits must keep wb.dirty = true");
        assert!(live.names_dirty, "post-snapshot wb.names edit must keep names_dirty = true");
        assert!(sh.edited, "post-snapshot cell edit must keep edited = true");
        assert!(
            !sh.cleared.contains(&crate::model::CellRef::new(0, 1)),
            "committed B1 deletion must be pruned from cleared even when cell_version changed"
        );
        assert!(
            sh.cleared.contains(&crate::model::CellRef::new(0, 2)),
            "post-snapshot C1 deletion must be preserved in cleared"
        );
        assert!(
            sh.cleared.contains(&crate::model::CellRef::new(0, 6)),
            "post-snapshot G1 deletion (occupied in saved snapshot) must NOT be pruned"
        );
        assert!(sh.styles_dirty, "post-snapshot style edits must keep styles_dirty = true");
        assert!(
            !sh.style_edits.contains(&crate::model::CellRef::new(0, 3)),
            "committed D1 style edit must be pruned from style_edits"
        );
        assert!(
            sh.style_edits.contains(&crate::model::CellRef::new(0, 4)),
            "re-edited E1 style must stay in style_edits"
        );
        assert!(
            sh.style_edits.contains(&crate::model::CellRef::new(0, 0)),
            "new post-snapshot A1 style edit must stay in style_edits"
        );
        assert!(sh.dv_dirty, "post-snapshot DV mutation must keep dv_dirty = true");
        assert!(sh.freeze_dirty, "post-snapshot freeze edit must keep freeze_dirty = true");
        assert!(sh.view_dirty, "post-snapshot view edit must keep view_dirty = true");
        assert!(!sh.layout_dirty, "unchanged layout_dirty must clear despite same-sheet cell edit");
        assert!(!sh.tab_color_dirty, "unchanged tab_color_dirty must clear");
        assert!(!sh.cf_dirty, "unchanged cf_dirty must clear");

        // Second save commits every post-snapshot edit with zero data loss and leaves sheet clean.
        live.dirty = false;
        let r2 = save_atomic_with_receipt(&path, &live).unwrap();
        r2.adopt_document(&mut live, &path, true);
        assert!(!live.dirty && !live.names_dirty);
        assert!(!live.sheets[0].edited && live.sheets[0].cleared.is_empty());
        assert!(!live.sheets[0].has_pending_sheet_metadata());

        let reopened = load(&path).unwrap();
        let rsh = &reopened.sheets[0];
        assert_eq!(rsh.value(0, 0), Value::text("keep"));
        assert!(rsh.get(0, 1).is_none(), "B1 must stay deleted");
        assert!(rsh.get(0, 2).is_none(), "C1 post-snapshot delete must persist");
        assert!(rsh.get(0, 6).is_none(), "G1 post-snapshot delete must persist");
        assert_eq!(rsh.value(0, 5), Value::text("post_snapshot_val"));
        assert!(reopened.styles.get(rsh.style_of(0, 3)).bold);
        assert!(reopened.styles.get(rsh.style_of(0, 4)).italic);
        assert!(reopened.styles.get(rsh.style_of(0, 0)).italic);
        assert_eq!(rsh.dv[0].f2, "99");
        assert_eq!(rsh.freeze, Some((2, 0)));
        assert!(!rsh.show_gridlines);
        assert_eq!(rsh.tab_color, Some([10, 20, 30]));
        assert!(reopened.names.iter().any(|(n, _, f)| n == "Rate" && f == "0.25"));
    }

    #[test]
    fn adopt_document_disposing_old_does_not_block_on_inflight_base_package_drop() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("nonblocking-drop.xlsx");
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(7.0), formula: None });
        let receipt = save_atomic_with_receipt(&target, &wb).unwrap();

        // Create two owned temp `BasePackage` dirs with blocked async writers attached to
        // `wb.package_revision` and `wb.base_package`.
        let rev_dir = dir.path().join("cellan-workbook-rev-blocked");
        let base_dir = dir.path().join("cellan-workbook-base-blocked");
        std::fs::create_dir_all(&rev_dir).unwrap();
        std::fs::create_dir_all(&base_dir).unwrap();
        let rev_file = rev_dir.join("base.xlsx");
        let base_file = base_dir.join("base.xlsx");
        std::fs::write(&rev_file, b"pending-rev").unwrap();
        std::fs::write(&base_file, b"pending-base").unwrap();

        let (rev_pkg, rev_gate) = crate::model::BasePackage::retained_temp_blocked_for_test(rev_file);
        let (base_pkg, base_gate) =
            crate::model::BasePackage::retained_temp_blocked_for_test(base_file);

        wb.package_revision.set(Some(crate::model::PackageSource::new(
            target.clone(),
            [0xAB; 32],
            true,
            rev_pkg,
        )));
        wb.base_package = Some(base_pkg);

        // Adopting the new receipt MUST return immediately without calling `BasePackage::drop`
        // or blocking on `wait_ready()` on the calling (UI) thread.
        let started = std::time::Instant::now();
        let retired = receipt.adopt_document_disposing_old(&mut wb, &target, true);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "adopt_document_disposing_old must never block on displaced BasePackage::drop"
        );
        assert!(
            !retired.is_empty(),
            "displaced PackageSource / base_package must be returned in RetiredSaveBaselines"
        );
        assert!(
            !rev_gate.is_cancelled() && !base_gate.is_cancelled(),
            "blocked BasePackage writers must not be dropped yet on the UI thread"
        );
        assert!(rev_dir.exists() && base_dir.exists());

        // Dropping `retired` on a background disposal thread triggers `cancelled` -> `wait_ready()`
        // -> temp directory cleanup without leaking.
        let disposal = std::thread::spawn(move || {
            drop(retired);
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !rev_gate.is_cancelled() {
            assert!(
                std::time::Instant::now() < deadline,
                "disposal thread did not enter package_revision BasePackage::drop"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        rev_gate.finish(false);
        while !base_gate.is_cancelled() {
            assert!(
                std::time::Instant::now() < deadline,
                "disposal thread did not enter base_package BasePackage::drop"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        base_gate.finish(false);
        disposal.join().unwrap();

        assert!(!rev_dir.exists(), "disposal thread must remove displaced package_revision temp dir");
        assert!(!base_dir.exists(), "disposal thread must remove displaced base_package temp dir");
    }

    #[test]
    fn ooxml_reconcile_non_canonical_xfs_ignores_inherited_axis_style() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("inherited-axis-ncx.xlsx");

        // Build a canonical sheet >= 1 MiB XML so real streaming `load()` populates
        // `clean_shell` and `non_canonical_xfs`, with bold row 0 and bold col 4 styles.
        let mut init = Workbook::new_blank();
        let mut bold_axis = init.styles.get(0).clone();
        bold_axis.bold = true;
        let bold_axis_sid = init.styles.intern(bold_axis);
        init.sheets[0].row_styles.insert(0, bold_axis_sid);
        init.sheets[0].col_styles.insert(4, bold_axis_sid);
        // Keep (0, 0) and (2, 4) empty initially so they load with `explicit_style_of == None`
        // while inheriting row 0 / col 4 bold axis styles.
        init.sheets[0].set(1, 0, Cell { value: Value::Number(10.0), formula: None });
        for row in 10..6_500 {
            for col in 0..6 {
                init.sheets[0].set(
                    row,
                    col,
                    Cell {
                        value: Value::Number((row * 10 + col) as f64),
                        formula: None,
                    },
                );
            }
        }
        save_atomic(&path, &init).unwrap();

        let mut wb = load(&path).unwrap();
        assert!(
            wb.sheets[0].row_styles.contains_key(&0) && wb.sheets[0].col_styles.contains_key(&4),
            "loaded sheet must retain row 0 and col 4 styles"
        );
        assert!(
            wb.sheets[0].explicit_style_of(0, 0).is_none()
                && wb.sheets[0].explicit_style_of(2, 4).is_none(),
            "initially empty cells on styled axes must have no explicit cell style"
        );
        assert!(
            wb.sheets[0]
                .source_cells
                .as_ref()
                .and_then(|s| s.non_canonical_xfs())
                .is_some(),
            "loaded canonical sheet must have non_canonical_xfs"
        );

        // Save 1: edit values on inherited-axis cells (0, 0) and (2, 4) (leaving
        // `explicit_style_of == None`) while also editing an explicit style on (1, 0)
        // so `styles_dirty = true` and `changes.styles.updates` includes the inherited cells.
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(123.0), formula: None });
        wb.sheets[0].set(2, 4, Cell { value: Value::Number(456.0), formula: None });
        let base_sid = wb.sheets[0].style_of(1, 0);
        let mut underline_style = wb.styles.get(base_sid).clone();
        underline_style.underline = true;
        let underline_sid = wb.styles.intern_derived(base_sid, underline_style);
        wb.sheets[0].set_style(1, 0, underline_sid);

        let r1 = save_atomic_with_receipt(&path, &wb).unwrap();
        assert!(r1.used_cell_delta, "Save 1 must take the delta fast path");
        r1.adopt_document(&mut wb, &path, true);

        let ncx_after_s1 = wb.sheets[0]
            .source_cells
            .as_ref()
            .and_then(|s| s.non_canonical_xfs())
            .expect("Save 1 must preserve non_canonical_xfs");
        assert!(
            ncx_after_s1.get(&crate::model::CellRef::new(0, 0)).is_none(),
            "inherited row-styled cell (0, 0) must never be recorded in non_canonical_xfs"
        );
        assert!(
            ncx_after_s1.get(&crate::model::CellRef::new(2, 4)).is_none(),
            "inherited col-styled cell (2, 4) must never be recorded in non_canonical_xfs"
        );

        // Save 2: apply a newly interned explicit style `{ italic: true, bold: false }` to both
        // cells. If Save 1 had recorded the bold axis XF in `non_canonical_xfs`, `derive_xf`
        // would diff against default style 0 and silently leak `bold = true` into the saved cells.
        let mut italic_only = wb.styles.get(0).clone();
        italic_only.bold = false;
        italic_only.italic = true;
        let italic_sid = wb.styles.intern_derived(0, italic_only);
        wb.sheets[0].set_style(0, 0, italic_sid);
        wb.sheets[0].set_style(2, 4, italic_sid);

        let r2 = save_atomic_with_receipt(&path, &wb).unwrap();
        r2.adopt_document(&mut wb, &path, true);

        // Reload from disk and confirm neither cell leaked `bold = true` from its axis style.
        let reopened = load(&path).unwrap();
        let s_row_cell = reopened.styles.get(reopened.sheets[0].style_of(0, 0));
        assert!(
            !s_row_cell.bold && s_row_cell.italic,
            "row-inherited cell (0, 0) must save exact {{bold: false, italic: true}}, got bold={} italic={}",
            s_row_cell.bold,
            s_row_cell.italic
        );
        let s_col_cell = reopened.styles.get(reopened.sheets[0].style_of(2, 4));
        assert!(
            !s_col_cell.bold && s_col_cell.italic,
            "col-inherited cell (2, 4) must save exact {{bold: false, italic: true}}, got bold={} italic={}",
            s_col_cell.bold,
            s_col_cell.italic
        );
        let s_other = reopened.styles.get(reopened.sheets[0].style_of(1, 0));
        assert!(s_other.underline, "(1, 0) explicit underline edit must persist");
        assert_eq!(reopened.sheets[0].value(0, 0), Value::Number(123.0));
        assert_eq!(reopened.sheets[0].value(2, 4), Value::Number(456.0));
    }

    #[test]
    fn pure_value_save_on_realistic_excel_skips_spurious_layout_and_manual_hidden_rewrites() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("realistic-pure-value.xlsx");

        // Build a realistic workbook containing shared strings, formulas, styles, CF, DV,
        // merges, autofilter, table, legacy note, AND manually hidden rows.
        let mut seed = Workbook::new_blank();
        let mut bold_style = seed.styles.get(0).clone();
        bold_style.bold = true;
        let bold = seed.styles.intern(bold_style);
        {
            let sh = &mut seed.sheets[0];
            sh.set(0, 0, Cell { value: Value::Text("Region".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("Amount".into()), formula: None });
            sh.set(0, 2, Cell { value: Value::Text("Double".into()), formula: None });
            sh.set_style(0, 0, bold);
            for r in 1..=20u32 {
                sh.set(
                    r,
                    0,
                    Cell {
                        value: Value::Text(if r % 2 == 0 { "East" } else { "West" }.into()),
                        formula: None,
                    },
                );
                sh.set(r, 1, Cell { value: Value::Number((r * 10) as f64), formula: None });
                sh.set(
                    r,
                    2,
                    Cell {
                        value: Value::Number((r * 20) as f64),
                        formula: Some(format!("=B{}*2", r + 1).into()),
                    },
                );
            }
            // Pad sheet >= 1 MiB XML so `load_diag` exercises the real streaming loader (`clean_shell` + `non_canonical_xfs`).
            for r in 30..6_530u32 {
                for c in 0..6u32 {
                    sh.set(r, c, Cell { value: Value::Number((r * 10 + c) as f64), formula: None });
                }
            }
            sh.merges.push((22, 0, 22, 1));
            sh.merges_dirty = true;
            sh.tables.push(crate::table::Table {
                name: "Sales".into(),
                display: "Sales".into(),
                range: (0, 0, 20, 2),
                columns: vec!["Region".into(), "Amount".into(), "Double".into()],
                header_row: true,
                ..Default::default()
            });
            sh.tables_dirty = true;
            sh.cf.dxfs.push(crate::cf::Dxf { bold: true, ..Default::default() });
            sh.cf.blocks.push(crate::cf::CfBlock {
                ranges: vec![(1, 1, 20, 1)],
                rules: vec![crate::cf::CfRule {
                    kind: crate::cf::CfKind::CellIs {
                        op: crate::cf::CfOp::Greater,
                        a: "50".into(),
                        b: String::new(),
                        dxf: 0,
                    },
                    stop: false,
                    priority: 1,
                }],
                pivot: false,
            });
            sh.cf_dirty = true;
            sh.dv.push(crate::dv::DataValidation {
                ranges: vec![(1, 1, 20, 1)],
                kind: crate::dv::DvKind::Whole,
                op: crate::dv::DvOp::Between,
                f1: "1".into(),
                f2: "10000".into(),
                ..Default::default()
            });
            sh.dv_dirty = true;
            sh.notes.insert(
                CellRef::new(1, 0),
                crate::notes::Note {
                    r: 1,
                    c: 0,
                    author: "Reviewer".into(),
                    text: "Check East total".into(),
                },
            );
            sh.notes_dirty = true;
            sh.hidden_rows_user.insert(10);
            sh.layout_dirty = true;
        }
        save_atomic(&path, &seed).unwrap();

        let part_sig = |p: &Path, name: &str| -> (u32, u64) {
            let mut z = zip::ZipArchive::new(std::fs::File::open(p).unwrap()).unwrap();
            let idx = z.index_for_name(name).unwrap();
            let raw = z.by_index_raw(idx).unwrap();
            (raw.crc32(), raw.size())
        };

        let (mut wb, diag) = load_diag(&path).unwrap();
        assert!(diag.is_complete());
        assert!(wb.sheets[0].hidden_rows_user.contains(&10));
        assert!(wb.sheets[0].source_cells.as_ref().and_then(|s| s.clean_shell()).is_some());
        assert!(wb.sheets[0].source_cells.as_ref().and_then(|s| s.non_canonical_xfs()).is_some());

        let wb_sig_before = part_sig(&path, "xl/workbook.xml");
        let styles_sig_before = part_sig(&path, "xl/styles.xml");
        let table_sig_before = part_sig(&path, "xl/tables/table1.xml");
        let comments_sig_before = part_sig(&path, "xl/comments1.xml");

        // Save 1: pure 1-cell value edit — must NOT rewrite xl/workbook.xml (no spurious manual_hidden / layout!).
        wb.sheets[0].set(1, 1, Cell { value: Value::Number(999.0), formula: None });
        let r1 = save_atomic_with_receipt(&path, &wb).unwrap();
        assert!(r1.used_cell_delta, "pure value edit must stay on delta fast path");
        r1.adopt_document(&mut wb, &path, true);
        assert_eq!(
            part_sig(&path, "xl/workbook.xml"),
            wb_sig_before,
            "pure value save must not rewrite xl/workbook.xml (spurious manual_hidden / Stage-3 rewrite)"
        );
        assert_eq!(part_sig(&path, "xl/styles.xml"), styles_sig_before);
        assert_eq!(part_sig(&path, "xl/tables/table1.xml"), table_sig_before);
        assert_eq!(part_sig(&path, "xl/comments1.xml"), comments_sig_before);
        assert!(wb.sheets[0].source_cells.as_ref().and_then(|s| s.clean_shell()).is_some());
        assert!(wb.sheets[0].source_cells.as_ref().and_then(|s| s.non_canonical_xfs()).is_some());

        // Save 2: second pure 1-cell value edit — xl/workbook.xml stays untouched across steady-state saves.
        wb.sheets[0].set(2, 1, Cell { value: Value::Number(888.0), formula: None });
        let r2 = save_atomic_with_receipt(&path, &wb).unwrap();
        assert!(r2.used_cell_delta, "Save 2 pure value edit must stay on delta fast path");
        r2.adopt_document(&mut wb, &path, true);
        assert_eq!(part_sig(&path, "xl/workbook.xml"), wb_sig_before);

        // Reload and verify full fidelity.
        let reloaded = load(&path).unwrap();
        assert_eq!(reloaded.sheets[0].value(1, 1), Value::Number(999.0));
        assert_eq!(reloaded.sheets[0].value(2, 1), Value::Number(888.0));
        assert!(reloaded.sheets[0].hidden_rows_user.contains(&10));
        assert_eq!(reloaded.sheets[0].merges, vec![(22, 0, 22, 1)]);
        assert_eq!(reloaded.sheets[0].tables.len(), 1);
        assert_eq!(reloaded.sheets[0].cf.blocks.len(), 1);
        assert_eq!(reloaded.sheets[0].dv.len(), 1);
        assert_eq!(reloaded.sheets[0].notes.len(), 1);

        // Save 3: real manual hidden row unhide MUST still be detected and persisted.
        wb.sheets[0].hidden_rows_user.remove(&10);
        wb.sheets[0].layout_dirty = true;
        let r3 = save_atomic_with_receipt(&path, &wb).unwrap();
        r3.adopt_document(&mut wb, &path, true);
        let reloaded2 = load(&path).unwrap();
        assert!(!reloaded2.sheets[0].hidden_rows_user.contains(&10));
    }

    #[test]
    fn insert_and_delete_rows_preserve_non_canonical_xfs_fold_cf_and_keep_next_bold_on_delta() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("struct-ncx-trap3b.xlsx");
        save(&path, &Workbook::new_blank()).unwrap();

        // Construct a realistic Excel stylesheet with duplicate non-canonical XFs (XF 1 & XF 2 both bold,
        // XF 3 italic for row/col axis style) plus CF & DV in sheet1.xml.
        let styles_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
<fonts count="3">
  <font><sz val="11"/><name val="Calibri"/></font>
  <font><b/><sz val="11"/><name val="Calibri"/></font>
  <font><i/><sz val="11"/><name val="Calibri"/></font>
</fonts>
<fills count="2"><fill><patternFill patternType="none"/></fill><fill><patternFill patternType="gray125"/></fill></fills>
<borders count="1"><border><left/><right/><top/><bottom/><diagonal/></border></borders>
<cellStyleXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0"/></cellStyleXfs>
<cellXfs count="4">
  <xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/>
  <xf numFmtId="0" fontId="1" fillId="0" borderId="0" xfId="0" applyFont="1"/>
  <xf numFmtId="0" fontId="1" fillId="0" borderId="0" xfId="0" applyFont="1"/>
  <xf numFmtId="0" fontId="2" fillId="0" borderId="0" xfId="0" applyFont="1"/>
</cellXfs>
<dxfs count="1"><dxf><font><b/></font></dxf></dxfs>
</styleSheet>"#;
        let mut sheet_xml = String::with_capacity(1_400_000);
        sheet_xml.push_str(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
<dimension ref="A1:C16000"/>
<cols><col min="3" max="3" width="12" style="3"/></cols>
<sheetData>
  <row r="1" s="3" customFormat="1"><c r="A1" s="1"><v>10</v></c><c r="B1" s="2"><v>20</v></c><c r="C1" s="3"><v>30</v></c></row>
  <row r="2"><c r="A2" s="2"><v>40</v></c><c r="B2"><v>50</v></c><c r="C2" s="3"><v>60</v></c></row>
  <row r="3"><c r="A3"><v>70</v></c><c r="B3"><v>80</v></c><c r="C3" s="3"><v>90</v></c></row>"#,
        );
        for r in 4..=16_000u32 {
            use std::fmt::Write as _;
            let _ = write!(
                sheet_xml,
                "<row r=\"{r}\"><c r=\"A{r}\"><v>{r}</v></c><c r=\"B{r}\"><v>{}</v></c></row>",
                r * 2
            );
        }
        sheet_xml.push_str(
            r#"</sheetData>
<conditionalFormatting sqref="A1:A10"><cfRule type="cellIs" dxfId="0" priority="1" operator="greaterThan"><formula>25</formula></cfRule></conditionalFormatting>
<dataValidations count="1"><dataValidation type="whole" operator="between" sqref="B1:B10"><formula1>1</formula1><formula2>500</formula2></dataValidation></dataValidations>
</worksheet>"#,
        );
        assert!(sheet_xml.len() >= 1024 * 1024);
        crate::fixups::write_parts(
            &path,
            &[
                ("xl/styles.xml".to_owned(), styles_xml.as_bytes().to_vec()),
                ("xl/worksheets/sheet1.xml".to_owned(), sheet_xml.into_bytes()),
            ],
        )
        .unwrap();

        let (mut wb, diag) = load_diag(&path).unwrap();
        assert!(diag.is_complete());
        assert!(wb.sheets[0].source_cells.as_ref().and_then(|s| s.clean_shell()).is_some());
        let initial_ncx = wb.sheets[0]
            .source_cells
            .as_ref()
            .and_then(|s| s.non_canonical_xfs())
            .expect("initial load must populate non_canonical_xfs");
        assert!(
            initial_ncx.get(&CellRef::new(0, 1)) == Some(&2)
                && initial_ncx.get(&CellRef::new(1, 0)) == Some(&2),
            "duplicate XF 2 must be recorded in non_canonical_xfs"
        );

        // Save 1: InsertRows (structural rebuild with CF + DV + row_styles + col_styles + non_canonical_xfs).
        wb.sheets[0].insert_rows(0, 1);
        wb.sheets[0].cf_dirty = true;
        wb.sheets[0].dv_dirty = true;
        let r_ins = save_atomic_with_receipt(&path, &wb).unwrap();
        r_ins.adopt_document(&mut wb, &path, true);
        assert!(
            wb.sheets[0]
                .source_cells
                .as_ref()
                .and_then(|s| s.non_canonical_xfs())
                .is_some(),
            "InsertRows rebuild MUST preserve non_canonical_xfs (Trap 3B)"
        );
        assert!(
            wb.sheets[0].source_cells.as_ref().and_then(|s| s.clean_shell()).is_some(),
            "InsertRows rebuild MUST preserve clean_shell"
        );

        // Save 2: VERY NEXT 1-cell bold style edit MUST stay on delta fast path (no 6x cliff!).
        let mut bold_st = wb.styles.get(0).clone();
        bold_st.bold = true;
        let bold_id = wb.styles.intern(bold_st);
        wb.sheets[0].set_style(3, 0, bold_id);
        let r_bold = save_atomic_with_receipt(&path, &wb).unwrap();
        assert!(
            r_bold.used_cell_delta,
            "1-cell bold edit immediately after InsertRows MUST hit delta fast path"
        );
        r_bold.adopt_document(&mut wb, &path, true);
        assert!(wb.sheets[0].source_cells.as_ref().and_then(|s| s.non_canonical_xfs()).is_some());

        // Save 3: DeleteRows -> Save 4: 1-cell bold style edit MUST ALSO stay on delta fast path!
        wb.sheets[0].delete_rows(0, 1);
        wb.sheets[0].cf_dirty = true;
        wb.sheets[0].dv_dirty = true;
        let r_del = save_atomic_with_receipt(&path, &wb).unwrap();
        r_del.adopt_document(&mut wb, &path, true);
        assert!(wb.sheets[0].source_cells.as_ref().and_then(|s| s.non_canonical_xfs()).is_some());

        wb.sheets[0].set_style(2, 1, bold_id);
        let r_bold2 = save_atomic_with_receipt(&path, &wb).unwrap();
        assert!(
            r_bold2.used_cell_delta,
            "1-cell bold edit immediately after DeleteRows MUST hit delta fast path"
        );

        let (reloaded, diag2) = load_diag(&path).unwrap();
        assert!(diag2.is_complete());
        assert_eq!(reloaded.sheets[0].value(0, 0), Value::Number(10.0));
        assert_eq!(reloaded.sheets[0].value(2, 0), Value::Number(70.0));
        assert!(reloaded.styles.get(reloaded.sheets[0].style_of(0, 0)).bold);
        assert!(reloaded.styles.get(reloaded.sheets[0].style_of(0, 1)).bold);
        assert!(reloaded.styles.get(reloaded.sheets[0].style_of(2, 0)).bold);
        assert!(reloaded.styles.get(reloaded.sheets[0].style_of(2, 1)).bold);
        assert!(reloaded.styles.get(reloaded.sheets[0].style_of(1, 2)).italic);
        assert_eq!(reloaded.sheets[0].cf.blocks.len(), 1);
        assert_eq!(reloaded.sheets[0].dv.len(), 1);
    }

    #[test]
    fn cf_dv_and_note_only_edits_use_single_pass_delta_and_preserve_clean_shell() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cf-dv-note-delta.xlsx");
        let mut seed = Workbook::new_blank();
        for r in 0..6_500u32 {
            for c in 0..6u32 {
                seed.sheets[0].set(r, c, Cell { value: Value::Number((r * 10 + c) as f64), formula: None });
            }
        }
        save_atomic(&path, &seed).unwrap();

        let (mut wb, diag) = load_diag(&path).unwrap();
        assert!(diag.is_complete());
        assert!(wb.sheets[0].source_cells.as_ref().and_then(|s| s.clean_shell()).is_some());

        // 1. CF (with new DXF) + DV only edit -> single-pass delta!
        wb.sheets[0].cf.dxfs.push(crate::cf::Dxf {
            bold: true,
            fill: Some([255, 240, 200]),
            ..Default::default()
        });
        wb.sheets[0].cf.blocks.push(crate::cf::CfBlock {
            ranges: vec![(0, 0, 499, 0)],
            rules: vec![crate::cf::CfRule {
                kind: crate::cf::CfKind::CellIs {
                    op: crate::cf::CfOp::Greater,
                    a: "100".into(),
                    b: String::new(),
                    dxf: 0,
                },
                stop: false,
                priority: 1,
            }],
            pivot: false,
        });
        wb.sheets[0].cf_dirty = true;
        wb.sheets[0].dv.push(crate::dv::DataValidation {
            ranges: vec![(0, 1, 499, 1)],
            kind: crate::dv::DvKind::Whole,
            op: crate::dv::DvOp::Between,
            f1: "0".into(),
            f2: "2000".into(),
            ..Default::default()
        });
        wb.sheets[0].dv_dirty = true;
        let r_cf = save_atomic_with_receipt(&path, &wb).unwrap();
        assert!(r_cf.used_cell_delta, "CF+DV-only edit must stay on single-pass delta (Trap 3D)");
        r_cf.adopt_document(&mut wb, &path, true);
        assert!(wb.sheets[0].source_cells.as_ref().and_then(|s| s.clean_shell()).is_some());
        assert!(wb.sheets[0].source_cells.as_ref().and_then(|s| s.non_canonical_xfs()).is_some());

        // 2. Add brand-new legacy note (unmodified grid) -> single-pass delta via fallback_note_sheets!
        wb.sheets[0].notes.insert(
            CellRef::new(3, 0),
            crate::notes::Note {
                r: 3,
                c: 0,
                author: "Alice".into(),
                text: "Initial note".into(),
            },
        );
        wb.sheets[0].notes_dirty = true;
        let r_note_add = save_atomic_with_receipt(&path, &wb).unwrap();
        assert!(
            r_note_add.used_cell_delta,
            "adding first note on unmodified grid must stay on single-pass delta"
        );
        r_note_add.adopt_document(&mut wb, &path, true);
        assert!(wb.sheets[0].source_cells.as_ref().and_then(|s| s.clean_shell()).is_some());

        // 3. Edit existing note -> in-place edit_notes delta!
        wb.sheets[0].notes.get_mut(&CellRef::new(3, 0)).unwrap().text = "Updated note".into();
        wb.sheets[0].notes_dirty = true;
        let r_note_edit = save_atomic_with_receipt(&path, &wb).unwrap();
        assert!(r_note_edit.used_cell_delta, "editing existing note must use single-pass delta");
        r_note_edit.adopt_document(&mut wb, &path, true);
        let back_mid = load(&path).unwrap();
        assert_eq!(back_mid.sheets[0].cf.blocks.len(), 1);
        assert_eq!(back_mid.sheets[0].cf.dxfs.len(), 1);
        assert_eq!(back_mid.sheets[0].dv.len(), 1);
        assert_eq!(
            back_mid.sheets[0].notes.get(&CellRef::new(3, 0)).map(|n| n.text.as_str()),
            Some("Updated note")
        );

        // 4. Delete all notes -> single-pass delta via clear_sheet_notes!
        wb.sheets[0].notes.clear();
        wb.sheets[0].notes_dirty = true;
        let r_note_del = save_atomic_with_receipt(&path, &wb).unwrap();
        assert!(r_note_del.used_cell_delta, "deleting all notes must use single-pass delta");
        r_note_del.adopt_document(&mut wb, &path, true);
        let back_end = load(&path).unwrap();
        assert!(back_end.sheets[0].notes.is_empty());
        assert_eq!(back_end.sheets[0].value(499, 1), Value::Number(4991.0));

        // 5. Direct unit test of `commit_stage_fast` on a >= 2 MiB staged worksheet:
        // verifies parallel level-2 deflate + trusted_parts + updated_clean_shells + XML integrity.
        let big_path = dir.path().join("stage-fast-big.xlsx");
        save_atomic(&big_path, &seed).unwrap();
        let (big_wb, _) = load_diag(&big_path).unwrap();
        let mut big_xml = String::with_capacity(2_200_000);
        big_xml.push_str(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\">\
<dimension ref=\"A1:B45000\"/><sheetData>",
        );
        for r in 1..=45_000u32 {
            use std::fmt::Write as _;
            let _ = write!(big_xml, "<row r=\"{r}\"><c r=\"A{r}\"><v>{r}</v></c></row>");
        }
        big_xml.push_str("</sheetData></worksheet>");
        assert!(big_xml.len() >= 2 * 1024 * 1024);

        let mut trusted = std::collections::HashMap::new();
        let mut shells = std::collections::HashMap::new();
        crate::patch::begin_stage_for(&big_path);
        crate::patch::append_entry(&big_path, "xl/worksheets/sheet1.xml", big_xml.as_bytes()).unwrap();
        let committed = commit_stage_fast(&big_path, None, &big_wb, &mut trusted, &mut shells).unwrap();
        assert_eq!(committed, 1);
        assert!(
            trusted.contains_key("xl/worksheets/sheet1.xml"),
            "commit_stage_fast must record verified worksheet signature in trusted_parts"
        );
        assert!(
            shells.contains_key(&big_wb.sheets[0].identity),
            "commit_stage_fast must extract updated_clean_shell without re-reading ZIP"
        );
        verify_saved_package_against(&big_path, Some(&trusted), None).unwrap();
    }

    #[test]
    fn encrypted_delta_with_table_and_chart_stays_in_memory_and_cross_vol_stream_hashes() {
        use sha2::{Digest, Sha256};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("enc-table-chart.xlsx");
        let mut seed = Workbook::new_blank();
        seed.encryption = Some(crate::crypto::EncryptionSettings::new("pw-4b-test"));
        {
            let sh = &mut seed.sheets[0];
            sh.set(0, 0, Cell { value: Value::Text("Month".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("Sales".into()), formula: None });
            for r in 1..=10u32 {
                sh.set(r, 0, Cell { value: Value::Text(format!("M{r}").into()), formula: None });
                sh.set(r, 1, Cell { value: Value::Number((r * 100) as f64), formula: None });
            }
            sh.tables.push(crate::table::Table {
                name: "TblSales".into(),
                display: "TblSales".into(),
                range: (0, 0, 10, 1),
                columns: vec!["Month".into(), "Sales".into()],
                header_row: true,
                ..Default::default()
            });
            sh.tables_dirty = true;
            let chart = crate::chart_write::chart_from_selection(
                sh,
                &sh.name,
                (0, 0, 10, 1),
                "Monthly",
                crate::charts::ChartKind::Column,
            );
            sh.charts.push(chart);
            sh.charts_dirty = true;
            sh.hidden_rows_user.insert(5);
            sh.layout_dirty = true;
        }
        let mut second = crate::model::Sheet::new("Unrelated");
        second.set(1, 1, Cell { value: Value::Number(12.0), formula: None });
        seed.sheets.push(second);
        save_atomic(&path, &seed).unwrap();

        let (mut wb, diag) = load_with_password_diag(&path, "pw-4b-test").unwrap();
        assert!(diag.is_complete());
        assert_eq!(wb.sheets[0].tables.len(), 1);
        assert_eq!(wb.sheets[0].charts.len(), 1);
        assert!(wb.sheets[0].hidden_rows_user.contains(&5));

        assert_eq!(wb.sheet(0).charts[0].series[0].vals[0], 100.);
        RETURNED_MEMORY_DELTA.set(0);
        // Chart source changed. A delta receipt alone does not identify the writer.
        wb.sheets[0].set(1, 1, Cell { value: Value::Number(777.0), formula: None });
        let receipt = with_autosave_budget(|| save_atomic_with_receipt(&path, &wb)).unwrap();
        assert!(
            receipt.used_cell_delta,
            "encrypted 1-cell autosave with unmodified Table/Chart/hidden_rows_user must still deliver a delta receipt"
        );
        assert_eq!(RETURNED_MEMORY_DELTA.get(), 0, "chart source needs cache update");
        receipt.adopt_document(&mut wb, &path, true);

        let (reloaded, diag2) = load_with_password_diag(&path, "pw-4b-test").unwrap();
        assert!(diag2.is_complete());
        assert_eq!(reloaded.sheets[0].value(1, 1), Value::Number(777.0));
        assert_eq!(reloaded.sheets[0].tables.len(), 1);
        assert_eq!(reloaded.sheets[0].charts.len(), 1);
        assert!(reloaded.sheets[0].hidden_rows_user.contains(&5));

        assert_eq!(reloaded.sheet(0).charts[0].series[0].vals[0], 777.);
        // Same chart and file, same cell address on a different sheet.
        let mut again = reloaded;
        again.sheets[1].set(1, 1, Cell { value: Value::Number(314.0), formula: None });
        RETURNED_MEMORY_DELTA.set(0);
        let second = with_autosave_budget(|| save_atomic_with_receipt(&path, &again)).unwrap();
        assert!(second.used_cell_delta);
        assert_eq!(RETURNED_MEMORY_DELTA.get(), 1);
        second.adopt_document(&mut again, &path, true);
        let (back, diag) = load_with_password_diag(&path, "pw-4b-test").unwrap();
        assert!(diag.is_complete());
        assert_eq!(back.sheet(1).value(1, 1), Value::Number(314.));
        assert_eq!(back.sheet(0).charts[0].series[0].vals[0], 777.);
        assert_eq!(back.sheet(0).tables.len(), 1);
        assert!(back.sheet(0).hidden_rows_user.contains(&5));

        // Verify cross-volume streaming helper computes exact SHA-256 without loading full file into RAM.
        let src = dir.path().join("stream-src.bin");
        let dst = dir.path().join("stream-dst.bin");
        let sample: Vec<u8> = (0..(600 * 1024)).map(|i| ((i * 31 + 7) % 256) as u8).collect();
        std::fs::write(&src, &sample).unwrap();
        let digest = stream_copy_with_sha256(&src, &dst, &mut StoredImages::default()).unwrap();
        let expected: [u8; 32] = Sha256::digest(&sample).into();
        assert_eq!(digest, expected);
        assert_eq!(std::fs::read(&dst).unwrap(), sample);
    }

    #[test]
    fn adopt_document_reconciles_large_cleared_and_style_edits_with_concurrent_edits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("adopt-fast-reconcile.xlsx");
        let mut wb = Workbook::new_blank();
        let mut bold_st = wb.styles.get(0).clone();
        bold_st.bold = true;
        let s_bold = wb.styles.intern(bold_st);
        let mut italic_st = wb.styles.get(0).clone();
        italic_st.italic = true;
        let s_italic = wb.styles.intern(italic_st);
        for r in 0..5_000u32 {
            wb.sheets[0].set(r, 0, Cell { value: Value::Number(r as f64), formula: None });
            wb.sheets[0].set(r, 1, Cell { value: Value::Number((r + 1) as f64), formula: None });
        }
        save_atomic_with_receipt(&path, &wb)
            .unwrap()
            .adopt_document(&mut wb, &path, true);

        // Bulk clear 3,000 cells + bulk style 2,000 cells, then snapshot for async save.
        for r in 0..3_000u32 {
            wb.sheets[0].remove(r, 0);
        }
        for r in 0..2_000u32 {
            wb.sheets[0].set_style(r, 1, s_bold);
        }
        let saved_snapshot = wb.clone();
        let receipt = save_atomic_with_receipt(&path, &saved_snapshot).unwrap();

        // Simulate concurrent post-snapshot UI edits BEFORE adopting receipt:
        // 1) re-populate a cleared cell (5, 0) and edit an untouched cell (4_999, 0)
        // 2) re-style a bulk-styled cell (10, 1) and style an untouched cell (4_998, 1)
        wb.sheets[0].set(5, 0, Cell { value: Value::Number(12345.0), formula: None });
        wb.sheets[0].set(4_999, 0, Cell { value: Value::Number(99999.0), formula: None });
        wb.sheets[0].set_style(10, 1, s_italic);
        wb.sheets[0].set_style(4_998, 1, s_italic);

        let _retired = receipt.adopt_document_disposing_old(&mut wb, &path, true);
        assert!(
            wb.sheets[0].cleared.is_empty(),
            "all 3,000 saved clears must be pruned cleanly; remaining: {}",
            wb.sheets[0].cleared.len()
        );
        let remaining_style_edits: std::collections::HashSet<_> =
            wb.sheets[0].style_edits.iter().collect();
        let expected_style_edits: std::collections::HashSet<_> =
            [CellRef::new(10, 1), CellRef::new(4_998, 1)].into_iter().collect();
        assert_eq!(
            remaining_style_edits, expected_style_edits,
            "only concurrent post-snapshot style edits may remain in style_edits"
        );

        // Next save persists all 4 concurrent edits while preserving the earlier 2,999 clears and 1,999 bolds.
        let r2 = save_atomic_with_receipt(&path, &wb).unwrap();
        assert!(r2.used_cell_delta);
        let reloaded = load(&path).unwrap();
        assert_eq!(reloaded.sheets[0].value(5, 0), Value::Number(12345.0));
        assert_eq!(reloaded.sheets[0].value(4_999, 0), Value::Number(99999.0));
        assert_eq!(reloaded.sheets[0].value(6, 0), Value::Empty);
        assert!(reloaded.styles.get(reloaded.sheets[0].style_of(10, 1)).italic);
        assert!(!reloaded.styles.get(reloaded.sheets[0].style_of(10, 1)).bold);
        assert!(reloaded.styles.get(reloaded.sheets[0].style_of(11, 1)).bold);
        assert!(reloaded.styles.get(reloaded.sheets[0].style_of(4_998, 1)).italic);
    }

    #[test]
    fn layout_and_note_edit_with_table_deletion_commits_stage_without_dangling_table_parts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stage-table-delete.xlsx");
        let mut seed = Workbook::new_blank();
        {
            let sh = &mut seed.sheets[0];
            sh.set(0, 0, Cell { value: Value::Text("Name".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("Score".into()), formula: None });
            for r in 1..=5u32 {
                sh.set(r, 0, Cell { value: Value::Text(format!("U{r}").into()), formula: None });
                sh.set(r, 1, Cell { value: Value::Number((r * 10) as f64), formula: None });
            }
            sh.tables.push(crate::table::Table {
                name: "Scores".into(),
                display: "Scores".into(),
                range: (0, 0, 5, 1),
                columns: vec!["Name".into(), "Score".into()],
                header_row: true,
                ..Default::default()
            });
            sh.tables_dirty = true;
        }
        save_atomic(&path, &seed).unwrap();

        let (mut wb, diag) = load_diag(&path).unwrap();
        assert!(diag.is_complete());
        assert_eq!(wb.sheets[0].tables.len(), 1);

        // Simultaneously mutate Stage-3 parts (row height layout + manual hidden row + brand-new note)
        // AND delete the Table (`tables_dirty = true`) in the exact same save.
        wb.sheets[0].rows.set(2, 24.0);
        wb.sheets[0].hidden_rows_user.insert(4);
        wb.sheets[0].layout_dirty = true;
        wb.sheets[0].notes.insert(
            CellRef::new(1, 0),
            crate::notes::Note {
                r: 1,
                c: 0,
                author: "Auditor".into(),
                text: "Table converted to plain range".into(),
            },
        );
        wb.sheets[0].notes_dirty = true;
        wb.sheets[0].tables.clear();
        wb.sheets[0].tables_dirty = true;

        let receipt = save_atomic_with_receipt(&path, &wb).unwrap();
        receipt.adopt_document(&mut wb, &path, true);
        verify_saved_package_against(&path, None, None).unwrap();

        // Ensure no stale staged `sheet1.xml` / `.rels` / `[Content_Types].xml` resurrected table parts.
        let mut z = zip::ZipArchive::new(std::fs::File::open(&path).unwrap()).unwrap();
        let entry_names: Vec<String> = (0..z.len())
            .map(|i| z.name_for_index(i).unwrap().unwrap().into_owned())
            .collect();
        assert!(
            !entry_names.iter().any(|n| n.starts_with("xl/tables/")),
            "deleted table parts must not remain in package: {entry_names:?}"
        );
        let sheet_xml = read_zip_text(&mut z, "xl/worksheets/sheet1.xml").unwrap();
        assert!(
            !sheet_xml.contains("<tableParts"),
            "sheet1.xml must not contain dangling <tableParts>"
        );
        let ct_xml = read_zip_text(&mut z, "[Content_Types].xml").unwrap();
        assert!(
            !ct_xml.contains("/xl/tables/"),
            "[Content_Types].xml must not contain dangling table overrides"
        );

        let (reloaded, diag2) = load_diag(&path).unwrap();
        assert!(diag2.is_complete(), "reloaded workbook must be 100% complete");
        assert!(reloaded.sheets[0].tables.is_empty());
        assert_eq!(reloaded.sheets[0].rows.size(2), 24.0);
        assert!(reloaded.sheets[0].hidden_rows_user.contains(&4));
        assert_eq!(
            reloaded.sheets[0].notes.get(&CellRef::new(1, 0)).map(|n| n.text.as_str()),
            Some("Table converted to plain range")
        );
    }

    #[test]
    fn mixed_cell_cf_and_table_add_preserves_table_parts_in_clean_shell_across_next_cf_and_note_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clean-shell-sig-table.xlsx");

        // Build >= 1 MiB canonical workbook so `load_diag` populates `clean_shell`.
        let mut seed = Workbook::new_blank();
        {
            let sh = &mut seed.sheets[0];
            sh.set(0, 0, Cell { value: Value::Text("Key".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("Val".into()), formula: None });
            for r in 1..6_500u32 {
                for c in 0..6u32 {
                    sh.set(r, c, Cell { value: Value::Number((r * 10 + c) as f64), formula: None });
                }
            }
        }
        save_atomic(&path, &seed).unwrap();

        let (mut wb, diag) = load_diag(&path).unwrap();
        assert!(diag.is_complete());
        assert!(wb.sheets[0].source_cells.as_ref().and_then(|s| s.clean_shell()).is_some());

        // Save 1: edit a cell + add CF (delta `FooterPatchWriter` captures pre-table `updated_clean_shells`)
        // AND add a Table (`tables_dirty = true` -> post-delta `table::sync_with_tables` adds `<tableParts>`).
        // Signature binding MUST reject the stale delta `updated_clean_shell` and refresh from the final ZIP!
        wb.sheets[0].set(1, 1, Cell { value: Value::Number(999.0), formula: None });
        wb.sheets[0].cf.dxfs.push(crate::cf::Dxf { bold: true, ..Default::default() });
        wb.sheets[0].cf.blocks.push(crate::cf::CfBlock {
            ranges: vec![(1, 1, 100, 1)],
            rules: vec![crate::cf::CfRule {
                kind: crate::cf::CfKind::CellIs {
                    op: crate::cf::CfOp::Greater,
                    a: "100".into(),
                    b: String::new(),
                    dxf: 0,
                },
                stop: false,
                priority: 1,
            }],
            pivot: false,
        });
        wb.sheets[0].cf_dirty = true;
        wb.sheets[0].tables.push(crate::table::Table {
            name: "Metrics".into(),
            display: "Metrics".into(),
            range: (0, 0, 50, 1),
            columns: vec!["Key".into(), "Val".into()],
            header_row: true,
            ..Default::default()
        });
        wb.sheets[0].tables_dirty = true;

        let r1 = save_atomic_with_receipt(&path, &wb).unwrap();
        r1.adopt_document(&mut wb, &path, true);
        assert!(
            wb.sheets[0]
                .source_cells
                .as_ref()
                .and_then(|s| s.clean_shell())
                .is_some_and(|sh| sh.contains("<tableParts") && sh.contains("conditionalFormatting")),
            "adopted clean_shell MUST include post-delta <tableParts> (must not adopt stale delta shell!)"
        );

        // Save 2: CF-only edit (uses `clean_shell` + `stream_splice_sheet_shell`!) — must keep `<tableParts>`!
        wb.sheets[0].cf.blocks[0].ranges = vec![(1, 1, 200, 1)];
        wb.sheets[0].cf_dirty = true;
        let r2 = save_atomic_with_receipt(&path, &wb).unwrap();
        assert!(r2.used_cell_delta);
        r2.adopt_document(&mut wb, &path, true);

        // Save 3: brand-new note add (uses `clean_shell` + `stream_splice_sheet_shell`!) — must keep `<tableParts>`!
        wb.sheets[0].notes.insert(
            CellRef::new(2, 0),
            crate::notes::Note {
                r: 2,
                c: 0,
                author: "Verifier".into(),
                text: "Keep tableParts intact".into(),
            },
        );
        wb.sheets[0].notes_dirty = true;
        let r3 = save_atomic_with_receipt(&path, &wb).unwrap();
        assert!(r3.used_cell_delta);
        r3.adopt_document(&mut wb, &path, true);

        verify_saved_package_against(&path, None, None).unwrap();
        let (reloaded, diag2) = load_diag(&path).unwrap();
        assert!(diag2.is_complete());
        assert_eq!(reloaded.sheets[0].tables.len(), 1, "Table must survive subsequent CF & note saves");
        assert_eq!(reloaded.sheets[0].tables[0].name, "Metrics");
        assert_eq!(reloaded.sheets[0].cf.blocks[0].ranges, vec![(1, 1, 200, 1)]);
        assert_eq!(
            reloaded.sheets[0].notes.get(&CellRef::new(2, 0)).map(|n| n.text.as_str()),
            Some("Keep tableParts intact")
        );
        assert_eq!(reloaded.sheets[0].value(1, 1), Value::Number(999.0));
    }

    #[test]
    fn plain_xlsx_open_async_retain_nonblocking_and_immediate_save_over_no_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("async-retain-open.xlsx");
        let mut seed = Workbook::new_blank();
        seed.sheets[0].set(0, 0, Cell { value: Value::Number(123.0), formula: None });
        seed.sheets[0].set(0, 1, Cell { value: Value::Text("orig".into()), formula: None });
        save_atomic(&path, &seed).unwrap();

        let gate = crate::model::OpenRetainPauseGate::new();
        crate::model::install_open_retain_pause_for_test(&path, std::sync::Arc::clone(&gate));

        // Open MUST return without blocking on the background retain copy + SHA-256.
        let started = std::time::Instant::now();
        let (mut wb, diag) = load_diag(&path).unwrap();
        assert!(diag.is_complete(), "{:?}", diag.problems);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "plain .xlsx load must not block waiting on retain_guard"
        );
        assert!(
            gate.wait_entered(std::time::Duration::from_secs(5)),
            "background open retain thread must have started"
        );
        assert!(
            wb.package_revision
                .snapshot(Some(&path))
                .unwrap()
                .preserved
                .is_pending(),
            "open retain must still be in-flight while paused at gate"
        );
        assert_eq!(wb.sheets[0].value(0, 0), Value::Number(123.0));
        assert_eq!(wb.sheets[0].value(0, 1), Value::Text("orig".into()));

        // UI-thread SaveTarget::prepare_deferred MUST also return immediately without blocking.
        let prep_started = std::time::Instant::now();
        let target = SaveTarget::prepare_deferred(&wb, &path).unwrap();
        assert!(
            prep_started.elapsed() < std::time::Duration::from_secs(2),
            "prepare_deferred must not block UI thread while open retain is pending"
        );
        assert!(!target.is_deferred());
        assert!(target.exists_at_selection());

        // Immediate save-over on Windows waits for retain completion (releasing the read-only
        // mmap handle) and overwrites `path` with zero Windows file-lock conflict.
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(999.0), formula: None });
        wb.sheets[0].set(0, 1, Cell { value: Value::Text("edited".into()), formula: None });
        let save_handle = std::thread::spawn(move || save_snapshot_to_target(&target, wb));
        gate.release();
        let (receipt, _saved_wb) = save_handle.join().unwrap().expect("immediate save-over after async open retain must succeed without Windows file-lock error");
        assert!(receipt.package_revision.is_some());

        let (reloaded, diag2) = load_diag(&path).unwrap();
        assert!(diag2.is_complete(), "{:?}", diag2.problems);
        assert_eq!(reloaded.sheets[0].value(0, 0), Value::Number(999.0));
        assert_eq!(reloaded.sheets[0].value(0, 1), Value::Text("edited".into()));

        // External modification detection remains intact after async open retain finishes.
        let mut stale = load(&path).unwrap();
        assert!(stale.package_digest_for_current_path().is_some());
        let mut external = load(&path).unwrap();
        external.sheets[0].set(1, 0, Cell { value: Value::Text("external".into()), formula: None });
        save_atomic(&path, &external).unwrap();
        stale.sheets[0].set(2, 0, Cell { value: Value::Text("stale".into()), formula: None });
        assert!(
            save_atomic(&path, &stale).is_err(),
            "async-retained workbook must reject overwriting externally replaced file"
        );
    }

    #[test]
    fn xls_open_with_native_source_skips_speculative_retain_and_plain_xls_still_retains() {
        assert!(!crate::office_compat::enabled());
        let dir = tempfile::tempdir().unwrap();
        let feat = dir.path().join("features-retain.xls");
        std::fs::copy(
            concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/qa01/formats/features.xls"),
            &feat,
        )
        .unwrap();
        XLS_BG_RETAIN_STARTS.with(|c| c.set(0));
        let (wb, _) = load_diag(&feat).unwrap();
        assert!(wb.biff8_source.is_some());
        assert_eq!(XLS_BG_RETAIN_STARTS.with(|c| c.get()), 0, "BIFF8 source workbook must not copy the package");
        assert!(wb.package_revision.snapshot(None).is_none());

        // A plain .xls without a native source still gets a verified retained baseline.
        let plain = dir.path().join("plain-retain.xls");
        let mut seed = Workbook::new_blank();
        seed.sheets[0].set(0, 0, Cell { value: Value::Number(3.0), formula: None });
        save_atomic(&plain, &seed).unwrap();
        XLS_BG_RETAIN_STARTS.with(|c| c.set(0));
        let (wb, _) = load_diag(&plain).unwrap();
        assert!(wb.biff8_source.is_none() && wb.office_source.is_none());
        assert_eq!(XLS_BG_RETAIN_STARTS.with(|c| c.get()), 1, "plain xls should start named bg retain");
        let source = wb.package_revision.snapshot(Some(&plain)).expect("plain xls retains its baseline");
        let digest: [u8; 32] = {
            use sha2::{Digest, Sha256};
            Sha256::digest(std::fs::read(&plain).unwrap()).into()
        };
        assert_eq!(source.wait_digest(), Some(digest));
    }

    #[test]
    fn verification_reload_skips_open_retain_but_document_load_keeps_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("verify-no-retain.xlsx");
        let mut seed = Workbook::new_blank();
        seed.sheets[0].set(0, 0, Cell { value: Value::Number(7.0), formula: None });
        seed.sheets[0].set(1, 0, Cell { value: Value::Text("keep".into()), formula: None });
        save_atomic(&path, &seed).unwrap();

        OPEN_RETAIN_STARTS.with(|c| c.set(0));
        let (checked, diag) = load_rust_unretained(&path).unwrap();
        assert!(!diag.has_fatal());
        assert_eq!(OPEN_RETAIN_STARTS.with(|c| c.get()), 0, "read-only reload must not copy+hash the package");
        assert!(checked.package_revision.snapshot(None).is_none());
        assert_eq!(checked.sheets[0].value(0, 0), Value::Number(7.0));
        assert_eq!(checked.sheets[0].value(1, 0), Value::Text("keep".into()));

        let (doc, _) = load_rust(&path, None).unwrap();
        assert_eq!(OPEN_RETAIN_STARTS.with(|c| c.get()), 1, "document load keeps the open-time snapshot");
        assert!(doc.package_revision.snapshot(Some(&path)).unwrap().wait_digest().is_some());
    }

    #[test]
    fn encrypted_workbook_consecutive_saves_skip_full_kdf_and_invalidate_on_password_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kdf-cache-book.xlsx");
        let other_path = dir.path().join("kdf-cache-saveas.xlsx");
        let doc2_path = dir.path().join("kdf-cache-doc2.xlsx");

        let read_enc_salts = |p: &Path| -> (String, String) {
            use std::io::Read;
            let mut cf = cfb::open(p).unwrap();
            let mut info = Vec::new();
            cf.open_stream("EncryptionInfo").unwrap().read_to_end(&mut info).unwrap();
            let start = info.windows(5).position(|w| w == b"<?xml").unwrap();
            let xml = std::str::from_utf8(&info[start..]).unwrap();
            let grab = |tag: &str| -> String {
                let ti = xml.find(tag).unwrap();
                let block = &xml[ti..ti + xml[ti..].find('>').unwrap() + 1];
                let si = block.find("saltValue=\"").unwrap() + "saltValue=\"".len();
                let rest = &block[si..];
                rest[..rest.find('"').unwrap()].to_string()
            };
            (grab("<p:encryptedKey"), grab("<keyData"))
        };

        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Text("v1".into()), formula: None });
        wb.encryption = Some(crate::crypto::EncryptionSettings {
            password: "pw-alpha".into(),
            spin: 64,
        });

        // Save 1: initial encrypt runs full KDF once.
        wb.reset_crypto_kdf_stats();
        let r1 = save_atomic_with_receipt(&path, &wb).unwrap();
        r1.adopt_document(&mut wb, &path, true);
        wb.source_encryption.clone_from(&wb.encryption);
        assert_eq!(wb.crypto_kdf_stats(), (0, 1), "first encrypted save runs KDF once");
        let (salt_key_1, salt_pkg_1) = read_enc_salts(&path);

        // Save 2 (same doc, same path, same password): 0 full KDF runs, fresh package salt/DEK.
        wb.sheets[0].set(0, 0, Cell { value: Value::Text("v2".into()), formula: None });
        wb.reset_crypto_kdf_stats();
        let r2 = save_atomic_with_receipt(&path, &wb).unwrap();
        r2.adopt_document(&mut wb, &path, true);
        let (hits2, misses2) = wb.crypto_kdf_stats();
        assert_eq!(misses2, 0, "second consecutive save must skip full KDF");
        assert!(hits2 >= 1, "second save must hit derived key cache");
        let (salt_key_2, salt_pkg_2) = read_enc_salts(&path);
        assert_eq!(salt_key_2, salt_key_1);
        assert_ne!(salt_pkg_2, salt_pkg_1, "each save must still use a fresh package salt & DEK");

        // Save 3 with plaintext cache cleared (simulates >64 MiB path forcing base decrypt + re-encrypt):
        // BOTH base-package decrypt and output encrypt must hit derived key cache (0 KDF misses!).
        if let Ok(mut guard) = decrypted_cache().lock() {
            guard.clear();
        }
        wb.sheets[0].set(0, 0, Cell { value: Value::Text("v3".into()), formula: None });
        wb.reset_crypto_kdf_stats();
        let r3 = save_atomic_with_receipt(&path, &wb).unwrap();
        r3.adopt_document(&mut wb, &path, true);
        let (hits3, misses3) = wb.crypto_kdf_stats();
        assert_eq!(misses3, 0, "evicted plaintext cache save must still skip KDF for both decrypt and encrypt");
        assert_eq!(hits3, 2, "both base decrypt and output encrypt must hit derived key cache");

        // Save 4 with password changed: cache must invalidate, run full KDF, and generate a new salt.
        if let Ok(mut guard) = decrypted_cache().lock() {
            guard.clear();
        }
        wb.sheets[0].set(0, 0, Cell { value: Value::Text("v4".into()), formula: None });
        wb.encryption = Some(crate::crypto::EncryptionSettings {
            password: "pw-beta".into(),
            spin: 64,
        });
        wb.reset_crypto_kdf_stats();
        let r4 = save_atomic_with_receipt(&path, &wb).unwrap();
        r4.adopt_document(&mut wb, &path, true);
        wb.source_encryption.clone_from(&wb.encryption);
        let (_hits4, misses4) = wb.crypto_kdf_stats();
        assert_eq!(misses4, 1, "password change must invalidate encrypt KDF cache");
        let (salt_key_4, _) = read_enc_salts(&path);
        assert_ne!(salt_key_4, salt_key_1, "password change must generate a brand new KDF salt");

        // Save 5 with new password: hits new cached derived key (0 misses).
        wb.sheets[0].set(0, 0, Cell { value: Value::Text("v5".into()), formula: None });
        wb.reset_crypto_kdf_stats();
        let r5 = save_atomic_with_receipt(&path, &wb).unwrap();
        r5.adopt_document(&mut wb, &path, true);
        assert_eq!(wb.crypto_kdf_stats().1, 0, "subsequent save under new password must hit cache");

        // Reopen verification: old password rejected, new password decrypts v5 accurately.
        assert!(load_with_password(&path, "pw-alpha").is_err());
        let reopened = load_with_password(&path, "pw-beta").unwrap();
        assert_eq!(reopened.sheets[0].value(0, 0), Value::Text("v5".into()));

        // Save As to a different target path must miss and use a fresh salt.
        wb.reset_crypto_kdf_stats();
        save_atomic(&other_path, &wb).unwrap();
        assert_eq!(wb.crypto_kdf_stats().1, 1, "Save As to another path must run fresh KDF");
        let (salt_other, _) = read_enc_salts(&other_path);
        assert_ne!(salt_other, salt_key_4, "Save As target must not reuse prior file's KDF salt");

        // A second independent workbook with the same password must have an isolated cache.
        let mut wb2 = Workbook::new_blank();
        wb2.sheets[0].set(0, 0, Cell { value: Value::Text("independent".into()), formula: None });
        wb2.encryption = Some(crate::crypto::EncryptionSettings {
            password: "pw-beta".into(),
            spin: 64,
        });
        wb2.reset_crypto_kdf_stats();
        save_atomic(&doc2_path, &wb2).unwrap();
        assert_eq!(wb2.crypto_kdf_stats(), (0, 1), "separate workbook must not share KDF cache");
        assert_eq!(
            load_with_password(&doc2_path, "pw-beta").unwrap().sheets[0].value(0, 0),
            Value::Text("independent".into())
        );
    }

    #[test]
    fn plain_xlsx_open_early_drop_cancels_async_retain_and_unmaps_source() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("early-drop-retain.xlsx");
        let mut seed = Workbook::new_blank();
        seed.sheets[0].set(0, 0, Cell { value: Value::Number(42.0), formula: None });
        save_atomic(&path, &seed).unwrap();

        let gate = crate::model::OpenRetainPauseGate::new();
        crate::model::install_open_retain_pause_for_test(&path, std::sync::Arc::clone(&gate));

        let wb = load(&path).unwrap();
        assert!(gate.wait_entered(std::time::Duration::from_secs(5)));
        let temp_file = wb
            .package_revision
            .snapshot(Some(&path))
            .unwrap()
            .preserved
            .path
            .clone();
        let temp_dir = temp_file.parent().unwrap().to_path_buf();

        let drop_handle = std::thread::spawn(move || {
            drop(wb);
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !gate.is_cancelled() {
            assert!(
                std::time::Instant::now() < deadline,
                "dropping Workbook must signal cancellation to in-flight open retain"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        gate.release();
        drop_handle.join().unwrap();

        assert!(!temp_file.exists(), "cancelled async retain must not leave temp file");
        assert!(!temp_dir.exists(), "cancelled async retain must clean temp directory");
        std::fs::remove_file(&path).expect(
            "source .xlsx must be completely unmapped on Windows immediately after early drop",
        );
    }

    #[test]
    fn complex_xlsx_loads_via_shared_zip_single_drawing_decompress_and_roundtrips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("complex-shared-zip.xlsx");

        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Report".into();
        wb.sheets[0].set(0, 0, Cell { value: Value::Text("Item".into()), formula: None });
        wb.sheets[0].set(0, 1, Cell { value: Value::Text("Amount".into()), formula: None });
        wb.sheets[0].set(1, 0, Cell { value: Value::Text("Alpha".into()), formula: None });
        wb.sheets[0].set(1, 1, Cell { value: Value::Number(100.0), formula: None });
        wb.sheets[0].set(2, 0, Cell { value: Value::Text("Beta".into()), formula: None });
        wb.sheets[0].set(2, 1, Cell { value: Value::Number(250.0), formula: None });
        wb.sheets[0].set(3, 1, Cell { value: Value::Number(350.0), formula: Some("=SUM(B2:B3)".into()) });

        // Table (ListObject)
        wb.sheets[0].tables.push(crate::table::Table {
            name: "SalesTable".into(),
            display: "SalesTable".into(),
            range: (0, 0, 2, 1),
            columns: vec!["Item".into(), "Amount".into()],
            header_row: true,
            ..Default::default()
        });
        wb.sheets[0].tables_dirty = true;

        // External + internal hyperlinks
        wb.sheets[0].hyperlinks.insert(
            (1, 0),
            crate::hyperlinks::Hyperlink {
                target: "https://example.com/alpha".into(),
                location: String::new(),
                tooltip: "External".into(),
                external: true,
                span: (0, 0),
                attributes: Vec::new(),
            },
        );
        wb.sheets[0].hyperlinks.insert(
            (2, 0),
            crate::hyperlinks::Hyperlink {
                target: String::new(),
                location: "Gallery!A1".into(),
                tooltip: "Internal".into(),
                external: false,
                span: (0, 0),
                attributes: Vec::new(),
            },
        );
        wb.sheets[0].hyperlinks_dirty = true;

        // Legacy note
        wb.sheets[0].notes.insert(
            CellRef::new(1, 1),
            crate::notes::Note {
                r: 1,
                c: 1,
                author: "Auditor".into(),
                text: "Verify Q1 amount".into(),
            },
        );
        wb.sheets[0].notes_dirty = true;

        // Textbox / shape on Sheet 1
        wb.sheets[0].textboxes.push(crate::textbox::TextBox {
            id: 10,
            name: "SummaryBox".into(),
            from: (4, 0, 0, 0),
            to: (7, 0, 3, 0),
            text: "Quarterly summary".into(),
            ..Default::default()
        });
        wb.sheets[0].textboxes_dirty = true;

        // Minimal valid 1x1 PNG for pictures on both sheets
        let png: Vec<u8> = vec![
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9C, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00,
            0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        wb.sheets[0].pictures.push(crate::pic::Picture {
            rect: (8, 0, 11, 2),
            off: [0; 4],
            part: "xl/media/image1.png".into(),
            data: Some(std::sync::Arc::new(png.clone())),
            ext: "png".into(),
            name: "PicReport".into(),
            rot_deg: 0.0,
            crop: [0.0; 4],
            ..Default::default()
        });
        wb.sheets[0].pictures_dirty = true;

        // Sheet 2: picture-only drawing (0 charts -> tests charts.rs anchors.is_empty() short-circuit)
        let mut sh2 = Sheet::new("Gallery");
        sh2.set(0, 0, Cell { value: Value::Text("Photo sheet".into()), formula: None });
        sh2.pictures.push(crate::pic::Picture {
            rect: (1, 0, 4, 2),
            off: [0; 4],
            part: "xl/media/image2.png".into(),
            data: Some(std::sync::Arc::new(png)),
            ext: "png".into(),
            name: "PicGallery".into(),
            rot_deg: 0.0,
            crop: [0.0; 4],
            ..Default::default()
        });
        sh2.pictures_dirty = true;
        wb.sheets.push(sh2);

        // External data source stored in docProps/custom.xml
        wb.sources.push(crate::external::Source {
            name: "_sc_src_1".into(),
            kind: crate::external::Kind::Internal {
                sheet: "Report".into(),
                rect: (0, 0, 2, 1),
            },
            at: (0, 4),
            target_sheet: Some("Gallery".into()),
            rows: 3,
            cols: 2,
            csv_opts: None,
        });

        save_atomic(&path, &wb).unwrap();

        // Add a real chart on Sheet 1 + threaded comment with xl/persons/person.xml
        let chart = crate::chart_write::chart_from_selection(
            &wb.sheets[0],
            "Report",
            (0, 0, 2, 1),
            "Sales Chart",
            crate::charts::ChartKind::Column,
        );
        crate::chart_write::insert_chart(&path, "Report", &chart).unwrap();
        let mut threads = std::collections::HashMap::new();
        threads.insert(
            CellRef::new(2, 1),
            crate::notes::ThreadedComment {
                r: 2,
                c: 1,
                resolved: false,
                entries: vec![crate::notes::ThreadEntry {
                    id: "{T-1}".into(),
                    author: "Reviewer".into(),
                    timestamp: "2026-01-02T03:04:05Z".into(),
                    text: "Checked Beta".into(),
                }],
            },
        );
        crate::notes::write_sheet_threaded_comments(&path, "Report", &threads).unwrap();

        // Load through single-open shared_zip + DrawingXmlCache path
        let (mut loaded, diag) = load_diag(&path).unwrap();
        assert!(!diag.has_fatal(), "fatal load diag: {:?}", diag.problems);
        assert_eq!(
            last_drawing_decompress_count(),
            2,
            "each of the 2 drawingN.xml parts must be decompressed at most once across pic/textbox/charts/pivots"
        );
        assert_eq!(loaded.sheets.len(), 2);
        let r0 = &loaded.sheets[0];
        let r1 = &loaded.sheets[1];
        assert_eq!(r0.tables.len(), 1);
        assert_eq!(r0.tables[0].name, "SalesTable");
        assert_eq!(r0.hyperlinks.len(), 2);
        assert_eq!(
            r0.hyperlinks.get(&(1, 0)).map(|h| (h.target.as_str(), h.external)),
            Some(("https://example.com/alpha", true))
        );
        assert_eq!(
            r0.hyperlinks.get(&(2, 0)).map(|h| (h.location.as_str(), h.external)),
            Some(("Gallery!A1", false))
        );
        assert_eq!(
            r0.notes.get(&CellRef::new(1, 1)).map(|n| (n.author.as_str(), n.text.as_str())),
            Some(("Auditor", "Verify Q1 amount"))
        );
        assert_eq!(
            r0.notes.get(&CellRef::new(2, 1)).map(|n| (n.author.as_str(), n.text.as_str())),
            Some(("Reviewer", "Checked Beta"))
        );
        assert_eq!(
            r0.threads.get(&CellRef::new(2, 1)).map(|t| t.entries[0].author.as_str()),
            Some("Reviewer")
        );
        assert_eq!(r0.textboxes.len(), 1);
        assert_eq!(r0.textboxes[0].text, "Quarterly summary");
        assert_eq!(r0.pictures.len(), 1);
        assert_eq!(r0.charts.len(), 1);
        assert_eq!(r0.charts[0].title, "Sales Chart");
        assert_eq!(r1.pictures.len(), 1);
        assert!(r1.charts.is_empty());
        assert_eq!(loaded.sources.len(), 1);
        assert_eq!(loaded.sources[0].name, "_sc_src_1");

        // Edit and round-trip save to a new file
        let copy = dir.path().join("complex-roundtrip.xlsx");
        loaded.sheets[0].set(1, 1, Cell { value: Value::Number(175.0), formula: None });
        save_atomic(&copy, &loaded).unwrap();
        let (reopened, diag2) = load_diag(&copy).unwrap();
        assert!(!diag2.has_fatal(), "{:?}", diag2.problems);
        assert_eq!(last_drawing_decompress_count(), 2);
        assert_eq!(reopened.sheets[0].value(1, 1), Value::Number(175.0));
        assert_eq!(reopened.sheets[0].tables.len(), 1);
        assert_eq!(reopened.sheets[0].hyperlinks.len(), 2);
        assert_eq!(reopened.sheets[0].textboxes.len(), 1);
        assert_eq!(reopened.sheets[0].pictures.len(), 1);
        assert_eq!(reopened.sheets[0].charts.len(), 1);
        assert_eq!(reopened.sheets[1].pictures.len(), 1);
        assert_eq!(reopened.sources.len(), 1);
    }

    #[test]
    fn pseudo_xls_starting_with_pk_opens_without_zip_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pk_export.xls");
        std::fs::write(&path, "PK_ID\tVal\n1\t2\n").unwrap();

        assert!(
            sheets::ArchiveBytes::try_open_ooxml(&path).unwrap().is_none(),
            "text pseudo-.xls starting with PK must not match 4-byte ZIP magic"
        );
        let (wb, diag) = load_diag(&path).unwrap();
        assert!(
            diag.problems.iter().any(|p| p.what.contains("伪 XLS")),
            "expected pseudo-XLS import diagnostic, got: {:?}",
            diag.problems
        );
        assert_eq!(wb.sheets[0].value(0, 0).display(), "PK_ID");
        assert_eq!(wb.sheets[0].value(0, 1).display(), "Val");
        assert_eq!(wb.sheets[0].value(1, 0), Value::Number(1.0));
        assert_eq!(wb.sheets[0].value(1, 1), Value::Number(2.0));
    }

    #[test]
    fn media_parts_use_stored_compression_across_pic_write_cell_images_and_patch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("media-stored-roundtrip.xlsx");

        let png: Vec<u8> = vec![
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9C, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00,
            0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        // Minimal JPEG header bytes (with SOF0 2x2) + payload
        let jpg: Vec<u8> = vec![
            0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x0B, 0x08, 0x00, 0x02, 0x00, 0x02, 0x01, 0x01, 0x11,
            0x00, 0xFF, 0xD9,
        ];

        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Text("Media".into()),
                formula: None,
            },
        );
        wb.sheets[0].set(
            1,
            0,
            Cell {
                value: Value::Text("".into()),
                formula: Some("=DISPIMG(\"ID_CELL_PNG\",1)".into()),
            },
        );
        wb.sheets[0].set(
            2,
            0,
            Cell {
                value: Value::Text("".into()),
                formula: Some("=DISPIMG(\"ID_CELL_JPG\",1)".into()),
            },
        );
        wb.cell_images.insert(
            "ID_CELL_PNG".into(),
            crate::cell_images::CellImage {
                data: std::sync::Arc::new(png.clone()),
                ext: "png".into(),
                alt: "cell png".into(),
                width: 16,
                height: 16,
            },
        );
        wb.cell_images.insert(
            "ID_CELL_JPG".into(),
            crate::cell_images::CellImage {
                data: std::sync::Arc::new(jpg.clone()),
                ext: "jpg".into(),
                alt: "cell jpg".into(),
                width: 24,
                height: 24,
            },
        );
        wb.sheets[0].textboxes.push(crate::textbox::TextBox {
            from: (0, 3, 0, 0),
            to: (2, 5, 0, 0),
            text: "Keep me alongside picture".into(),
            ..Default::default()
        });
        wb.sheets[0].textboxes_dirty = true;
        wb.sheets[0].pictures.push(crate::pic::Picture {
            rect: (4, 1, 7, 3),
            off: [0; 4],
            part: crate::pic_write::memory_part(&png, "png"),
            data: Some(std::sync::Arc::new(png.clone())),
            ext: "png".into(),
            name: "FloatingPng".into(),
            rot_deg: 0.0,
            crop: [0.0; 4],
            ..Default::default()
        });
        wb.sheets[0].pictures_dirty = true;

        save_atomic(&path, &wb).unwrap();

        // Also test standalone `pic_write::insert_picture` with JPEG
        let standalone = dir.path().join("standalone-insert-pic.xlsx");
        save_atomic(&standalone, &Workbook::new_blank()).unwrap();
        crate::pic_write::insert_picture(&standalone, "Sheet1", &jpg, "jpeg", 1, 1).unwrap();
        verify_saved_package(&standalone).unwrap();
        {
            let mut z = zip::ZipArchive::new(std::fs::File::open(&standalone).unwrap()).unwrap();
            let mut found_jpg = false;
            for i in 0..z.len() {
                let e = z.by_index(i).unwrap();
                let ename = e.name().unwrap();
                if ename.starts_with("xl/media/") && ename.ends_with(".jpeg") {
                    assert_eq!(
                        e.compression(),
                        zip::CompressionMethod::Stored,
                        "insert_picture jpeg must be Stored"
                    );
                    found_jpg = true;
                }
            }
            assert!(found_jpg, "expected inserted jpeg in standalone package");
        }

        // Verify compression methods in combined workbook package
        {
            let mut z = zip::ZipArchive::new(std::fs::File::open(&path).unwrap()).unwrap();
            let mut media_count = 0usize;
            for i in 0..z.len() {
                let e = z.by_index(i).unwrap();
                let name = e.name().unwrap().into_owned();
                if name.starts_with("xl/media/") {
                    assert_eq!(
                        e.compression(),
                        zip::CompressionMethod::Stored,
                        "media part {name} must use CompressionMethod::Stored"
                    );
                    media_count += 1;
                } else if matches!(
                    name.as_str(),
                    "xl/workbook.xml"
                        | "xl/worksheets/sheet1.xml"
                        | "xl/drawings/drawing1.xml"
                        | "xl/cellimages.xml"
                ) {
                    assert_eq!(
                        e.compression(),
                        zip::CompressionMethod::Deflated,
                        "XML part {name} must remain Deflated"
                    );
                }
            }
            assert!(
                media_count >= 3,
                "expected floating PNG + 2 DISPIMG media parts, got {media_count}"
            );
        }

        // Reload and verify lossless roundtrip of textbox + floating picture + cell images
        let (mut loaded, diag) = load_diag(&path).unwrap();
        assert!(!diag.has_fatal(), "{:?}", diag.problems);
        assert_eq!(loaded.sheets[0].textboxes.len(), 1);
        assert_eq!(loaded.sheets[0].textboxes[0].text, "Keep me alongside picture");
        assert_eq!(loaded.sheets[0].pictures.len(), 1);
        assert_eq!(loaded.sheets[0].pictures[0].rect, (4, 1, 7, 3));
        assert_eq!(loaded.cell_images["ID_CELL_PNG"].data.as_slice(), png.as_slice());
        assert_eq!(loaded.cell_images["ID_CELL_JPG"].data.as_slice(), jpg.as_slice());

        // Move floating picture + add a second floating JPEG + retire one cell image in a single save
        loaded.sheets[0].pictures[0].rect = (5, 2, 8, 4);
        loaded.sheets[0].pictures.push(crate::pic::Picture {
            rect: (10, 1, 12, 3),
            off: [0; 4],
            part: crate::pic_write::memory_part(&jpg, "jpeg"),
            data: Some(std::sync::Arc::new(jpg.clone())),
            ext: "jpeg".into(),
            name: "FloatingJpg".into(),
            rot_deg: 0.0,
            crop: [0.0; 4],
            ..Default::default()
        });
        loaded.sheets[0].pictures_dirty = true;
        loaded.cell_images.remove("ID_CELL_JPG");
        loaded.retired_cell_images.insert("ID_CELL_JPG".into());
        loaded.sheets[0].remove(2, 0);

        let receipt = save_atomic_with_receipt(&path, &loaded).unwrap();
        receipt.adopt_document(&mut loaded, &path, true);
        verify_saved_package(&path).unwrap();

        let (reloaded, diag2) = load_diag(&path).unwrap();
        assert!(!diag2.has_fatal(), "{:?}", diag2.problems);
        assert_eq!(reloaded.sheets[0].textboxes.len(), 1);
        assert_eq!(reloaded.sheets[0].pictures.len(), 2);
        assert_eq!(reloaded.sheets[0].pictures[0].rect, (5, 2, 8, 4));
        assert_eq!(reloaded.sheets[0].pictures[1].rect, (10, 1, 12, 3));
        assert!(reloaded.cell_images.contains_key("ID_CELL_PNG"));
        assert!(!reloaded.cell_images.contains_key("ID_CELL_JPG"));

        let mut z = zip::ZipArchive::new(std::fs::File::open(&path).unwrap()).unwrap();
        for i in 0..z.len() {
            let e = z.by_index(i).unwrap();
            let ename = e.name().unwrap();
            if ename.starts_with("xl/media/") {
                assert_eq!(
                    e.compression(),
                    zip::CompressionMethod::Stored,
                    "re-saved media part {ename} must remain Stored"
                );
            }
        }
    }

    #[test]
    fn bypass_media_and_view_save_preserves_trusted_parts_and_still_catches_corruption() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bypass-trusted-media.xlsx");

        // Build 6 distinct ~800 KiB PNG-headed blobs (~4.8 MiB total) so both
        // `trusted_parts` bypass preservation AND parallel untrusted verification (>=4 entries, >=4 MiB) run.
        let make_blob = |seed: u8, len: usize| -> Vec<u8> {
            let mut out = Vec::with_capacity(len);
            out.extend_from_slice(&[
                0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49,
                0x48, 0x44, 0x52, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x04,
            ]);
            let mut state = (seed as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xA5A5_5A5A;
            while out.len() < len {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                out.push((state >> 32) as u8);
            }
            out
        };

        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(42.0), formula: None });
        let mut expected_media_parts = Vec::new();
        for idx in 0..6u8 {
            let bytes = make_blob(idx + 1, 800 * 1024);
            let part = crate::pic_write::memory_part(&bytes, "png");
            expected_media_parts.push(part.clone());
            wb.sheets[0].pictures.push(crate::pic::Picture {
                rect: (idx as u32 * 2, 1, idx as u32 * 2 + 1, 2),
                off: [0; 4],
                part,
                data: Some(std::sync::Arc::new(bytes)),
                ext: "png".into(),
                name: format!("Blob{idx}"),
                rot_deg: 0.0,
                crop: [0.0; 4],
                ..Default::default()
            });
        }
        wb.sheets[0].pictures_dirty = true;
        save_atomic(&path, &wb).unwrap();

        let (mut loaded, diag) = load_diag(&path).unwrap();
        assert!(!diag.has_fatal(), "{:?}", diag.problems);
        assert_eq!(loaded.sheets[0].pictures.len(), 6);
        assert!(loaded.package_revision.template(None).is_some());

        // Scenario 1: `can_bypass && !patched` view-only edit (deferred virtual-base Stage 3)
        loaded.sheets[0].zoom_scale = 125;
        loaded.sheets[0].view_dirty = true;
        let view_out = dir.path().join("view-only-out.xlsx");
        let mut cow_view = std::borrow::Cow::Borrowed(&loaded);
        let write_view = save_plain_base(&view_out, &mut cow_view, None).unwrap();
        assert!(!write_view.used_delta, "view-only edit should bypass cell delta");
        for part in &expected_media_parts {
            assert!(
                write_view.trusted_parts.contains_key(part),
                "view-only bypass must preserve trusted_parts for {part}"
            );
        }
        assert!(
            write_view.trusted_parts.contains_key("xl/worksheets/sheet1.xml"),
            "view-only Stage 3 worksheet commit must record verified worksheet sig"
        );
        verify_saved_package_against(&view_out, Some(&write_view.trusted_parts), None).unwrap();

        // Scenario 2: `can_bypass && !patched` picture move + new PNG insert (single-pass virtual base)
        loaded.sheets[0].view_dirty = false;
        loaded.sheets[0].pictures[0].rect = (20, 2, 22, 4);
        let extra_png = make_blob(99, 64 * 1024);
        let extra_part = crate::pic_write::memory_part(&extra_png, "png");
        loaded.sheets[0].pictures.push(crate::pic::Picture {
            rect: (24, 1, 26, 3),
            off: [0; 4],
            part: extra_part.clone(),
            data: Some(std::sync::Arc::new(extra_png)),
            ext: "png".into(),
            name: "ExtraPng".into(),
            rot_deg: 0.0,
            crop: [0.0; 4],
            ..Default::default()
        });
        loaded.sheets[0].pictures_dirty = true;
        let pic_out = dir.path().join("pic-only-out.xlsx");
        let mut cow_pic = std::borrow::Cow::Borrowed(&loaded);
        let write_pic = save_plain_base(&pic_out, &mut cow_pic, None).unwrap();
        assert!(!write_pic.used_delta);
        for part in &expected_media_parts {
            assert!(
                write_pic.trusted_parts.contains_key(part),
                "picture-only bypass must preserve raw-copied media trust for {part}"
            );
        }
        assert!(
            write_pic.trusted_parts.contains_key(&extra_part),
            "newly written Stored PNG {extra_part} must be recorded in trusted_parts"
        );
        assert!(
            !write_pic.trusted_parts.contains_key("xl/drawings/drawing1.xml"),
            "overwritten drawing XML must remain untrusted so verify_saved_zip_reader verifies it"
        );
        verify_saved_package_against(&pic_out, Some(&write_pic.trusted_parts), None).unwrap();
        // Also exercise parallel untrusted `verify_saved_package` (>=4 entries, >=4 MiB)
        verify_saved_package(&pic_out).unwrap();

        // Scenario 3: Sheet rename bypass (`PreparedBase::try_move_into`) preserves all 7 pictures
        let receipt = save_atomic_with_receipt(&path, &loaded).unwrap();
        receipt.adopt_document(&mut loaded, &path, true);
        loaded.sheets[0].name = "Photos".into();
        let receipt2 = save_atomic_with_receipt(&path, &loaded).unwrap();
        receipt2.adopt_document(&mut loaded, &path, true);
        let (renamed, diag_ren) = load_diag(&path).unwrap();
        assert!(!diag_ren.has_fatal(), "{:?}", diag_ren.problems);
        assert_eq!(renamed.sheets[0].name, "Photos");
        assert_eq!(renamed.sheets[0].pictures.len(), 7);
        assert_eq!(renamed.sheets[0].pictures[0].rect, (20, 2, 22, 4));

        // Scenario 4: Flip a byte inside a Stored PNG payload -> parallel untrusted verify MUST fail!
        let corrupt = dir.path().join("corrupted-stored-png.xlsx");
        std::fs::copy(&pic_out, &corrupt).unwrap();
        let (data_start, data_len) = {
            let mut z = zip::ZipArchive::new(std::fs::File::open(&corrupt).unwrap()).unwrap();
            let raw = z.by_name(&extra_part).unwrap();
            assert_eq!(raw.compression(), zip::CompressionMethod::Stored);
            (raw.data_start().unwrap(), raw.size())
        };
        assert!(data_len > 128);
        {
            use std::io::{Read, Seek, SeekFrom, Write};
            let mut f = std::fs::OpenOptions::new().read(true).write(true).open(&corrupt).unwrap();
            f.seek(SeekFrom::Start(data_start + 64)).unwrap();
            let mut byte = [0u8; 1];
            f.read_exact(&mut byte).unwrap();
            byte[0] ^= 0xFF;
            f.seek(SeekFrom::Start(data_start + 64)).unwrap();
            f.write_all(&byte).unwrap();
        }
        let err = verify_saved_package(&corrupt).unwrap_err();
        assert!(
            format!("{err:#}").contains(&extra_part),
            "parallel verify_saved_package must reject corrupted Stored media part {extra_part}, got: {err:#}"
        );
        // Same trusted map as the writer. A direct check has no later copy pass.
        let strict = verify_saved_package_against(&corrupt, Some(&write_pic.trusted_parts), None)
            .expect_err("a modified Stored entry must not pass on the production map");
        assert!(format!("{strict:#}").contains(&extra_part), "{strict:#}");

        // The ordinary save path stages the same checks for the existing retain read.
        for (file, valid) in [(&pic_out, true), (&corrupt, false)] {
            for small_buffers in [true, false] {
                let mut checks = StoredImages::default();
                verify_staged_package(
                    file,
                    Some(&write_pic.trusted_parts),
                    None,
                    Some(&mut checks),
                )
                .unwrap();
                assert!(checks.remaining.iter().any(|item| item.name == extra_part));
                let result = if small_buffers {
                    let retained = dir.path().join(format!("retained-{valid}.tmp"));
                    stream_copy_with_sha256(file, &retained, &mut checks).map(|_| ())
                } else {
                    checks
                        .update(&std::fs::read(file).unwrap())
                        .and_then(|()| checks.finish())
                };
                assert_eq!(
                    result.is_ok(),
                    valid,
                    "{file:?} {small_buffers}: {result:?}"
                );
                if let Err(e) = result {
                    assert!(format!("{e:#}").contains(&extra_part), "{e:#}");
                }
            }
        }
    }

    #[test]
    fn large_same_vol_retain_pipeline_isolates_baseline_and_detects_external_edits() {
        use sha2::{Digest, Sha256};

        struct LimitGuard;
        impl Drop for LimitGuard {
            fn drop(&mut self) {
                TEST_ASYNC_MAX_BYTES.with(|c| c.set(None));
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large-same-vol.xlsx");

        // Force `same_vol && staged.len() > async_max_bytes` branch (`retain_and_sync_large_same_vol`)
        TEST_ASYNC_MAX_BYTES.with(|c| c.set(Some(1024)));
        let _guard = LimitGuard;

        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Text("v1".into()), formula: None });
        let r1 = save_atomic_with_receipt(&path, &wb).unwrap();
        assert!(
            std::fs::metadata(&path).unwrap().len() > 1024,
            "fixture must exceed overridden threshold to hit large same_vol retain path"
        );
        r1.adopt_document(&mut wb, &path, true);

        let rev = wb
            .package_revision
            .snapshot(Some(&path))
            .expect("large same_vol save must populate package_revision");
        let saved_bytes = std::fs::read(&path).unwrap();
        let expected_digest: [u8; 32] = Sha256::digest(&saved_bytes).into();
        assert_eq!(rev.wait_digest(), Some(expected_digest));
        let retained_path = rev.preserved.ready_path().expect("retained base must be ready");
        assert_ne!(retained_path, path, "retained base must be isolated in private temp dir");
        assert_eq!(std::fs::read(&retained_path).unwrap(), saved_bytes);

        // Externally modify public file: retained baseline must stay untouched and next save MUST fail closed.
        let external_bytes = b"external-process-overwrote-file".to_vec();
        std::fs::write(&path, &external_bytes).unwrap();
        assert_eq!(
            std::fs::read(&retained_path).unwrap(),
            saved_bytes,
            "external overwrite must never mutate retained private base"
        );
        wb.sheets[0].set(0, 0, Cell { value: Value::Text("v2".into()), formula: None });
        let conflict = save_atomic_with_receipt(&path, &wb).unwrap_err();
        assert!(
            format!("{conflict:#}").contains("其他进程"),
            "external modification must be rejected by replace_verified, got: {conflict:#}"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            external_bytes,
            "rejected save must not overwrite external file"
        );

        // Also directly exercise the >= 16 MiB multi-threaded 3x1 MiB pipelined copy + SHA-256 helper.
        let big_src = dir.path().join("pipe-src.bin");
        let big_dst = dir.path().join("pipe-dst.bin");
        let mut big_payload = vec![0u8; 17 * 1024 * 1024 + 321];
        for (i, chunk) in big_payload.chunks_mut(8).enumerate() {
            let v = (i as u64).wrapping_mul(0x517C_C1B7_2722_0A95).to_le_bytes();
            let n = chunk.len();
            chunk.copy_from_slice(&v[..n]);
        }
        std::fs::write(&big_src, &big_payload).unwrap();
        let want_hash: [u8; 32] = Sha256::digest(&big_payload).into();
        // Reuse the same synthetic bytes to check both sides of chunk boundaries.
        // The normal writer supplies these ranges from the staged ZIP directory.
        let span = |name: &str, start: usize, end: usize| {
            let mut crc = flate2::Crc::new();
            crc.update(&big_payload[start..end]);
            StoredImage {
                name: name.to_owned(),
                start: start as u64,
                end: end as u64,
                expected: crc.sum(),
            }
        };
        let chunk = 1024 * 1024;
        let mut checks = StoredImages {
            remaining: vec![
                span("tail", 16 * chunk, big_payload.len()),
                span("across", chunk - 7, 2 * chunk + 2),
                span("first", 10, 111),
            ],
            ..Default::default()
        };
        let got_hash = retain_and_sync_large_same_vol(&big_src, &big_dst, &mut checks).unwrap();
        assert!(checks.remaining.is_empty());
        assert_eq!(got_hash, want_hash);
        assert_eq!(std::fs::read(&big_dst).unwrap(), big_payload);

        let mut shifted = span("across", chunk - 7, 2 * chunk + 2);
        shifted.expected ^= 1;
        let mut mismatched = StoredImages {
            remaining: vec![shifted],
            ..Default::default()
        };
        let second_dst = big_dst.with_extension("second");
        let err = retain_and_sync_large_same_vol(&big_src, &second_dst, &mut mismatched).unwrap_err();
        assert!(format!("{err:#}").contains("across"), "{err:#}");
        assert_eq!(std::fs::read(&big_src).unwrap(), big_payload);
    }

    #[test]
    fn nan_chart_and_float_metadata_save_receipt_converges_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nan-chart-converge.xlsx");

        // 1) Create a workbook with text + blank + numeric columns (reproducing charts over
        //    mixed tables that populate `f64::NAN` in `Series.vals`), save once, and adopt.
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "检查点".into();
        for (col, hdr) in ["序号", "检查说明", "数值A", "数值B", "判定"].iter().enumerate() {
            wb.sheets[0].set(
                0,
                col as u32,
                Cell {
                    value: Value::Text((*hdr).into()),
                    formula: None,
                },
            );
        }
        for row in 1..=5u32 {
            wb.sheets[0].set(row, 0, Cell { value: Value::Number(f64::from(row)), formula: None });
            wb.sheets[0].set(row, 1, Cell { value: Value::Text(format!("说明{row}").into()), formula: None });
            wb.sheets[0].set(row, 2, Cell { value: Value::Number(f64::from(row) * 10.0), formula: None });
            if row != 3 {
                wb.sheets[0].set(row, 3, Cell { value: Value::Number(f64::from(row) * 2.5), formula: None });
            }
            wb.sheets[0].set(row, 4, Cell { value: Value::Text("通过".into()), formula: None });
        }
        let initial_receipt = save_atomic_with_receipt(&path, &wb).unwrap();
        wb.dirty = false;
        initial_receipt.adopt_document(&mut wb, &path, true);
        assert!(!wb.dirty);

        let mut chart = crate::chart_write::chart_from_selection(
            &wb.sheets[0],
            &wb.sheets[0].name,
            (0, 0, 5, 4),
            "双轴组合对比图",
            crate::charts::ChartKind::Combo,
        );
        crate::charts::refresh_chart_from_sheets(
            &mut chart,
            &wb.sheets,
            0,
            Some(&wb.styles),
            wb.date_system,
        );
        let nan_slots: usize = chart
            .series
            .iter()
            .map(|s| s.vals.iter().filter(|v| v.is_nan()).count())
            .sum();
        assert!(nan_slots > 0, "mixed text/blank selection must produce f64::NAN slots");
        chart.series[0].xv = vec![1.0, f64::NAN, 3.0];
        chart.series[0].sizes = vec![f64::NAN, 5.0];
        chart.y_min = Some(f64::NAN);
        chart.x_axis.min = Some(f64::NAN);
        chart.style.border_width_pt = f32::NAN;
        chart.series[0].trendlines.push(crate::charts::Trendline {
            forward: f64::NAN,
            ..Default::default()
        });
        chart.series[0].error_bars = Some(crate::charts::ErrorBar {
            kind: crate::charts::ErrorBarKind::Fixed(f64::NAN),
            ..Default::default()
        });
        chart.ref_lines.push(crate::charts::ReferenceLine {
            label: "基准".into(),
            mode: crate::charts::RefLineMode::Fixed(f64::NAN),
            ..Default::default()
        });

        wb.sheets[0].charts.push(chart);
        wb.sheets[0].charts_dirty = true;
        wb.dirty = true;

        let r_create = save_atomic_with_receipt(&path, &wb).unwrap();
        wb.dirty = false;
        r_create.adopt_document(&mut wb, &path, true);
        assert!(!wb.dirty, "first save of NaN-bearing chart must clear wb.dirty");
        assert!(!wb.sheets[0].charts_dirty, "first save must clear charts_dirty");
        assert!(!wb.sheets[0].charts[0].content_dirty, "first save must clear content_dirty");
        assert!(!wb.sheets[0].charts[0].part.is_empty(), "chart part must be stamped");
        assert!(!wb.sheets[0].charts[0].drawing.is_empty(), "chart drawing must be stamped");

        // 2) Editing an existing NaN-bearing chart also converges cleanly on save, while a real
        //    concurrent edit (`NaN -> 42.0`) during save MUST keep `charts_dirty` and `wb.dirty`.
        wb.sheets[0].charts[0].title = "双轴组合对比图-更新".into();
        wb.sheets[0].charts[0].content_dirty = true;
        wb.sheets[0].charts_dirty = true;
        wb.dirty = true;
        let r_edit = save_atomic_with_receipt(&path, &wb).unwrap();
        wb.dirty = false;
        r_edit.adopt_document(&mut wb, &path, true);
        assert!(!wb.dirty, "editing existing NaN chart must converge cleanly");
        assert!(!wb.sheets[0].charts_dirty);
        assert!(!wb.sheets[0].charts[0].content_dirty);

        // Concurrent edit guard: snapshot captures NaN, live chart mutates NaN -> 42.0 before adopt.
        wb.sheets[0].charts[0].title = "并发编辑测试".into();
        wb.sheets[0].charts[0].content_dirty = true;
        wb.sheets[0].charts_dirty = true;
        wb.dirty = true;
        let r_concurrent = save_atomic_with_receipt(&path, &wb).unwrap();
        wb.dirty = false;
        let nan_pos = wb.sheets[0].charts[0]
            .series
            .iter()
            .enumerate()
            .find_map(|(si, s)| s.vals.iter().position(|v| v.is_nan()).map(|vi| (si, vi)))
            .expect("expected NaN slot");
        wb.sheets[0].charts[0].series[nan_pos.0].vals[nan_pos.1] = 42.0;
        r_concurrent.adopt_document(&mut wb, &path, true);
        assert!(wb.dirty, "concurrent NaN -> finite edit must preserve wb.dirty");
        assert!(wb.sheets[0].charts_dirty, "concurrent edit must preserve charts_dirty");
        assert!(wb.sheets[0].charts[0].content_dirty, "concurrent edit must preserve content_dirty");

        // 3) Reflexivity & inequality for other float-bearing model structs compared in save receipts.
        let mut page_nan = crate::page::PageSetup::default();
        page_nan.margins = [f32::NAN; 6];
        page_nan.watermark.font_size = f32::NAN;
        page_nan.watermark.angle_deg = f32::NAN;
        page_nan.watermark.opacity = f32::NAN;
        assert_eq!(page_nan, page_nan.clone());
        let mut page_finite = page_nan.clone();
        page_finite.margins[0] = 0.7;
        assert_ne!(page_nan, page_finite);

        let pic_nan = crate::pic::Picture {
            rect: (0, 0, 2, 2),
            off: [0; 4],
            part: "xl/media/image1.png".into(),
            data: None,
            ext: "png".into(),
            name: "图片 1".into(),
            rot_deg: f32::NAN,
            crop: [f32::NAN; 4],
            ..Default::default()
        };
        assert_eq!(pic_nan, pic_nan.clone());
        let mut pic_finite = pic_nan.clone();
        pic_finite.rot_deg = 15.0;
        assert_ne!(pic_nan, pic_finite);

        let mut tb_nan = crate::textbox::TextBox::default();
        tb_nan.size = f32::NAN;
        tb_nan.line_width_pt = f32::NAN;
        tb_nan.rot_deg = f32::NAN;
        tb_nan.adj1 = Some(f32::NAN);
        tb_nan.adj2 = Some(f32::NAN);
        assert_eq!(tb_nan, tb_nan.clone());
        let mut tb_finite = tb_nan.clone();
        tb_finite.adj1 = Some(0.25);
        assert_ne!(tb_nan, tb_finite);

        let cfvo_nan = crate::cf::Cfvo {
            exclusive: false,
            kind: crate::cf::CfvoKind::Num,
            val: f64::NAN,
            formula: String::new(),
        };
        assert_eq!(cfvo_nan, cfvo_nan.clone());
        assert_ne!(
            cfvo_nan,
            crate::cf::Cfvo {
                val: 1.0,
                ..cfvo_nan.clone()
            }
        );

        let axis_nan = crate::layout::Axis::new(f32::NAN);
        assert_eq!(axis_nan, crate::layout::Axis::new(f32::NAN));
        assert_ne!(axis_nan, crate::layout::Axis::new(20.0));
        let mut axis_span = crate::layout::Axis::new(20.0);
        axis_span.set_many([(0, 32.0)]);
        assert_ne!(axis_span, crate::layout::Axis::new(20.0));

        let rich_nan = crate::richtext::RichRun {
            size: Some(f32::NAN),
            ..crate::richtext::RichRun::plain("abc")
        };
        assert_eq!(rich_nan, rich_nan.clone());
        assert_ne!(
            rich_nan,
            crate::richtext::RichRun {
                size: Some(11.0),
                ..rich_nan.clone()
            }
        );

        let style_nan = crate::style::CellStyle {
            size: f32::NAN,
            ..Default::default()
        };
        assert_eq!(style_nan, style_nan.clone());
        assert_ne!(
            style_nan,
            crate::style::CellStyle {
                size: 11.0,
                ..Default::default()
            }
        );

        let theme_nan = crate::style_theme::ThemeRef {
            idx: 4,
            tint: f32::NAN,
        };
        assert_eq!(theme_nan, theme_nan.clone());
        assert_ne!(
            theme_nan,
            crate::style_theme::ThemeRef { idx: 4, tint: 0.5 }
        );

        let pat_nan = crate::style_ext::FillPattern {
            fg_theme: Some((1, f32::NAN)),
            bg_theme: Some((2, f32::NAN)),
            ..Default::default()
        };
        assert_eq!(pat_nan, pat_nan.clone());
        let diag_nan = crate::style_ext::DiagBorder {
            style: "thin".into(),
            color: [0, 0, 0],
            color_theme: Some((3, f32::NAN)),
            up: true,
            down: false,
        };
        assert_eq!(diag_nan, diag_nan.clone());

        // 4) BIFF8 in-place save receipt reconciliation with NaN-bearing chart & float metadata.
        let mut xls_wb = Workbook::new_blank();
        xls_wb.biff8_source = Some([0x11; 32]);
        xls_wb.sheets[0].set(0, 0, Cell { value: Value::Text("标签".into()), formula: None });
        xls_wb.sheets[0].set(0, 1, Cell { value: Value::Number(10.0), formula: None });
        let mut xls_chart = crate::chart_write::chart_from_selection(
            &xls_wb.sheets[0],
            &xls_wb.sheets[0].name,
            (0, 0, 1, 1),
            "XLS图",
            crate::charts::ChartKind::Column,
        );
        xls_chart.series[0].vals.push(f64::NAN);
        xls_wb.sheets[0].charts.push(xls_chart);
        xls_wb.sheets[0].charts_dirty = true;
        xls_wb.sheets[0].page = page_nan;
        xls_wb.sheets[0].page_dirty = true;
        xls_wb.sheets[0].pictures.push(pic_nan);
        xls_wb.sheets[0].pictures_dirty = true;
        xls_wb.sheets[0].textboxes.push(tb_nan);
        xls_wb.sheets[0].textboxes_dirty = true;
        xls_wb.sheets[0].rich.insert((0, 0), vec![rich_nan]);
        xls_wb.sheets[0].rich_dirty = true;
        let xls_receipt = SaveReceipt {
            biff8_source: Some([0x22; 32]),
            biff8_committed_sheet_dirty: xls_wb
                .sheets
                .iter()
                .map(|sh| (sh.identity, Biff8SheetDirtySnapshot::capture(sh)))
                .collect(),
            ..Default::default()
        };
        xls_wb.dirty = false;
        xls_receipt.apply_to(&mut xls_wb);
        assert!(!xls_wb.dirty, "BIFF8 save receipt with NaN chart/metadata must not stay dirty");
        assert!(!xls_wb.sheets[0].charts_dirty);
        assert!(!xls_wb.sheets[0].page_dirty);
        assert!(!xls_wb.sheets[0].pictures_dirty);
        assert!(!xls_wb.sheets[0].textboxes_dirty);
        assert!(!xls_wb.sheets[0].rich_dirty);
    }

    #[test]
    fn xlsx_open_position_and_active_sheet_roundtrip_and_zero_touch_guard() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger.xlsx");

        // 1) Fresh save with active_sheet = Some(1) writes activeTab="1" and tabSelected="1" on sheet 2 only.
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "2025年".into();
        wb.sheets[0].set(0, 0, Cell { value: Value::Text("旧年".into()), formula: None });
        wb.sheets.push(Sheet::new("2026年"));
        wb.sheets[1].set(0, 0, Cell { value: Value::Number(100.0), formula: None });
        wb.sheets.push(Sheet::new("Sheet1"));
        wb.sheets[2].set(0, 0, Cell { value: Value::Text("汇总".into()), formula: None });
        wb.active_sheet = Some(1);
        save_atomic(&path, &wb).unwrap();

        let wb_xml_1 = String::from_utf8(read_part(&path, "xl/workbook.xml").unwrap()).unwrap();
        assert_eq!(crate::patch::workbook_active_tab_xml(&wb_xml_1), Some(1));
        let sh1_xml_1 = String::from_utf8(read_part(&path, "xl/worksheets/sheet1.xml").unwrap()).unwrap();
        let sh2_xml_1 = String::from_utf8(read_part(&path, "xl/worksheets/sheet2.xml").unwrap()).unwrap();
        assert!(!sh1_xml_1.contains("tabSelected=\"1\""), "sheet1 must not keep tabSelected");
        assert!(sh2_xml_1.contains("tabSelected=\"1\""), "sheet2 must have tabSelected=1");

        let mut loaded = load(&path).unwrap();
        assert_eq!(loaded.active_sheet, Some(1));
        assert_eq!(loaded.effective_active_sheet(), 1);
        assert!(!loaded.active_sheet_dirty);

        // 2) Pure value edit with active_sheet_dirty = false MUST NOT touch xl/workbook.xml.
        let orig_wb_xml_bytes = read_part(&path, "xl/workbook.xml").unwrap();
        loaded.sheets[1].set(0, 0, Cell { value: Value::Number(200.0), formula: None });
        loaded.dirty = true;
        let receipt = save_atomic_with_receipt(&path, &loaded).unwrap();
        receipt.adopt_document(&mut loaded, &path, true);
        let after_val_wb_xml_bytes = read_part(&path, "xl/workbook.xml").unwrap();
        assert_eq!(
            orig_wb_xml_bytes, after_val_wb_xml_bytes,
            "pure value save without active_sheet_dirty must leave xl/workbook.xml byte-identical"
        );

        // 3) Switching active_sheet + active_sheet_dirty = true patches activeTab and flips tabSelected.
        loaded.active_sheet = Some(2);
        loaded.active_sheet_dirty = true;
        loaded.sheets[2].set(1, 0, Cell { value: Value::Number(300.0), formula: None });
        loaded.dirty = true;
        let receipt2 = save_atomic_with_receipt(&path, &loaded).unwrap();
        receipt2.adopt_document(&mut loaded, &path, true);
        assert!(!loaded.active_sheet_dirty, "adopt_document must clear active_sheet_dirty");

        let wb_xml_2 = String::from_utf8(read_part(&path, "xl/workbook.xml").unwrap()).unwrap();
        assert_eq!(crate::patch::workbook_active_tab_xml(&wb_xml_2), Some(2));
        let sh2_xml_2 = String::from_utf8(read_part(&path, "xl/worksheets/sheet2.xml").unwrap()).unwrap();
        let sh3_xml_2 = String::from_utf8(read_part(&path, "xl/worksheets/sheet3.xml").unwrap()).unwrap();
        assert!(!sh2_xml_2.contains("tabSelected=\"1\""), "old active sheet must clear tabSelected");
        assert!(sh3_xml_2.contains("tabSelected=\"1\""), "new active sheet must gain tabSelected");

        // 4) Inject Excel-style frozen pane topLeftCell & activeCell into sheet3.xml and verify load.
        let patched_sh3 = sh3_xml_2.replace(
            "<sheetView workbookViewId=\"0\" tabSelected=\"1\"/>",
            "<sheetView workbookViewId=\"0\" tabSelected=\"1\" topLeftCell=\"A1\">\
             <pane ySplit=\"2\" topLeftCell=\"A50\" activePane=\"bottomLeft\" state=\"frozen\"/>\
             <selection pane=\"topLeft\" activeCell=\"A1\" sqref=\"A1\"/>\
             <selection pane=\"bottomLeft\" activeCell=\"C55\" sqref=\"C55\"/>\
             </sheetView>",
        );
        assert_ne!(patched_sh3, sh3_xml_2, "expected sheetView tag in fresh sheet3.xml");
        crate::patch::append_entry(&path, "xl/worksheets/sheet3.xml", patched_sh3.as_bytes()).unwrap();

        let reopened = load(&path).unwrap();
        assert_eq!(reopened.active_sheet, Some(2));
        assert_eq!(reopened.sheets[2].freeze, Some((2, 0)));
        assert_eq!(reopened.sheets[2].open_top_left, Some((49, 0)));
        assert_eq!(reopened.sheets[2].open_active_cell, Some((54, 2)));

        // 5) Hidden active_sheet falls back to first visible sheet.
        let mut hidden_check = reopened;
        hidden_check.sheets[2].hidden = true;
        assert_eq!(hidden_check.effective_active_sheet(), 0);
    }

    #[test]
    fn office_source_lazy_simple_biff_and_normalized_accept_rebase_and_save() {
        use crate::cell_shift_patch::CellShiftOverlay;
        use crate::office_compat::Source;
        use crate::sync::OoxmlSaveRevision;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("office_shared.xls");
        let mut seed = Workbook::new_blank();
        seed.sheets[0].set(0, 0, Cell { value: Value::Number(10.0), formula: None });
        save_atomic(&path, &seed).unwrap();
        let d0 = binary::native::digest(&path).unwrap();

        let attach_lazy = |wb: &mut Workbook, digest: [u8; 32]| {
            wb.package_revision.set(None);
            wb.biff8_source = None;
            wb.office_source = Some(std::sync::Arc::new(Source::lazy_simple_biff(
                digest,
                path.clone(),
            )));
            wb.load_incomplete = false;
        };

        let mut host = load(&path).unwrap();
        let mut guest = load(&path).unwrap();
        attach_lazy(&mut host, d0);
        attach_lazy(&mut guest, d0);
        assert_eq!(host.shared_disk_digest_for_current_path(), Some(d0));
        assert_eq!(host.try_shared_disk_digest_for_current_path(), Some(d0));
        let ov0 = CellShiftOverlay::capture(&host);
        assert!(ov0.wire_valid());
        assert_eq!(ov0.ooxml_source(), Some(d0));

        // Host saves D0 -> D1 (simple_biff_receipt advances office_source.original_digest).
        host.sheets[0].set(0, 0, Cell { value: Value::Number(20.0), formula: None });
        guest.sheets[0].set(0, 0, Cell { value: Value::Number(20.0), formula: None });
        let r1 = save_atomic_with_receipt(&path, &host).unwrap();
        r1.adopt_document(&mut host, &path, true);
        let d1 = host.shared_disk_digest_for_current_path().unwrap();
        assert_ne!(d0, d1);
        assert_eq!(host.office_source.as_ref().unwrap().original_digest, d1);

        // Guest accepts D0 -> D1.
        assert!(!guest.accept_shared_ooxml_revision(OoxmlSaveRevision {
            previous: [0x12; 32],
            saved: d1,
        }));
        assert!(guest.accept_shared_ooxml_revision(OoxmlSaveRevision {
            previous: d0,
            saved: d1,
        }));
        assert!(!guest.accept_shared_ooxml_revision(OoxmlSaveRevision {
            previous: d0,
            saved: d1,
        }));
        assert_eq!(guest.shared_disk_digest_for_current_path(), Some(d1));

        // Guest promotes, edits B1=30, saves D1 -> D2 cleanly.
        guest.sheets[0].set(0, 1, Cell { value: Value::Number(30.0), formula: None });
        let r2 = save_atomic_with_receipt(&path, &guest).unwrap();
        r2.adopt_document(&mut guest, &path, true);
        let d2 = guest.shared_disk_digest_for_current_path().unwrap();
        assert_ne!(d1, d2);
        let reopened = load(&path).unwrap();
        assert_eq!(reopened.sheets[0].value(0, 0), Value::Number(20.0));
        assert_eq!(reopened.sheets[0].value(0, 1), Value::Number(30.0));

        // Host rebases D1 -> D2 and saves D2 -> D3.
        assert!(!host.rebase_shared_ooxml_disk_base(d2, Some([0x34; 32])));
        assert!(host.rebase_shared_ooxml_disk_base(d2, Some(d1)));
        assert!(!host.rebase_shared_ooxml_disk_base(d2, Some(d2)));
        host.sheets[0].set(0, 1, Cell { value: Value::Number(30.0), formula: None });
        host.sheets[0].set(0, 2, Cell { value: Value::Number(40.0), formula: None });
        let r3 = save_atomic_with_receipt(&path, &host).unwrap();
        r3.adopt_document(&mut host, &path, true);
        let d3 = host.shared_disk_digest_for_current_path().unwrap();
        assert_ne!(d2, d3);
        assert_eq!(load(&path).unwrap().sheets[0].value(0, 2), Value::Number(40.0));

        // External overwrite is still rejected on office_source.
        let mut ext = load(&path).unwrap();
        ext.sheets[0].set(2, 0, Cell { value: Value::Number(777.0), formula: None });
        save_atomic(&path, &ext).unwrap();
        let ext_bytes = std::fs::read(&path).unwrap();
        assert!(guest.rebase_shared_ooxml_disk_base(d3, Some(d2)));
        guest.sheets[0].set(2, 1, Cell { value: Value::Number(888.0), formula: None });
        let err = save_atomic_with_receipt(&path, &guest).unwrap_err();
        assert!(err.to_string().contains("其他进程"), "{err}");
        assert_eq!(std::fs::read(&path).unwrap(), ext_bytes);

        // Provider-backed normalized office_source (has_normalized=true, simple_biff_source=false):
        // rebasing sets delegated_full_rewrite so saving never reuses stale D0 normalized sheet XML.
        let norm_dir = tempfile::tempdir().unwrap();
        let norm_path = norm_dir.path().join("source.xlsx");
        let mut norm_seed = Workbook::new_blank();
        norm_seed.sheets[0].set(0, 0, Cell { value: Value::Number(10.0), formula: None });
        save_atomic(&norm_path, &norm_seed).unwrap();
        let mut norm_wb = load(&norm_path).unwrap();
        norm_wb.path = Some(dir.path().join("provider.et"));
        norm_wb.office_source = Some(std::sync::Arc::new(Source {
            original_digest: [0xA1; 32],
            normalized: norm_path,
            has_normalized: true,
            attachments: None,
            native_properties: None,
            simple_biff_source: false,
            wps_origin: true,
            password_mode: None,
            delegated_full_rewrite: false,
            _directory: Some(std::sync::Arc::new(norm_dir)),
        }));
        norm_wb.sheets[0].set(0, 0, Cell { value: Value::Number(999.0), formula: None });
        norm_wb.clear_clean_snapshot_dirty_flags();
        assert!(norm_wb.rebase_shared_ooxml_disk_base([0xB2; 32], Some([0xA1; 32])));
        assert!(norm_wb.office_source.as_ref().unwrap().delegated_full_rewrite);
        let export_xlsx = dir.path().join("from_rebased_provider.xlsx");
        save_atomic(&export_xlsx, &norm_wb).unwrap();
        assert_eq!(
            load(&export_xlsx).unwrap().sheets[0].value(0, 0),
            Value::Number(999.0),
            "rebased provider office_source must rewrite live cells instead of copying stale normalized XML"
        );

        // Simple normalized office_source clears its stale normalized cache on accept.
        let simple_dir = tempfile::tempdir().unwrap();
        let simple_norm = simple_dir.path().join("source.xlsx");
        save_atomic(&simple_norm, &norm_seed).unwrap();
        let mut simple_wb = load(&simple_norm).unwrap();
        simple_wb.path = Some(dir.path().join("simple_norm.xls"));
        simple_wb.office_source = Some(std::sync::Arc::new(Source {
            original_digest: [0xC1; 32],
            normalized: simple_norm,
            has_normalized: true,
            attachments: None,
            native_properties: None,
            simple_biff_source: true,
            wps_origin: false,
            password_mode: None,
            delegated_full_rewrite: false,
            _directory: Some(std::sync::Arc::new(simple_dir)),
        }));
        assert!(simple_wb.accept_shared_ooxml_revision(OoxmlSaveRevision {
            previous: [0xC1; 32],
            saved: [0xC2; 32],
        }));
        let updated = simple_wb.office_source.as_ref().unwrap();
        assert_eq!(updated.original_digest, [0xC2; 32]);
        assert!(!updated.has_normalized);
        assert!(updated._directory.is_none());
    }

    // 已登记的历史用例名保留；长时间拒绝替换时，降级为提示另存并留住原件。
    #[test]
    fn replace_error_1175_and_1176_retry_fallback_and_confirmed_lock_probe() {
        struct ClearReplaceErr;
        impl Drop for ClearReplaceErr {
            fn drop(&mut self) {
                TEST_REPLACE_ERR.with(|c| c.set(None));
            }
        }
        let _guard = ClearReplaceErr;

        for code in [5, 32, 33, 1175, 1176] {
            assert!(
                is_retryable_replace_lock_error(&std::io::Error::from_raw_os_error(code)),
                "os error {code} must be retryable"
            );
        }
        for code in [2, 3, 53, 64, 112] {
            assert!(
                !is_retryable_replace_lock_error(&std::io::Error::from_raw_os_error(code)),
                "os error {code} must not be classified as lock error"
            );
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("smb_1175.xlsx");
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(1.0), formula: None });
        save_atomic(&path, &wb).unwrap();

        // 1) Transient os error 1175 (2 failures) succeeds via backoff retry loop.
        let mut wb1 = load(&path).unwrap();
        wb1.sheets[0].set(0, 0, Cell { value: Value::Number(11.0), formula: None });
        TEST_REPLACE_ERR.with(|c| c.set(Some((1175, 2))));
        save_atomic(&path, &wb1).expect("transient 1175 must recover via retry");
        TEST_REPLACE_ERR.with(|c| c.set(None));
        assert_eq!(load(&path).unwrap().sheets[0].value(0, 0), Value::Number(11.0));

        // 2) Persistent errors: one attempt plus eight retries. Never open the target to stream a replacement.
        #[cfg(windows)]
        for (code, val) in [(1175, 22.0), (1176, 33.0)] {
            let mut w = load(&path).unwrap();
            w.sheets[0].set(0, 0, Cell { value: Value::Number(val), formula: None });
            TEST_REPLACE_ERR.with(|c| c.set(Some((code, 20))));
            let before = std::fs::read(&path).unwrap();
            let err = save_atomic(&path, &w).unwrap_err();
            assert!(err.to_string().contains("另存"), "{err:#}");
            assert_eq!(TEST_REPLACE_ERR.with(|c| c.take()), Some((code, 11)));
            assert_eq!(std::fs::read(&path).unwrap(), before);
            assert_eq!(load(&path).unwrap().sheets[0].value(0, 0), Value::Number(11.0));
            assert_eq!(w.sheets[0].value(0, 0), Value::Number(val));
        }

        // 3) classify_replace_failure: os error 5 / 1175 / 1176 / 32 with active lock + `~$` owner "张三"
        //    must return SaveOccupiedError { owner: Some("张三") }; without active lock, must NOT.
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;

            let mut owner_buf = vec![0x20u8; 165];
            owner_buf[0] = 0;
            let units: Vec<u16> = "张三".encode_utf16().collect();
            owner_buf[55..57].copy_from_slice(&(units.len() as u16).to_le_bytes());
            for (i, u) in units.iter().enumerate() {
                owner_buf[57 + 2 * i..59 + 2 * i].copy_from_slice(&u.to_le_bytes());
            }
            std::fs::write(dir.path().join("~$smb_1175.xlsx"), owner_buf).unwrap();

            {
                let _lock = std::fs::File::options()
                    .read(true)
                    .write(true)
                    .share_mode(1)
                    .open(&path)
                    .unwrap();
                for code in [5, 32, 1175, 1176] {
                    let err = classify_replace_failure(&path, std::io::Error::from_raw_os_error(code));
                    let occ = err
                        .chain()
                        .find_map(|c| c.downcast_ref::<SaveOccupiedError>())
                        .unwrap_or_else(|| {
                            panic!("os error {code} with active lock must produce SaveOccupiedError: {err:#}")
                        });
                    assert_eq!(occ.owner.as_deref(), Some("张三"));
                    assert!(occ.detail.contains("占用者：张三"), "{}", occ.detail);
                    assert!(occ.detail.contains("打开占用"), "{}", occ.detail);
                }
            }

            // Without an active lock (even with orphaned `~$` file), os error 5 stays PermissionDenied
            // and AlreadyExists stays digest conflict (NEVER SaveOccupiedError).
            let denied = classify_replace_failure(&path, std::io::Error::from_raw_os_error(5));
            assert!(
                denied.chain().find_map(|c| c.downcast_ref::<SaveOccupiedError>()).is_none(),
                "unconfirmed os error 5 must NOT return SaveOccupiedError: {denied:#}"
            );
            assert!(
                denied
                    .chain()
                    .find_map(|c| c.downcast_ref::<std::io::Error>())
                    .is_some_and(|e| e.raw_os_error() == Some(5))
            );
            let conflict = classify_replace_failure(
                &path,
                std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "原文件已被其他进程修改，请重新打开或另存副本",
                ),
            );
            assert!(conflict.chain().find_map(|c| c.downcast_ref::<SaveOccupiedError>()).is_none());
            assert!(conflict.to_string().contains("其他进程"));
            assert!(!conflict.to_string().contains("打开占用"));
        }
    }

    #[test]
    fn h3_save_receipt_keeps_protection_dirty_on_concurrent_file_sharing_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("h3_file_sharing.xlsx");
        let mut wb = Workbook::new_blank();
        wb.file_sharing = Some(crate::file_sharing::FileSharing::with_sha512_password(
            false,
            "Alice".into(),
            "first-mod-pw",
        ));
        wb.protection_dirty = true;
        let receipt = save_atomic_with_receipt(&path, &wb).unwrap();

        // Concurrent modification of `wb.file_sharing` while save was in flight:
        // adopting the older receipt MUST keep `protection_dirty = true` and `wb.dirty = true`.
        let mut concurrent = wb.clone();
        concurrent.dirty = false;
        concurrent.file_sharing = Some(crate::file_sharing::FileSharing::with_sha512_password(
            true,
            "Alice".into(),
            "second-mod-pw",
        ));
        let _retired = receipt.adopt_document_disposing_old(&mut concurrent, &path, true);
        assert!(
            concurrent.protection_dirty,
            "SaveReceipt must not clear protection_dirty when live file_sharing changed concurrently"
        );
        assert!(
            concurrent.dirty,
            "workbook must remain dirty when concurrent file_sharing change was not yet saved"
        );

        // When persistent file_sharing policy matches (even if runtime `authorized` flipped),
        // adopting the receipt MUST clear `protection_dirty = false`.
        let mut matching = wb.clone();
        matching.dirty = false;
        let mut same_policy_unauth = crate::file_sharing::FileSharing::new(
            false,
            "Alice".into(),
            None,
        );
        same_policy_unauth.verifier = wb.file_sharing.as_ref().unwrap().verifier.clone();
        assert!(same_policy_unauth.requires_password());
        matching.file_sharing = Some(same_policy_unauth);
        let _retired2 = receipt.adopt_document_disposing_old(&mut matching, &path, true);
        assert!(
            !matching.protection_dirty,
            "SaveReceipt must clear protection_dirty when persistent file_sharing policy matches"
        );
        assert!(!matching.dirty);
    }

    #[test]
    fn h2_encrypted_in_memory_delta_preserves_calc_settings_and_refreshes_chart_cache() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("h2_enc_calc_chart.xlsx");
        let pw = "enc-h2-pw";
        let mut seed = Workbook::new_blank();
        seed.encryption = Some(crate::crypto::EncryptionSettings::new(pw));
        {
            let sh = &mut seed.sheets[0];
            sh.set(0, 0, Cell { value: Value::Text("月份".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("金额".into()), formula: None });
            sh.set(1, 0, Cell { value: Value::Text("一月".into()), formula: None });
            sh.set(1, 1, Cell { value: Value::Number(100.0), formula: None });
            sh.set(2, 0, Cell { value: Value::Text("二月".into()), formula: None });
            sh.set(2, 1, Cell { value: Value::Number(200.0), formula: None });
            let chart = crate::chart_write::chart_from_selection(
                sh,
                &sh.name,
                (0, 0, 2, 1),
                "月度金额",
                crate::charts::ChartKind::Column,
            );
            sh.charts.push(chart);
            sh.charts_dirty = true;
        }
        save_atomic(&path, &seed).unwrap();

        // Reload with password so decrypted_cache is hot (eligible for try_save_encrypted_delta_in_memory).
        let (mut wb, diag) = load_with_password_diag(&path, pw).unwrap();
        assert!(diag.is_complete());
        assert!(!wb.calc_manual);
        assert!(!wb.calc_iterate);
        assert_eq!(wb.sheets[0].charts.len(), 1);
        let chart_part = wb.sheets[0].charts[0].part.clone();
        assert!(!chart_part.is_empty());

        // Part A: Calc-settings-only edit (calc_manual + calc_iterate) must NOT be silently dropped.
        wb.calc_manual = true;
        wb.calc_iterate = true;
        wb.calc_max_iterations = 55;
        wb.calc_max_change = 0.004;
        wb.dirty = true;
        let r1 = save_atomic_with_receipt(&path, &wb).unwrap();
        r1.adopt_document(&mut wb, &path, true);

        let (reopened1, diag1) = load_with_password_diag(&path, pw).unwrap();
        assert!(diag1.is_complete());
        assert!(reopened1.calc_manual, "encrypted calc_manual must persist");
        assert!(reopened1.calc_iterate, "encrypted calc_iterate must persist");
        assert_eq!(reopened1.calc_max_iterations, 55);
        assert!((reopened1.calc_max_change - 0.004).abs() < 1e-9);

        // Part B: Editing a cell referenced by a chart must refresh <c:numCache> in xl/charts/chart1.xml.
        wb.sheets[0].set(1, 1, Cell { value: Value::Number(9876.0), formula: None });
        wb.dirty = true;
        let r2 = save_atomic_with_receipt(&path, &wb).unwrap();
        r2.adopt_document(&mut wb, &path, true);

        let plain = crate::crypto::decrypt(&path, pw).unwrap();
        let mut zip = zip::ZipArchive::new(std::io::Cursor::new(plain)).unwrap();
        let chart_xml = read_zip_text(&mut zip, &chart_part).unwrap();
        assert!(
            chart_xml.contains("<c:v>9876</c:v>"),
            "encrypted chart cache must refresh after source cell edit, got: {chart_xml}"
        );
    }

    #[test]
    fn m2_sweep_stale_saving_files_protects_active_in_process_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let name = "m2_concurrent.xlsx";
        let my_pid = std::process::id();
        let active_seq = 987_654_321u64;
        let abandoned_seq = 987_654_322u64;
        let active_tmp = dir.path().join(format!(".~{name}.saving-{my_pid}-{active_seq}"));
        let abandoned_tmp = dir.path().join(format!(".~{name}.saving-{my_pid}-{abandoned_seq}"));
        let old_time = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        for p in [&active_tmp, &abandoned_tmp] {
            let f = std::fs::File::create(p).unwrap();
            f.set_modified(old_time).unwrap();
        }

        // Register `active_tmp` as an active in-process save (e.g., sibling thread in slow SMB/AV retry >5s).
        let guard = ActiveSavingFileGuard::register(active_seq, &active_tmp);
        sweep_stale_saving_files(dir.path(), name, None);
        assert!(
            active_tmp.exists(),
            "sweep_stale_saving_files must NEVER delete an active in-process .saving-* temp file"
        );
        assert!(
            !abandoned_tmp.exists(),
            "unprotected stale .saving-* temp file must still be swept"
        );

        // Once the guard drops, stale cleanup works normally.
        drop(guard);
        sweep_stale_saving_files(dir.path(), name, None);
        assert!(
            !active_tmp.exists(),
            "after guard drops, aged .saving-* file must be swept"
        );
    }

    #[test]
    fn m314_saving_files_of_other_computers_are_never_reused_or_swept_early() {
        let dir = tempfile::tempdir().unwrap();
        let name = "ledger.xlsx";
        let pid = std::process::id();
        let first = saving_file_name(name, 7);
        let second = saving_file_name(name, 7);
        assert_ne!(first, second, "same process and sequence must still differ");
        let rest = first.strip_prefix(".~ledger.xlsx.saving-").unwrap();
        assert_eq!(parse_saving_owner(rest), (true, Some(pid), Some(7)));
        assert!(rest.split('-').next().unwrap().parse::<u32>().is_err(), "older versions must see no owner");
        for len in [200, 216, 217, 235] {
            assert!(saving_file_name(&"表".repeat(len), 7).encode_utf16().count() <= 255, "{len}");
        }

        let plant = |file: String, age: u64| {
            let path = dir.path().join(file);
            let f = std::fs::File::create(&path).unwrap();
            f.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(age)).unwrap();
            path
        };
        let other = if local_host_tag() == "00000000" { "11111111" } else { "00000000" };
        let peer = plant(format!(".~{name}.saving-h{other}-{pid}-1-0000000a"), 600);
        let peer_other_pid = plant(format!(".~{name}.saving-h{other}-4294967294-1-0000000b"), 600);
        let old_peer = plant(format!(".~{name}.saving-h{other}-{pid}-2-0000000c"), 7 * 3600);
        let short = plant(format!(".~{name}.saving-h0000000d"), 600);
        let mine = plant(format!(".~{name}.saving-h{}-{pid}-987654331-0000000e", local_host_tag()), 60);
        let legacy = plant(format!(".~{name}.saving-{pid}-987654332"), 60);
        sweep_stale_saving_files(dir.path(), name, None);
        assert!(peer.exists() && peer_other_pid.exists() && short.exists());
        assert!(!old_peer.exists() && !mine.exists() && !legacy.exists());
    }

    #[test]
    fn m314_a_taken_saving_name_fails_the_save_and_keeps_the_other_file() {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                TEST_SAVING_NAME.with(|n| *n.borrow_mut() = None);
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let _reset = Reset;
        for existing in [false, true] {
            let path = dir.path().join(format!("ledger-{existing}.xlsx"));
            let peer = dir.path().join(format!(".~ledger-{existing}.xlsx.saving-peer"));
            let mut wb = Workbook::new_blank();
            wb.sheets[0].set(0, 0, Cell { value: Value::Number(11.0), formula: None });
            if existing {
                save_atomic(&path, &wb).unwrap();
            }
            let before = std::fs::read(&path).ok();
            std::fs::write(&peer, b"other workbook").unwrap();
            wb.sheets[0].set(0, 0, Cell { value: Value::Number(22.0), formula: None });
            TEST_SAVING_NAME
                .with(|n| *n.borrow_mut() = peer.file_name().map(|f| f.to_string_lossy().into_owned()));
            assert!(save_atomic(&path, &wb).is_err());
            assert_eq!(std::fs::read(&peer).unwrap(), b"other workbook");
            assert_eq!(std::fs::read(&path).ok(), before);
            TEST_SAVING_NAME.with(|n| *n.borrow_mut() = None);
            save_atomic(&path, &wb).unwrap();
            assert_eq!(load(&path).unwrap().sheet(0).value(0, 0), Value::Number(22.0));
            assert_eq!(std::fs::read(&peer).unwrap(), b"other workbook");
        }
    }

    #[test]
    fn m11_encrypted_xls_save_verification_runs_verify_biff8_stream() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m11_encrypted.xls");
        let pw = "xls-secret-2026";
        let mut wb = Workbook::new_blank();
        wb.encryption = Some(crate::crypto::EncryptionSettings::new(pw));
        wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Text("利润总额".into()),
                formula: None,
            },
        );
        wb.sheets[0].set(
            0,
            1,
            Cell {
                value: Value::Number(12345.5),
                formula: None,
            },
        );
        wb.sheets[0].set(
            1,
            1,
            Cell {
                value: Value::Number(24691.0),
                formula: Some("=B1*2".into()),
            },
        );

        // Valid encrypted .xls passes verify_biff8_stream + character font verification and reloads cleanly.
        save_atomic(&path, &wb).expect("encrypted .xls save must succeed");
        let reopened = load_with_password(&path, pw).unwrap();
        assert_eq!(reopened.sheets[0].value(0, 0), Value::Text("利润总额".into()));
        assert_eq!(reopened.sheets[0].value(0, 1), Value::Number(12345.5));

        // Verify that the decrypted Workbook stream passes verify_biff8_stream,
        // and that an oversized (>8224B) BIFF8 record header is rejected by verify_biff8_stream.
        let plain = crate::crypto::decrypt(&path, pw).unwrap();
        let package = crate::cfb::Compound::open(plain).unwrap();
        let mut stream = package.stream_by_path("Workbook").unwrap();
        crate::xls_read::verify_biff8_stream(&stream).expect("saved encrypted BIFF8 stream must be valid");
        // Append an oversized BIFF8 record header (type=0x00FC SST, len=8225 > 8224) before EOF.
        let bad_rec = [0xFC, 0x00, 0x21, 0x20]; // len = 0x2021 = 8225
        stream.splice(0..0, bad_rec);
        assert!(
            crate::xls_read::verify_biff8_stream(&stream).is_err(),
            "verify_biff8_stream must reject invalid/oversized BIFF8 stream"
        );
    }

    #[test]
    fn l2_save_atomic_resolves_deferred_target_and_enables_locked_fallback() {
        struct ClearReplaceErr;
        impl Drop for ClearReplaceErr {
            fn drop(&mut self) {
                TEST_REPLACE_ERR.with(|c| c.set(None));
            }
        }
        let _guard = ClearReplaceErr;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("l2_deferred_target.xlsx");
        let mut seed = Workbook::new_blank();
        seed.sheets[0].set(0, 0, Cell { value: Value::Number(1.0), formula: None });
        save_atomic(&path, &seed).unwrap();

        // 1) Unresolved deferred SaveTarget succeeds and rejects external modification cleanly.
        let deferred = SaveTarget::capture_deferred(&path).unwrap();
        assert!(deferred.is_deferred());
        assert!(deferred.expected_digest().is_none());

        let mut wb1 = load(&path).unwrap();
        wb1.sheets[0].set(0, 0, Cell { value: Value::Number(42.0), formula: None });
        save_snapshot_to_target(&deferred, wb1).unwrap();
        assert_eq!(load(&path).unwrap().sheets[0].value(0, 0), Value::Number(42.0));

        // Reusing stale deferred target after file changed must fail closed before overwriting.
        let mut wb_stale = load(&path).unwrap();
        wb_stale.sheets[0].set(0, 0, Cell { value: Value::Number(999.0), formula: None });
        assert!(save_snapshot_to_target(&deferred, wb_stale).is_err());
        assert_eq!(load(&path).unwrap().sheets[0].value(0, 0), Value::Number(42.0));

        // 2) Preserve this registered regression's identifier. With an unresolved deferred
        //    target, fall back to offering Save As after the last sharing violation.
        #[cfg(windows)]
        {
            let deferred_locked = SaveTarget::capture_deferred(&path).unwrap();
            assert!(deferred_locked.is_deferred());
            let mut wb2 = load(&path).unwrap();
            wb2.sheets[0].set(0, 0, Cell { value: Value::Number(88.0), formula: None });
            TEST_REPLACE_ERR.with(|c| c.set(Some((32, 20))));
            let err = save_snapshot_to_target(&deferred_locked, wb2.clone()).err().unwrap();
            assert!(err.to_string().contains("另存"), "{err:#}");
            assert_eq!(TEST_REPLACE_ERR.with(|c| c.take()), Some((32, 11)));
            assert_eq!(load(&path).unwrap().sheets[0].value(0, 0), Value::Number(42.0));
            save_snapshot_to_target(&deferred_locked, wb2).unwrap();
            assert_eq!(load(&path).unwrap().sheets[0].value(0, 0), Value::Number(88.0));
        }
    }
}

/// 把 calamine 的 Style 折成我们的 CellStyle（只保留看得见的部分）
fn convert_style(st: &calamine::Style) -> crate::style::CellStyle {
    let mut out = crate::style::CellStyle { size: 11.0, color: [0, 0, 0], ..Default::default() };
    if let Some(f) = &st.font {
        out.bold = matches!(f.weight, calamine::FontWeight::Bold);
        out.italic = matches!(f.style, calamine::FontStyle::Italic);
        out.underline = !matches!(f.underline, calamine::UnderlineStyle::None);
        out.double_underline = matches!(f.underline, calamine::UnderlineStyle::Double | calamine::UnderlineStyle::DoubleAccounting);
        out.accounting_underline = matches!(f.underline, calamine::UnderlineStyle::SingleAccounting | calamine::UnderlineStyle::DoubleAccounting);
        out.strikethrough = f.strikethrough;
        if let Some(n) = &f.name {
            out.font = crate::style::normalize_font(n);
        }
        if let Some(sz) = f.size {
            out.size = sz as f32;
        }
        if let Some(c) = &f.color {
            out.color = [c.red, c.green, c.blue];
        }
    }
    if let Some(fill) = &st.fill {
        if !matches!(fill.pattern, calamine::FillPattern::None) {
            if let Some(c) = &fill.foreground_color {
                if !(c.red == 0 && c.green == 0 && c.blue == 0 && c.alpha == 0) {
                    out.fill = Some([c.red, c.green, c.blue]);
                }
            }
        }
    }
    if let Some(p) = &st.protection {
        out.locked = p.locked;
        out.hidden = p.hidden;
    }
    if let Some(a) = &st.alignment {
        out.halign = match a.horizontal {
            calamine::HorizontalAlignment::Left => 1,
            calamine::HorizontalAlignment::Center => 2,
            calamine::HorizontalAlignment::Right => 3,
            calamine::HorizontalAlignment::CenterContinuous => 4,
            calamine::HorizontalAlignment::Distributed => 5,
            _ => 0,
        };
        out.valign = match a.vertical {
            calamine::VerticalAlignment::Top => 1,
            calamine::VerticalAlignment::Center => 2,
            calamine::VerticalAlignment::Bottom => 3,
            _ => 0,
        };
        out.wrap = a.wrap_text;
        out.shrink_to_fit = a.shrink_to_fit;
        out.indent = a.indent.unwrap_or(0).min(15);
        out.vertical_text = matches!(a.text_rotation, calamine::TextRotation::Stacked);
        out.rotation = match a.text_rotation {
            calamine::TextRotation::Degrees(d) => {
                if d <= 90 {
                    d as i16
                } else {
                    90 - d as i16
                }
            }
            _ => 0,
        };
    }
    if let Some(bs) = &st.borders {
        let map = |b: &calamine::Border| crate::style::Border {
            style: match b.style {
                calamine::BorderStyle::None => 0,
                calamine::BorderStyle::Thin => 1,
                calamine::BorderStyle::Hair => 7,
                calamine::BorderStyle::DashDot => 8,
                calamine::BorderStyle::DashDotDot => 9,
                calamine::BorderStyle::MediumDashed => 10,
                calamine::BorderStyle::MediumDashDot => 11,
                calamine::BorderStyle::MediumDashDotDot => 12,
                calamine::BorderStyle::SlantDashDot => 13,
                calamine::BorderStyle::Medium => 2,
                calamine::BorderStyle::Thick => 3,
                calamine::BorderStyle::Double => 4,
                calamine::BorderStyle::Dashed => 5,
                calamine::BorderStyle::Dotted => 6,
                _ => 1,
            },
            color: b.color.map(|c| [c.red, c.green, c.blue]).unwrap_or([0, 0, 0]),
        };
        out.border = [map(&bs.left), map(&bs.right), map(&bs.top), map(&bs.bottom)];
    }
    if let Some(nf) = &st.number_format {
        if !nf.format_code.is_empty() && nf.format_code != "General" {
            out.format = nf.format_code.clone();
        }
    }
    out
}

/// 只读 OOXML 包里的一个部件，不解压整本工作簿。
/// 开始页用它取 `docProps/thumbnail.jpeg`；文件没有这个部件时返回 None。
pub fn read_part(path: &Path, name: &str) -> Option<Vec<u8>> {
    if crate::patch::stage_active_for(path) {
        return crate::patch::stage_read_part(path, name);
    }
    let file = std::fs::File::open(path).ok()?;
    let mut zip = zip::ZipArchive::new(file).ok()?;
    let mut entry = zip.by_name(name).ok()?;
    crate::fixups::read_zip_entry_limited(&mut entry, 4 * 1024 * 1024).ok()
}

#[cfg(test)]
#[test]
fn print_name_suffix_does_not_create_an_area_when_rotating_a_sheet() {
    use crate::{Cell, Sheet, Value, Workbook, fixups, print};
    let dir = tempfile::tempdir().unwrap();
    for (i, name) in ["DeptArea", "DeptPrint_Area", "DeptPrint_Titles"]
        .into_iter()
        .enumerate()
    {
        let mut w = Workbook::new_blank();
        w.sheets.push(Sheet::new("Other"));
        for (r, c, n) in [(0, 0, 412.), (1, 0, 21.), (1, 1, 43.)] {
            w.sheets[0].set(
                r,
                c,
                Cell {
                    value: Value::Number(n),
                    formula: None,
                },
            );
        }
        w.names.push((name.into(), None, "Other!$B$2:$C$5".into()));
        w.names_dirty = true;
        let p = dir.path().join(format!("user-{i}.xlsx"));
        save_atomic(&p, &w).unwrap();
        let check = |w: &Workbook| {
            assert!(w.names.iter().any(|n| n.0 == name && n.1.is_none()));
            for s in &w.sheets {
                assert_eq!(
                    (s.page.print_area, s.page.title_rows, s.page.title_cols),
                    (None, None, None)
                );
            }
            let layout = print::paginate(w.sheet(0), &print::effective_page_setup(w, 0));
            let ops = print::page_ops(w, 0, &layout, 0);
            for amount in ["412", "21", "43"] {
                assert!(
                    ops.texts.iter().any(|piece| piece.text == amount),
                    "{amount} {name}"
                );
            }
        };
        let bytes = std::fs::read(&p).unwrap();
        let plain = try_load_ooxml_from_memory(&p, &bytes, None)
            .unwrap()
            .unwrap()
            .0;
        check(&plain);
        let mut edit = load(&p).unwrap();
        check(&edit);
        edit.sheet_mut(0).page.landscape = true;
        edit.sheet_mut(0).page_dirty = true;
        edit.dirty = true;
        save_atomic(&p, &edit).unwrap();
        let read = load(&p).unwrap();
        assert!(read.sheet(0).page.landscape);
        check(&read);
        let xml =
            String::from_utf8(fixups::read_part_file(&p, "xl/workbook.xml").unwrap()).unwrap();
        assert!(
            xml.contains(name)
                && !xml.contains("_xlnm.Print_Area")
                && !xml.contains("_xlnm.Print_Titles")
        );
    }
    let input = r#"<workbook><sheets><sheet name="First"/><sheet name="Other"/></sheets><definedNames>
        <definedName name="Print_Area" localSheetId="0">First!$A$3:$B$6</definedName>
        <definedName name="_xlnm.Print_Titles" localSheetId="1">Other!$1:$2</definedName>
        <m:definedName xmlns:m="urn:extension" name="Print_Area" localSheetId="0">First!$F$6</m:definedName>
        <definedName name="Print_Area" localSheetId="bogus">First!$J$10</definedName>
    </definedNames><extLst><ext><definedName name="Print_Area" localSheetId="0">First!$K$11</definedName></ext></extLst></workbook>"#;
    let by_sheet = crate::page::parse_all_defined_names(input);
    assert_eq!(by_sheet.get(&0).unwrap().0, Some((2, 0, 5, 1)));
    assert_eq!(by_sheet.get(&1).unwrap().1, Some((0, 1)));
    for i in 0..=1 {
        assert_eq!(&crate::page::parse_defined_names(input, i), &by_sheet[&i]);
    }
}

#[cfg(test)]
#[test]
fn print_names_do_at_most_one_scan_per_disk_or_buffer_open() {
    use crate::{Sheet, Workbook, page};
    // 纯解析层同时测空输入、50、500。输入字节是工作量，不能等同磁盘 IO。
    for n in [0u32, 50, 500] {
        let mut xml = String::from("<workbook><sheets>");
        for i in 0..n {
            xml.push_str(&format!(r#"<sheet name="S{i}" sheetId="{}"/>"#, i + 1));
        }
        xml.push_str("</sheets><definedNames>");
        for i in 0..n {
            xml.push_str(&format!(r#"<definedName name="_xlnm.Print_Area" localSheetId="{i}">S{i}!$B$2:$C$5</definedName>"#));
        }
        xml.push_str("</definedNames></workbook>");
        let _ = page::take_print_scan_count();
        let map = page::parse_all_defined_names(&xml);
        assert_eq!(map.len(), n as usize);
        for i in 0..n {
            assert_eq!(map.get(&i).unwrap().0, Some((1, 1, 4, 2)));
        }
        let count = page::take_print_scan_count();
        assert!(count.0 <= 1 && count.1 <= xml.len());
        if n != 0 {
            assert_eq!(count, (1, xml.len()));
        }
        eprintln!(
            "formula-M06 parser sheets={n} calls={} bytes={}",
            count.0, count.1
        );
    }
    let dir = tempfile::tempdir().unwrap();
    for has in [true, false] {
        let mut w = Workbook::new_blank();
        w.sheets[0].name = "Page0".into();
        for i in 1..50 {
            w.sheets.push(Sheet::new(&format!("Page{i}")));
        }
        w.names
            .push(("OtherName".into(), None, "Page0!$B$2".into()));
        w.names_dirty = true;
        for (i, s) in w.sheets.iter_mut().enumerate() {
            if has {
                s.page.print_area = Some((1, 1, i as u32 + 4, 2));
                s.page.title_rows = Some((0, 0));
                s.page_dirty = true;
            }
        }
        let p = dir.path().join(format!("sheets-{has}.xlsx"));
        save_atomic(&p, &w).unwrap();
        let bytes = std::fs::read(&p).unwrap();
        let xml = crate::fixups::read_part_file(&p, "xl/workbook.xml").unwrap();
        for disk in [true, false] {
            let _ = page::take_print_scan_count();
            let read = if disk {
                load(&p).unwrap()
            } else {
                try_load_ooxml_from_memory(&p, &bytes, None)
                    .unwrap()
                    .unwrap()
                    .0
            };
            let (calls, volume) = page::take_print_scan_count();
            eprintln!(
                "formula-M06 open has={has} disk={disk} calls={calls} bytes={volume} xml={}",
                xml.len()
            );
            assert_eq!(read.sheets.len(), 50);
            for (s, r) in w.sheets.iter().zip(&read.sheets) {
                assert_eq!(s.name, r.name);
                assert_eq!(s.page.print_area, r.page.print_area);
                assert_eq!(s.page.title_rows, r.page.title_rows);
            }
            if has {
                assert_eq!((calls, volume), (1, xml.len()));
            } else {
                assert!(calls <= 1 && volume <= xml.len());
            }
        }
    }
}

#[cfg(test)]
mod m5p2c_o_save_cleanup;

#[cfg(test)]
mod m5p2d_chart_owner;

#[cfg(test)]
mod m5p2d_fresh;

#[cfg(test)]
mod m5p2d_height;

#[cfg(test)]
mod m5p2d_edits_218;

/// The display font is handled separately by implicit_display. The model
/// needs a real style for number formats or non-default protection bits.
fn custom_value_default(style: &crate::style::CellStyle) -> bool {
    !style.locked
        || style.hidden
        || (!style.format.is_empty() && !style.format.eq_ignore_ascii_case("General"))
}
