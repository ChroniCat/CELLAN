use crate::{doc_io::xls_bounds_guard, egui, SheetApp};
use sheetcore::csv::{self, Encoding};
use sheetcore::{
    external::{self, CsvOpts, Kind, Source},
    model::{DateSystem, Sheet, Workbook},
    style::StyleTable,
    undo::{self, Action, PreparedAction},
};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

struct Worker<T> {
    rx: Receiver<Result<T, String>>,
    cancelled: Arc<AtomicBool>,
}

impl<T: Send + 'static> Worker<T> {
    fn start(run: impl FnOnce(&AtomicBool) -> Result<T, String> + Send + 'static) -> Self {
        // A cancelled ready result is freed by its sender, outside the UI thread.
        let (tx, rx) = mpsc::sync_channel(0);
        let cancelled = Arc::new(AtomicBool::new(false));
        let flag = cancelled.clone();
        if std::thread::Builder::new()
            .name("cellan-csv-import".into())
            .spawn(move || {
                let result = run(&flag);
                if !flag.load(Ordering::Relaxed) {
                    let _ = tx.send(result);
                }
            })
            .is_err()
        {
            // rx observes Disconnected and surfaces an error cleanly without panicking.
        }
        Self { rx, cancelled }
    }

    fn poll(&self) -> Option<Result<T, String>> {
        match self.rx.try_recv() {
            Ok(result) => Some(result),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err("数据读取线程已退出".into())),
        }
    }
}

impl<T> Drop for Worker<T> {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

fn check_cancelled(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        Err("已取消".into())
    } else {
        Ok(())
    }
}

pub(super) struct ParsedCsv {
    pub preview_rows: Vec<Vec<String>>,
    pub row_count: usize,
    pub cols: usize,
    pub delim: char,
    pub encoding: Encoding,
    pub raw_bytes: Option<Arc<Vec<u8>>>,
    pub decoded_text: Option<Arc<str>>,
    pub utf8_verified: bool,
    /// 内容太大没有保留时，记下预览所用字节的摘要。确认导入要重新读文件，以此核对仍是同一份。
    pub source_digest: Option<[u8; 32]>,
}

/// 预览后留在内存里的内容上限。超过的文件在确认导入时重新读取。
const RETAIN_CAP: usize = 256 * 1024 * 1024;

const SOURCE_CHANGED_ERR: &str = "源文件在预览之后已被修改，请重新选择该文件并核对预览";

/// CSV 导入的文件体积上限（F30）：超过即拒绝，先校验再预分配，避免按文件长度无上限
/// `Vec::with_capacity` 在分配失败时直接 abort。UTF-16 解码另需约同等体积的文本。
pub(super) const MAX_CSV_IMPORT_BYTES: u64 = 2 * 1024 * 1024 * 1024;

fn csv_too_large_err(len: u64) -> String {
    format!(
        "CSV 文件过大（{:.1} GB），超过导入上限 {} GB，请拆分后再导入",
        len as f64 / (1024.0 * 1024.0 * 1024.0),
        MAX_CSV_IMPORT_BYTES / (1024 * 1024 * 1024)
    )
}

fn read_csv_bytes(path: &Path, cancel: &AtomicBool) -> Result<Vec<u8>, String> {
    let read_err = |e| format!("读不了 {}：{e}", path.display());
    let file = std::fs::File::open(path).map_err(read_err)?;
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    read_csv_bytes_capped(file, len, MAX_CSV_IMPORT_BYTES, cancel).map_err(|e| match e {
        CsvReadError::TooLarge(n) => csv_too_large_err(n),
        CsvReadError::Cancelled(msg) => msg,
        CsvReadError::Io(e) => read_err(e),
    })
}

#[derive(Debug)]
enum CsvReadError {
    TooLarge(u64),
    Cancelled(String),
    Io(std::io::Error),
}

fn read_csv_bytes_capped(
    file: impl Read,
    declared_len: u64,
    max: u64,
    cancel: &AtomicBool,
) -> Result<Vec<u8>, CsvReadError> {
    if declared_len > max {
        return Err(CsvReadError::TooLarge(declared_len));
    }
    let mut bytes = Vec::new();
    // 体积已校验；仍用 try_reserve，分配失败时给出提示而不是 abort。
    bytes
        .try_reserve_exact(declared_len as usize)
        .map_err(|_| CsvReadError::TooLarge(declared_len))?;
    let mut chunk = vec![0; 256 * 1024];
    // 文件在读取期间可能继续增长：实际读入量同样受上限约束。
    let mut limited = file.take(max.saturating_add(1));
    loop {
        check_cancelled(cancel).map_err(CsvReadError::Cancelled)?;
        let n = limited.read(&mut chunk).map_err(CsvReadError::Io)?;
        if n == 0 {
            break;
        }
        if bytes.len() as u64 + n as u64 > max {
            return Err(CsvReadError::TooLarge(bytes.len() as u64 + n as u64));
        }
        bytes
            .try_reserve(n)
            .map_err(|_| CsvReadError::TooLarge(bytes.len() as u64 + n as u64))?;
        bytes.extend_from_slice(&chunk[..n]);
    }
    Ok(bytes)
}

fn source_digest(bytes: &[u8], cancel: &AtomicBool) -> Result<[u8; 32], String> {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    for chunk in bytes.chunks(4 * 1024 * 1024) {
        check_cancelled(cancel)?;
        hash.update(chunk);
    }
    Ok(hash.finalize().into())
}

/// 分块解码并在块间检查取消（F30）；解码结果与 `csv::decode_cow` 完全一致。
fn decode_csv_cancellable<'a>(
    bytes: &'a [u8],
    wanted: Option<Encoding>,
    cancel: &AtomicBool,
) -> Result<(std::borrow::Cow<'a, str>, Encoding, bool), String> {
    csv::decode_cow_while(bytes, wanted, || !cancel.load(Ordering::Relaxed))
        .map_err(|()| "已取消".to_string())
}

fn grid_limits(wb: &Workbook) -> (u32, u32) {
    if xls_bounds_guard::enforces_xls_grid_bounds(wb) {
        (xls_bounds_guard::XLS_MAX_ROWS, xls_bounds_guard::XLS_MAX_COLS)
    } else {
        (sheetcore::sync::MAX_ROWS, sheetcore::sync::MAX_COLS)
    }
}

fn remaining(grid: (u32, u32), at: (u32, u32)) -> (usize, usize) {
    (grid.0.saturating_sub(at.0) as usize, grid.1.saturating_sub(at.1) as usize)
}

#[allow(clippy::too_many_arguments)]
fn read_csv_summary(
    path: &Path,
    delim: Option<char>,
    encoding: Option<Encoding>,
    quote: char,
    sniff_comma: bool,
    limits: (usize, usize),
    retain_cap: usize,
    cancel: &AtomicBool,
) -> Result<ParsedCsv, String> {
    let bytes = read_csv_bytes(path, cancel)?;
    let (text, encoding, bad) = decode_csv_cancellable(&bytes, encoding, cancel)?;
    check_cancelled(cancel)?;
    if bad {
        return Err("所选编码无法完整解码这个文件".into());
    }
    let delim = match delim {
        None => csv::sniff_with_quote(&text, quote),
        Some(',') if sniff_comma && !text.lines().next().unwrap_or("").contains(',') => {
            csv::sniff_with_quote(&text, quote)
        }
        Some(ch) => ch,
    };
    let summary =
        csv::scan_summary_bounded(&text, delim, quote, encoding, 8, limits, || {
            !cancel.load(Ordering::Relaxed)
        })?;
    let (raw_bytes, decoded_text, utf8_verified, source_digest) = match text {
        std::borrow::Cow::Borrowed(_) if bytes.len() <= retain_cap => {
            (Some(Arc::new(bytes)), None, encoding == Encoding::Utf8, None)
        }
        std::borrow::Cow::Owned(s) if s.len() <= retain_cap => {
            drop(bytes);
            (None, Some(Arc::<str>::from(s)), false, None)
        }
        text => {
            drop(text);
            (None, None, false, Some(source_digest(&bytes, cancel)?))
        }
    };
    Ok(ParsedCsv {
        preview_rows: summary.preview_rows,
        row_count: summary.row_count,
        cols: summary.cols,
        delim: summary.delim,
        encoding: summary.encoding,
        raw_bytes,
        decoded_text,
        utf8_verified,
        source_digest,
    })
}

pub(super) struct CsvDlg {
    pub path: PathBuf,
    pub delim: char,
    pub selected_delim: Option<char>,
    pub header: bool,
    pub enc: Option<Encoding>,
    pub used_encoding: Encoding,
    pub quote: char,
    pub text_cols: std::collections::BTreeSet<u32>,
    fast_preview: Vec<Vec<String>>,
    records: Option<ParsedCsv>,
    pub cols: usize,
    pub err: Option<String>,
    target: Target,
    before: Option<Sheet>,
    pending: Option<Worker<ParsedCsv>>,
    limits: (usize, usize),
}

impl CsvDlg {
    pub fn new(path: &Path, target: Target, wb: &Workbook) -> Self {
        let mut dlg = Self {
            path: path.to_owned(),
            delim: ',',
            selected_delim: None,
            header: false,
            enc: None,
            used_encoding: Encoding::Utf8,
            quote: '"',
            text_cols: Default::default(),
            fast_preview: Vec::new(),
            records: None,
            cols: 0,
            err: None,
            pending: None,
            limits: remaining(grid_limits(wb), target.at),
            before: Some(wb.sheet(target.sheet).reorder_snapshot()),
            target,
        };
        dlg.reload();
        dlg
    }

    pub fn reload(&mut self) {
        self.discard_records();
        self.fast_preview.clear();
        self.cols = 0;
        self.err = None;
        // For files > 64 KiB, sample the first 64 KiB immediately (< 1ms) so the wizard
        // shows the 8-row preview right away while background tail validation completes.
        // On a share even these look-ups may wait, so the worker's own preview has to do there.
        if crate::recent::is_on_local_disk(&self.path)
            && self.path.metadata().is_ok_and(|m| m.len() > 64 * 1024) {
            if let Some((rows, cols, delim, enc)) =
                csv::read_preview_head_with_delim(&self.path, self.enc, self.quote, 8, self.selected_delim)
            {
                self.fast_preview = rows;
                self.cols = cols;
                self.delim = delim;
                self.used_encoding = enc;
            }
        }
        let path = self.path.clone();
        let encoding = self.enc;
        let quote = self.quote;
        let delim = self.selected_delim;
        let limits = self.limits;
        self.pending = Some(Worker::start(move |cancel| {
            read_csv_summary(&path, delim, encoding, quote, false, limits, RETAIN_CAP, cancel)
        }));
    }

    pub fn poll_loading(&mut self) -> bool {
        let Some(rx) = &self.pending else {
            return false;
        };
        let Some(result) = rx.poll() else { return true };
        self.pending = None;
        self.apply(result);
        false
    }

    fn apply(&mut self, result: Result<ParsedCsv, String>) {
        self.fast_preview.clear();
        match result {
            Ok(data) => {
                self.cols = data.cols;
                self.delim = data.delim;
                self.used_encoding = data.encoding;
                self.records = Some(data);
            }
            Err(err) => {
                self.cols = 0;
                self.err = Some(err);
            }
        }
    }

    pub(super) fn preview(&self) -> &[Vec<String>] {
        if let Some(data) = &self.records {
            &data.preview_rows[..data.preview_rows.len().min(8)]
        } else {
            &self.fast_preview[..self.fast_preview.len().min(8)]
        }
    }

    fn discard_records(&mut self) {
        if let Some(data) = self.records.take() {
            let big = data.raw_bytes.as_ref().is_some_and(|b| b.len() > 1024 * 1024)
                || data.decoded_text.as_ref().is_some_and(|s| s.len() > 1024 * 1024);
            if big {
                crate::recalc_sched::dispose_large_value(data);
            }
        }
    }
}

impl Drop for CsvDlg {
    fn drop(&mut self) {
        self.discard_records();
    }
}

use super::sheet_edit_target::SheetEditTarget as Target;

/// 后台导入的任务，以及识别日期、金额格式所需的现场信息。
struct Input {
    request: Request,
    grid: (u32, u32),
    styles: StyleTable,
    date_system: DateSystem,
    /// 能不能给目标格写数字格式
    can_format: bool,
}

impl From<Request> for Input {
    fn from(request: Request) -> Self {
        Self {
            request,
            grid: (sheetcore::sync::MAX_ROWS, sheetcore::sync::MAX_COLS),
            styles: StyleTable::default(),
            date_system: DateSystem::default(),
            can_format: true,
        }
    }
}

enum Request {
    Import {
        path: PathBuf,
        delim: char,
        header: bool,
        opts: CsvOpts,
        parsed: Option<ParsedCsv>,
    },
    Refresh,
    Link(Source),
}

pub(super) struct PendingImport {
    can_format: bool,
    target: Target,
    gate: crate::bg_gate::CoordGate,
    path: Option<PathBuf>,
    refreshing: bool,
    linking: bool,
    sources: Vec<Source>,
    worker: Worker<PreparedImport>,
}

enum PreparedHistory {
    Action(PreparedAction),
    Cow(Option<undo::PreparedCowBatch>),
}

struct PreparedImport {
    before: Sheet,
    result: Sheet,
    keys: Vec<(u32, u32)>,
    rects: Vec<(u32, u32, u32, u32)>,
    broadcast: Vec<(usize, u32, u32)>,
    sources: Vec<Source>,
    registration: Option<Registration>,
    history: PreparedHistory,
    revision_sample: Vec<undo::CellDelta>,
    changed: usize,
    label: &'static str,
    status: String,
    internal: Vec<Sheet>,
    /// 后台新登记的 `(原样式, 格式, 新样式)`；提交前要在现场样式表里得到相同编号
    formats: Vec<(u16, sheetcore::external::CsvStyle, u16)>,
}

struct Registration {
    file: PathBuf,
    target_sheet: usize,
    at: (u32, u32),
    size: (u32, u32),
    delim: char,
    header: bool,
    opts: CsvOpts,
}

/// The binding of an import, and which stored one it replaces.
fn import_source(wb: &Workbook, registration: Registration) -> (Option<usize>, Source) {
    let Registration {
        file,
        target_sheet,
        at,
        size,
        delim,
        header,
        opts,
    } = registration;
    let target_sheet_name = wb.sheets.get(target_sheet).map(|s| s.name.clone());
    let stored = external::store_path(wb, &file);
    // A first save can turn the same absolute filename into a workbook-relative path.
    let same_file = |path: &str| path == stored || Path::new(path) == file;
    let sources = &wb.sources;
    let existing = sources.iter().position(|s| {
        s.at == at
            && s.target_sheet.as_deref() == target_sheet_name.as_deref()
            && matches!(&s.kind, Kind::Csv { path, .. } if same_file(path))
    });
    // Reimporting a detached CSV explicitly binds it to the selected target again.
    let existing = existing.or_else(|| {
        let mut detached = sources.iter().enumerate().filter(|(_, source)| {
            source.target_sheet.as_deref().is_none_or(|name| Some(name) == target_sheet_name.as_deref())
                && matches!(&source.kind, Kind::Unbound(old) if matches!(old.as_ref(), Kind::Csv { path, .. } if same_file(path)))
        });
        let first = detached.next()?.0;
        detached.next().is_none().then_some(first)
    });
    let name = existing
        .map(|i| sources[i].name.clone())
        .unwrap_or_else(|| {
            let mut n = sources.len() + 1;
            while sources.iter().any(|s| s.name == format!("_sc_src_{n}")) {
                n += 1;
            }
            format!("_sc_src_{n}")
        });
    let src = Source {
        name,
        kind: Kind::Csv {
            path: stored,
            delim,
            header,
        },
        at,
        target_sheet: target_sheet_name,
        rows: size.0,
        cols: size.1,
        csv_opts: Some(opts),
    };
    (existing, src)
}

/// Sample up to `sheetcore::revision::MAX_CELLS` leading changed cells across `rects` directly
/// from the CoW `before`/`result` snapshots (skipping untouched 256-row pages in O(1)), avoiding
/// any multi-million-element `(u32, u32)` key vector allocation on the CoW batch fast path.
fn sample_revision_deltas_from_rects(
    sheet_idx: usize,
    before: &Sheet,
    result: &Sheet,
    rects: &[(u32, u32, u32, u32)],
    cancel: &AtomicBool,
) -> Result<Vec<undo::CellDelta>, String> {
    const PAGE_ROWS: u32 = 256;
    let limit = sheetcore::revision::MAX_CELLS;
    let mut revision_sample = Vec::with_capacity(limit);
    let mut seen = (rects.len() > 1).then(|| std::collections::HashSet::with_capacity(limit));
    let same_styles = before.styles.version() == result.styles.version();
    let mut visited: usize = 0;

    for &(r1, c1, r2, c2) in rects {
        if revision_sample.len() >= limit {
            break;
        }
        let p_lo = r1 / PAGE_ROWS;
        let p_hi = r2 / PAGE_ROWS;
        for page_idx in p_lo..=p_hi {
            if revision_sample.len() >= limit {
                break;
            }
            if (page_idx & 63) == 0 {
                check_cancelled(cancel)?;
            }
            if same_styles && before.same_page(result, page_idx) {
                continue;
            }
            let pr1 = r1.max(page_idx * PAGE_ROWS);
            let pr2 = r2.min(page_idx * PAGE_ROWS + (PAGE_ROWS - 1));
            let sub = (pr1, c1, pr2, c2);
            let mut bi = before.iter_rect_views(sub).peekable();
            let mut ai = result.iter_rect_views(sub).peekable();
            loop {
                if revision_sample.len() >= limit {
                    break;
                }
                if (visited & 4095) == 0 {
                    check_cancelled(cancel)?;
                }
                visited += 1;
                let (r, c, bc, ac) = match (bi.peek(), ai.peek()) {
                    (None, None) => break,
                    (Some(&(bk, bv)), None) => {
                        bi.next();
                        (bk.row, bk.col, Some(bv), None)
                    }
                    (None, Some(&(ak, av))) => {
                        ai.next();
                        (ak.row, ak.col, None, Some(av))
                    }
                    (Some(&(bk, bv)), Some(&(ak, av))) => {
                        match (bk.row, bk.col).cmp(&(ak.row, ak.col)) {
                            std::cmp::Ordering::Less => {
                                bi.next();
                                (bk.row, bk.col, Some(bv), None)
                            }
                            std::cmp::Ordering::Greater => {
                                ai.next();
                                (ak.row, ak.col, None, Some(av))
                            }
                            std::cmp::Ordering::Equal => {
                                bi.next();
                                ai.next();
                                (bk.row, bk.col, Some(bv), Some(av))
                            }
                        }
                    }
                };
                let same_input = match (bc, ac) {
                    (None, None) => true,
                    (Some(b), Some(a)) => b.same_input(&a),
                    (Some(x), None) | (None, Some(x)) => x.is_blank(),
                };
                let bs = before.style_of(r, c);
                let as_ = result.style_of(r, c);
                if same_input && bs == as_ {
                    continue;
                }
                if let Some(ref mut dedup) = seen
                    && !dedup.insert((r, c))
                {
                    continue;
                }
                revision_sample.push(undo::CellDelta {
                    dynamic: None,
                    sheet: sheet_idx,
                    row: r,
                    col: c,
                    before: bc.map_or_else(sheetcore::Cell::default, |v| v.to_cell()),
                    after: ac.map_or_else(sheetcore::Cell::default, |v| v.to_cell()),
                    before_style: bs,
                    after_style: as_,
                });
            }
        }
    }
    Ok(revision_sample)
}

fn prepare(
    input: Input,
    target: Target,
    path: Option<PathBuf>,
    mut sources: Vec<Source>,
    before: Sheet,
    internal: Vec<Sheet>,
    cancel: &AtomicBool,
) -> Result<PreparedImport, String> {
    let Input { request: input, grid, mut styles, date_system, can_format } = input;
    let within_grid = |at, rows: usize, cols: usize| {
        let available = remaining(grid, at);
        available.0 > 0 && available.1 > 0 && rows <= available.0 && cols <= available.1
    };
    let mut result = before.reorder_snapshot();
    let mut formats = Vec::new();
    let allow_cow = target.room.is_none();
    let mut keys = Vec::new();
    let mut total_touched: usize = 0;
    let mut keys_omitted = false;
    let mut rects: Vec<(u32, u32, u32, u32)> = Vec::new();
    let mut location = Workbook::new_blank();
    location.path = path;
    let sizes = |sources: &[Source]| {
        sources
            .iter()
            .map(|s| (s.name.clone(), s.rows, s.cols))
            .collect::<Vec<_>>()
    };
    let mut refresh_sizes = None;
    let mut registration = None;
    let linking = matches!(&input, Request::Link(_));
    let (label, status) = match input {
        Request::Import {
            path,
            delim,
            header,
            mut opts,
            parsed,
        } => {
            let owned_bytes;
            let decoded_cow;
            let (text_ref, actual_delim, used_enc): (&str, char, Encoding) =
                if let Some(ref data) = parsed {
                    if data.row_count == 0 {
                        return Err("这个文件里没有可导入的内容".into());
                    }
                    if !within_grid(target.at, data.row_count, data.cols) {
                        return Err("数据超出工作表边界".into());
                    }
                    let actual_enc = opts.encoding.unwrap_or(data.encoding);
                    if actual_enc == data.encoding
                        && let Some(ref arc_str) = data.decoded_text
                    {
                        (arc_str.as_ref(), delim, actual_enc)
                    } else if actual_enc == data.encoding
                        && data.utf8_verified
                        && let Some(ref arc_bytes) = data.raw_bytes
                    {
                        let raw = arc_bytes.as_slice();
                        let stripped = raw.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(raw);
                        // SAFETY: `raw` was validated via `std::str::from_utf8` in `read_csv_summary`.
                        let s = unsafe { std::str::from_utf8_unchecked(stripped) };
                        (s, delim, actual_enc)
                    } else {
                        let slice: &[u8] = if let Some(ref arc) = data.raw_bytes {
                            arc.as_slice()
                        } else {
                            owned_bytes = read_csv_bytes(&path, cancel)?;
                            // 用户确认的是预览时的内容。没有摘要可核对也按已改变处理，不能写入没看过的数据。
                            if data.source_digest != Some(source_digest(&owned_bytes, cancel)?) {
                                return Err(SOURCE_CHANGED_ERR.into());
                            }
                            owned_bytes.as_slice()
                        };
                        let (t, enc, bad) = decode_csv_cancellable(slice, Some(actual_enc), cancel)?;
                        check_cancelled(cancel)?;
                        if bad {
                            return Err("所选编码无法完整解码这个文件".into());
                        }
                        decoded_cow = t;
                        (decoded_cow.as_ref(), delim, enc)
                    }
                } else {
                    owned_bytes = read_csv_bytes(&path, cancel)?;
                    let (t, enc, bad) = decode_csv_cancellable(&owned_bytes, opts.encoding, cancel)?;
                    check_cancelled(cancel)?;
                    if bad {
                        return Err("所选编码无法完整解码这个文件".into());
                    }
                    let d = if delim == ',' && !t.lines().next().unwrap_or("").contains(',') {
                        csv::sniff_with_quote(&t, opts.quote)
                    } else {
                        delim
                    };
                    decoded_cow = t;
                    (decoded_cow.as_ref(), d, enc)
                };
            check_cancelled(cancel)?;
            opts.encoding = Some(used_enc);
            let key_limit = if !allow_cow {
                None
            } else if parsed
                .as_ref()
                .is_some_and(|d| d.row_count > undo::COW_BATCH_THRESHOLD)
            {
                // Preview already proved row_count > COW_BATCH_THRESHOLD (each row has >= 1 cell):
                // skip collecting `keys` completely (0 bytes allocated from cell #1).
                Some(0)
            } else {
                Some(undo::COW_BATCH_THRESHOLD)
            };
            let imported = external::import_csv_str_parallel_bounded(
                &mut result,
                text_ref,
                actual_delim,
                opts.quote,
                header,
                &opts.text_cols,
                (0, 0),
                target.at,
                grid,
                key_limit,
                Some(date_system),
                &|| !cancel.load(Ordering::Relaxed),
            )?;
            formats.extend(imported.formats.apply(&mut result, &mut styles, can_format)?);
            let rows = imported.rows;
            let cols = imported.cols;
            if rows == 0 {
                return Err("这个文件里没有可导入的内容".into());
            }
            if !within_grid(target.at, rows as usize, cols as usize) {
                return Err("数据超出工作表边界".into());
            }
            total_touched = imported.total_cells;
            match imported.keys {
                Some(imported_keys) => keys = imported_keys,
                None => keys_omitted = true,
            }
            rects.extend(imported.footprint.writes().map(|(_, rect)| rect));
            let size = (rows, cols);
            registration = Some(Registration {
                file: path,
                target_sheet: target.sheet,
                at: target.at,
                size,
                delim: actual_delim,
                header,
                opts,
            });
            ("导入 CSV", format!("已导入 {} 行 × {} 列", size.0, size.1))
        }
        Request::Refresh | Request::Link(_) => {
            if let Request::Link(source) = input {
                sources = vec![source];
            }
            let old_sizes = sizes(&sources);
            let prior_outputs: Vec<_> = sources.iter()
                .filter_map(|s| s.prior_output(&before.name))
                .collect();
            let mut matched = 0usize;
            let mut ok = 0;
            let mut failures = Vec::new();
            for src in &mut sources {
                if let Some(target_name) = src.target_sheet.as_deref()
                    && !target_name.eq_ignore_ascii_case(&before.name)
                {
                    continue;
                }
                matched += 1;
                check_cancelled(cancel)?;
                let size = (|| match &src.kind {
                    Kind::Unbound(_) => Err(external::UNBOUND_SOURCE.into()),
                    Kind::Csv {
                        path,
                        delim,
                        header,
                    } => {
                        let opts = src.csv_opts.clone().unwrap_or_default();
                        let real = external::resolve_path(&location, path);
                        let raw_bytes = read_csv_bytes(&real, cancel)?;
                        let (text, _enc, bad) = decode_csv_cancellable(&raw_bytes, opts.encoding, cancel)?;
                        check_cancelled(cancel)?;
                        if bad {
                            return Err("所选编码无法完整解码这个文件".into());
                        }
                        let mut scratch_sheet = result.clone();
                        let src_key_limit = if !allow_cow {
                            None
                        } else if keys_omitted {
                            Some(0)
                        } else {
                            Some(undo::COW_BATCH_THRESHOLD.saturating_sub(total_touched))
                        };
                        let imported = external::import_csv_str_parallel_bounded(
                            &mut scratch_sheet,
                            &text,
                            *delim,
                            opts.quote,
                            *header,
                            &opts.text_cols,
                            (src.rows, src.cols),
                            src.at,
                            grid,
                            src_key_limit,
                            Some(date_system),
                            &|| !cancel.load(Ordering::Relaxed),
                        )?;
                        let rows = imported.rows;
                        let cols = imported.cols;
                        if !within_grid(
                            src.at,
                            (rows as usize).max(src.rows as usize),
                            (cols as usize).max(src.cols as usize),
                        ) {
                            return Err("数据超出工作表边界".into());
                        }
                        formats.extend(imported.formats.apply(&mut scratch_sheet, &mut styles, can_format)?);
                        rects.extend(imported.footprint.writes().map(|(_, rect)| rect));
                        result = scratch_sheet;
                        total_touched = total_touched.saturating_add(imported.total_cells);
                        if allow_cow
                            && (imported.keys.is_none()
                                || total_touched > undo::COW_BATCH_THRESHOLD)
                        {
                            keys = Vec::new();
                            keys_omitted = true;
                        } else if let Some(mut src_keys) = imported.keys {
                            keys.append(&mut src_keys);
                        }
                        Ok((rows, cols))
                    }
                    Kind::Internal {
                        sheet,
                        rect: (r, c, end_r, end_c),
                    } => {
                        let sh = if sheet == &before.name {
                            &before
                        } else {
                            internal
                                .iter()
                                .find(|s| &s.name == sheet)
                                .ok_or("找不到其他来源表")?
                        };
                        if end_r < r
                            || end_c < c
                            || *end_r >= sheetcore::sync::MAX_ROWS
                            || *end_c >= sheetcore::sync::MAX_COLS
                            || !within_grid(
                                src.at,
                                (end_r - r + 1).max(src.rows) as usize,
                                (end_c - c + 1).max(src.cols) as usize,
                            )
                        {
                            return Err("来源区域超出工作表边界".into());
                        }
                        // Earlier successful sources contribute values, never permission to
                        // overwrite an occupied extension or to erase someone else's input.
                        let plan = external::plan_internal_refresh(
                            src, sh, &before, prior_outputs.iter().copied(),
                            || !cancel.load(Ordering::Relaxed),
                        )?;
                        let mut scratch_sheet = result.clone();
                        let mut src_keys = Vec::new();
                        let mut src_count: usize = 0;
                        let mut src_collect = !allow_cow || !keys_omitted;
                        let record = |r, c| {
                            if src_count % 1024 == 0 {
                                check_cancelled(cancel)?;
                            }
                            src_count = src_count.saturating_add(1);
                            if src_collect {
                                if allow_cow
                                    && total_touched.saturating_add(src_count)
                                        > undo::COW_BATCH_THRESHOLD
                                {
                                    src_keys = Vec::new();
                                    src_collect = false;
                                } else {
                                    src_keys.push((r, c));
                                }
                            }
                            Ok::<_, String>(())
                        };
                        let res = plan.apply_internal(
                            sh, (*r, *c, *end_r, *end_c), &mut scratch_sheet, record,
                        )?;
                        rects.extend(plan.writes().map(|(_, rect)| rect));
                        result = scratch_sheet;
                        total_touched = total_touched.saturating_add(src_count);
                        if allow_cow
                            && (!src_collect || total_touched > undo::COW_BATCH_THRESHOLD)
                        {
                            keys = Vec::new();
                            keys_omitted = true;
                        } else {
                            keys.append(&mut src_keys);
                        }
                        Ok(res)
                    }
                })();
                check_cancelled(cancel)?;
                match size {
                    Ok((rows, cols)) => {
                        src.rows = rows;
                        src.cols = cols;
                        ok += 1;
                    }
                    Err(e) => failures.push(e),
                }
            }
            if matched == 0 {
                return Err("当前工作表没有可刷新的数据源".into());
            }
            if ok == 0 {
                return Err(format!(
                    "刷新失败 {} 个数据源：{}",
                    failures.len(),
                    failures.first().map_or("", String::as_str)
                ));
            }
            let (before_sizes, after_sizes): (Vec<_>, Vec<_>) = old_sizes
                .into_iter()
                .zip(sizes(&sources))
                .filter(|(before, after)| before != after)
                .unzip();
            if !linking && !before_sizes.is_empty() {
                refresh_sizes = Some((before_sizes, after_sizes));
            }
            // Multiple sources may have written one cell. Its undo baseline is the original workbook.
            (
                if linking { "从另一张表取数" } else { "刷新外部数据" },
                if linking {
                    format!("已取数 {} 行 × {} 列（可刷新）", sources[0].rows, sources[0].cols)
                } else if failures.is_empty() {
                    format!("已刷新 {ok} 个数据源")
                } else {
                    format!(
                        "刷新完成：成功 {ok}，失败 {}：{}",
                        failures.len(),
                        failures[0]
                    )
                },
            )
        }
    };
    // Use only successful writes, including explicit blanks and retired source
    // cells. Several bindings can jointly cover an array.
    let arrays = undo::ArrayEdit::plan_overwrite(target.sheet, &before, &[], &rects)?;
    if let Some(edit) = arrays.as_ref() {
        edit.install(&mut result);
    }
    let use_cow_batch =
        allow_cow && total_touched > undo::COW_BATCH_THRESHOLD && !rects.is_empty();
    let (changed, broadcast, revision_sample, history) = if use_cow_batch {
        // Sample up to MAX_CELLS leading deltas directly from CoW Sheet snapshots (without
        // materializing millions of coordinate tuples) and build a zero-CellDelta CoW batch.
        keys = Vec::new();
        let revision_sample =
            sample_revision_deltas_from_rects(target.sheet, &before, &result, &rects, cancel)?;
        check_cancelled(cancel)?;
        let batch = undo::PreparedCowBatch::from_sheets_with(
            label,
            target.sheet,
            &before,
            &result,
            (target.sheet, target.at.0, target.at.1),
            0,
            refresh_sizes,
        );
        let changed = batch.as_ref().map_or(0, |b| b.changed_count());
        (changed, Vec::new(), revision_sample, PreparedHistory::Cow(batch))
    } else {
        // Defensive fallback if `keys` was omitted via a preview hint yet final cell count fell
        // at or below `COW_BATCH_THRESHOLD` (at most 16,384 cells).
        if keys_omitted {
            for &(r1, c1, r2, c2) in &rects {
                for r in r1..=r2 {
                    for c in c1..=c2 {
                        keys.push((r, c));
                    }
                }
            }
        }
        if !keys.windows(2).all(|w| w[0] < w[1]) {
            keys.sort_unstable();
            keys.dedup();
        }
        let mut deltas = Vec::with_capacity(keys.len().min(65_536));
        for chunk in keys.chunks(4096) {
            check_cancelled(cancel)?;
            deltas.extend(undo::finish(
                undo::capture(&before, target.sheet, chunk),
                &result,
            ));
        }
        let broadcast = if target.room.is_some() {
            deltas.iter().map(|d| (d.sheet, d.row, d.col)).collect()
        } else {
            Vec::new()
        };
        let revision_sample = deltas
            .iter()
            .take(sheetcore::revision::MAX_CELLS)
            .cloned()
            .collect();
        let focus = (target.sheet, target.at.0, target.at.1);
        let preserves_metadata = arrays.is_some()
            || !formats.is_empty()
            || before.spilled != result.spilled
            || before.spill_shapes != result.spill_shapes
            || before.dynamic_formula_declarations() != result.dynamic_formula_declarations()
            || before.rich_vm != result.rich_vm
            || before.rich != result.rich;
        let (changed, history) = if preserves_metadata {
            let batch = undo::PreparedCowBatch::from_sheets_with(
                label, target.sheet, &before, &result, focus, 0, refresh_sizes,
            );
            (batch.as_ref().map_or(0, |b| b.changed_count()), PreparedHistory::Cow(batch))
        } else {
            let changed = deltas.len();
            let action = Action {
                label: label.into(),
                deltas,
                focus,
                refresh_sizes,
                by_site: 0,
                snap_before: None,
                snap_after: None,
                pictures: None,
                shapes: None,
                merges: None,
            };
            (changed, PreparedHistory::Action(action.prepare()))
        };
        (changed, broadcast, revision_sample, history)
    };
    Ok(PreparedImport {
        before,
        result,
        keys,
        rects,
        broadcast,
        sources,
        history,
        revision_sample,
        changed,
        label,
        status,
        internal,
        registration,
        formats,
    })
}

impl SheetApp {
    // 房间里导入只同步单元格内容，不改格式。
    fn import_can_format(&self, target: &Target) -> bool {
        target.room.is_none() && !self.needs_format_cells_permission(target.sheet, |_, _| true)
    }

    fn start_import(&mut self, input: Input, target: Target) {
        self.start_import_from(input, target, None);
    }

    fn start_import_from(&mut self, input: Input, target: Target, before: Option<Sheet>) {
        let Some(gate) = crate::bg_gate::CoordGate::sheet(self.doc_uid, &self.wb, target.sheet) else {
            self.status = "目标工作表或协作状态已改变，请重新导入".into();
            return;
        };
        if !target.valid(self) {
            self.status = "目标工作表或协作状态已改变，请重新导入".into();
            return;
        }
        self.dialogs.data.csv_dlg = None;
        let before = before.unwrap_or_else(|| self.wb.sheet(target.sheet).reorder_snapshot());
        let refreshing = matches!(&input.request, Request::Refresh);
        let link = if let Request::Link(src) = &input.request { Some(src) } else { None };
        let linking = link.is_some();
        let internal = if refreshing || linking {
            self.wb
                .sheets
                .iter()
                .filter(|s| {
                    s.identity != before.identity && link.into_iter().chain(self.wb.sources.iter().filter(|_| refreshing)).any(|src|
                matches!(&src.kind, Kind::Internal { sheet, .. } if sheet == &s.name))
                })
                .map(Sheet::search_snapshot)
                .collect()
        } else {
            Vec::new()
        };
        let path = self.wb.path.clone();
        let sources = if refreshing {
            self.wb.sources.clone()
        } else {
            Vec::new()
        };
        let worker_path = path.clone();
        let worker_sources = sources.clone();
        let worker_target = target.clone();
        let input = Input {
            grid: grid_limits(&self.wb),
            styles: self.wb.styles.clone(),
            date_system: self.wb.date_system,
            can_format: self.import_can_format(&target),
            ..input
        };
        self.status = "正在准备外部数据…".into();
        self.app.csv_job = Some(PendingImport {
            can_format: input.can_format,
            target,
            gate,
            path,
            refreshing,
            linking,
            sources,
            worker: Worker::start(move |cancel| {
                prepare(
                    input,
                    worker_target,
                    worker_path,
                    worker_sources,
                    before,
                    internal,
                    cancel,
                )
            }),
        });
    }

    pub(super) fn confirm_csv(&mut self, mut dlg: CsvDlg) {
        let opts = CsvOpts {
            encoding: Some(dlg.used_encoding),
            text_cols: dlg.text_cols.iter().copied().collect(),
            quote: dlg.quote,
        };
        let Some(parsed) = dlg.records.take() else {
            return;
        };
        self.start_import_from(
            Request::Import {
                path: dlg.path.clone(),
                delim: dlg.delim,
                header: dlg.header,
                opts,
                parsed: Some(parsed),
            }
            .into(),
            dlg.target.clone(),
            dlg.before.take(),
        );
    }

    pub(super) fn import_csv_choice(
        &mut self,
        path: &Path,
        delim: char,
        header: bool,
        enc: Option<Encoding>,
        quote: char,
        text_cols: &[u32],
    ) {
        let opts = CsvOpts {
            encoding: enc,
            text_cols: text_cols.to_vec(),
            quote,
        };
        self.start_import(
            Request::Import {
                path: path.to_owned(),
                delim,
                header,
                opts,
                parsed: None,
            }
            .into(),
            Target::current(self, self.sel),
        );
    }

    pub(super) fn start_sheet_link(&mut self, spec: &str, target: Target) {
        let Some((Some(name), rect)) = sheetcore::sparkline::parse_ref(spec) else {
            self.set_status_warn("请输入有效的工作表及区域，例如 销售!A1:C10");
            return;
        };
        let Some(sheet) = self.wb.sheets.iter().find(|s| s.name.eq_ignore_ascii_case(&name)) else {
            self.set_status_warn(format!("找不到来源表 {name}"));
            return;
        };
        if !target.valid(self) {
            self.set_status_warn("目标工作表已改变，请重新取数");
            return;
        }
        let source = Source {
            name: String::new(),
            kind: Kind::Internal { sheet: sheet.name.clone(), rect },
            at: target.at, target_sheet: Some(self.wb.sheet(target.sheet).name.clone()),
            rows: 0, cols: 0, csv_opts: None,
        };
        self.start_import(Request::Link(source).into(), target);
    }

    pub(super) fn refresh_import(&mut self) {
        if !self.wb.sources.is_empty() {
            self.start_import(Request::Refresh.into(), Target::current(self, self.sel));
        } else if let Some((path, r, c)) = self.doc.analysis.last_import.clone() {
            self.start_import(
                Request::Import {
                    path,
                    delim: ',',
                    header: false,
                    opts: CsvOpts::default(),
                    parsed: None,
                }
                .into(),
                Target::current(self, (r, c)),
            );
        } else {
            self.status = "还没有导入过外部数据".into();
        }
    }

    fn cancel_csv_job(&mut self) {
        self.app.csv_job = None;
        self.status = "已取消外部数据操作".into();
    }

    pub(super) fn poll_csv_job(&mut self) {
        let Some(job) = &self.app.csv_job else { return };
        let moved_source_base = job.refreshing
            && self.wb.path.as_deref().and_then(Path::parent)
                != job.path.as_deref().and_then(Path::parent)
            && job
                .sources
                .iter()
                .any(|s| matches!(s.kind, Kind::Csv { .. }));
        if job.gate.matches_sheet(self.doc_uid, &self.wb) != Some(job.target.sheet)
            || !job.target.valid(self)
            || moved_source_base
            || (job.refreshing && self.wb.sources != job.sources)
        {
            self.app.csv_job = None;
            self.status = "工作簿、目标表或协作状态已改变，已取消外部数据操作".into();
            return;
        }
        let Some(outcome) = job.worker.poll() else {
            return;
        };
        let idx = job.target.sheet;
        if outcome.is_ok() && job.can_format != self.import_can_format(&job.target) {
            self.app.csv_job = None;
            self.status = "目标表的格式权限已改变，本次未写入。请重新导入或刷新".into();
            crate::recalc_sched::dispose_large_value(outcome);
            return;
        }
        let linking = job.linking;
        self.app.csv_job = None;
        let mut update = match outcome {
            Ok(update) => update,
            Err(e) => {
                self.status = format!("外部数据操作失败（未写入）：{e}");
                return;
            }
        };
        // 另存为可能仅改变格式。整批的写区含刷新清空的旧尾部，不能只看稀疏 keys。
        for &rect in &update.rects {
            if let Err(reason) = xls_bounds_guard::check_rect_target(&self.wb, rect, update.label) {
                self.status = reason;
                crate::recalc_sched::dispose_large_value(update);
                return;
            }
        }
        let live = self.wb.sheet(idx);
        let whole_snapshot_matches = live.matches_reorder_source(&update.before);
        let source_changed = update.sources.iter().any(|source| {
            let Kind::Internal { sheet, rect } = &source.kind else { return false };
            let before = if *sheet == update.before.name {
                &update.before
            } else if let Some(source_sheet) = update.internal.iter().find(|s| &s.name == sheet) {
                source_sheet
            } else {
                return false;
            };
            !self.wb.sheets.iter().any(|s| s.identity == before.identity && s.name == before.name
                && s.coordinate_revision() == before.coordinate_revision()
                && s.same_cells_in(before, &[*rect], false))
        });
        let use_rects = update.keys.is_empty() && !update.rects.is_empty();
        let inputs_ok = whole_snapshot_matches
            || if use_rects {
                live.csv_inputs_match_rects(&update.before, &update.rects)
            } else {
                live.csv_inputs_match(&update.before, &update.keys)
            };
        // 识别出的日期和金额格式在后台按当时的样式表编号，现场必须得到同样的编号。
        let mut styles = self.wb.styles.clone();
        let formats_ok = update.formats.is_empty()
            || (live.same_style_sources(&update.before)
                && update.formats.iter().all(|(base, format, id)| {
                    format.derive(&mut styles, *base).as_ref() == Ok(id)
                }));
        let retires_arrays = update.before.arrays != update.result.arrays;
        if source_changed || !inputs_ok || !formats_ok
            || (retires_arrays && live.arrays != update.before.arrays)
        {
            self.status = "来源表或目标表已改变，请重新操作".into();
            crate::recalc_sched::dispose_large_value(update);
            return;
        }
        let mut access = crate::tx_exec::AccessRequirements::for_sheet(idx);
        if use_rects {
            access.content_rects.clone_from(&update.rects);
        } else {
            access.content_cells.clone_from(&update.keys);
        }
        access.format_cells = !update.formats.is_empty();
        let preflight_ok = self.preflight_access(&access, update.label).is_ok()
            && (!retires_arrays || self.preflight_clear_covered_arrays_in_room(
                idx, &access.content_cells, update.label,
            ).is_ok());
        if !preflight_ok {
            crate::recalc_sched::dispose_large_value(update);
            return;
        }
        if !update.formats.is_empty() {
            self.wb.styles = styles;
        }
        let audit_before = self
            .doc
            .audit
            .audit_state
            .tracking_active(&self.wb)
            .then(|| self.wb.sheet(idx).clone());
        let live = self.wb.sheet_mut(idx);
        if !whole_snapshot_matches {
            if use_rects {
                let rects = &update.rects;
                live.rebase_row_changes(&update.before, &mut update.result, |k| {
                    rects.iter().any(|&(r1, c1, r2, c2)| {
                        (r1..=r2).contains(&k.row) && (c1..=c2).contains(&k.col)
                    })
                });
            } else {
                live.rebase_row_changes(&update.before, &mut update.result, |k| {
                    update.keys.binary_search(&(k.row, k.col)).is_ok()
                });
            }
        }
        live.take_import_changes(&update.before, &mut update.result);
        let prior = self.undo.top_undo_id();
        let before_sources = self.wb.capture_external_sources();
        let was_shared_only = self.only_shared_cell_edits();
        let mut registered_link = None;
        let mut import_binding = None;
        if linking {
            let mut source = update.sources.pop().expect("successful link has one source");
            let mut n = self.wb.sources.len() + 1;
            while self.wb.sources.iter().any(|s| s.name == format!("_sc_src_{n}")) { n += 1; }
            source.name = format!("_sc_src_{n}");
            source.target_sheet = Some(self.wb.sheet(idx).name.clone());
            registered_link = Some(source.clone());
            self.wb.sources.push(source);
        } else if let Some(registration) = update.registration {
            let (replaced, source) = import_source(&self.wb, registration);
            let before = match replaced {
                Some(i) => Some(std::mem::replace(&mut self.wb.sources[i], source.clone())),
                None => {
                    self.wb.sources.push(source.clone());
                    None
                }
            };
            import_binding = Some((before, source));
        } else {
            self.wb.sources = update.sources;
        }
        self.wb.dirty = true;
        self.doc_gen = self.doc_gen.wrapping_add(1);
        self.tasks.last_edit = Some(std::time::Instant::now());
        match update.history {
            PreparedHistory::Action(action) => self.undo.push_prepared(action),
            PreparedHistory::Cow(Some(batch)) => self.undo.push_prepared_cow_batch(batch),
            PreparedHistory::Cow(None) => {}
        }
        if let Some(source) = registered_link {
            self.undo.record_link_registration(prior, (idx, source.at.0, source.at.1), source);
        }
        if let Some((before, after)) = import_binding {
            let focus = (idx, after.at.0, after.at.1);
            self.undo.record_import_binding(prior, update.label, focus, before, after);
        }
        if let Some(before_sheet) = audit_before {
            self.record_cow_batch_revision_and_audit(
                update.label,
                idx,
                &before_sheet,
                &update.revision_sample,
                update.changed,
            );
            crate::recalc_sched::dispose_large_value(before_sheet);
        } else {
            self.audit_sync_undo_steps();
            if !update.revision_sample.is_empty() {
                self.record_revision_sample_only(
                    update.label,
                    &update.revision_sample,
                    update.changed,
                );
            }
        }
        if retires_arrays {
            // Import only removes arrays, so the peer can retire them before
            // any replacement formula or literal is recalculated in the old box.
            let before = sheetcore::tx::canonical_legacy_arrays(&update.before.arrays);
            self.sync_legacy_arrays_meta(idx, before, was_shared_only);
        }
        self.broadcast_cells(&update.broadcast);
        self.sync_external_sources_meta(before_sources, was_shared_only);
        if update.changed != 0 {
            self.wb.calc_manual |= self.doc.calc.manual_calc;
            self.recalc_all_and_deps_adaptive();
        }
        self.status = update.status;
        // The old COW pages may now own the last copy of millions of strings.
        crate::recalc_sched::dispose_large_value((update.result, update.before, update.keys));
    }

    fn apply_png_export_result(
        load: &mut crate::doc_session::DocLoadState,
        status: &mut String,
        target_doc_uid: u64,
        res: Result<(PathBuf, u32), String>,
    ) {
        let en = crate::i18n::is_en();
        match res {
            Ok((path, dpi)) => {
                load.clear_notice_tag("png_export_err");
                *status = if en {
                    format!("Exported {dpi} DPI PNG: {}", path.display())
                } else {
                    format!("已导出 {dpi} DPI 高清 PNG：{}", path.display())
                };
            }
            Err(err) => {
                *status = if en {
                    format!("PNG export failed: {err}")
                } else {
                    format!("PNG 导出失败：{err}")
                };
                load.push_notice(crate::NoticeBanner {
                    level: crate::NoticeLevel::Error,
                    title: crate::i18n::pick("PNG 导出失败", "PNG Export Failed").into(),
                    detail: err,
                    actions: Vec::new(),
                    tag: Some("png_export_err"),
                    target_doc_uid: Some(target_doc_uid),
                });
            }
        }
    }

    /// Receipts of the picture and copy exports of every tab. Also runs while a mandatory update
    /// hides the rest of the window, because the restart waits for them.
    pub(super) fn poll_copy_exports(&mut self, ctx: &egui::Context) {
        let mut failed = false;
        if let Some(res) = self.tasks.poll_png_export(ctx) {
            failed |= res.is_err();
            Self::apply_png_export_result(&mut self.doc.load, &mut self.status, self.doc_uid, res);
        }
        for tab in &mut self.workspace.tabs {
            if let crate::doc_session::TabSlot::Parked(doc) = tab
                && let Some(res) = doc.core.tasks.poll_png_export(ctx)
            {
                failed |= res.is_err();
                Self::apply_png_export_result(
                    &mut doc.state.load,
                    &mut self.status,
                    doc.core.doc_uid,
                    res,
                );
            }
        }
        if failed {
            crate::doc_io::save::keep_window_open_after_failure(self);
        }
        self.poll_excel_multiselect_copy(ctx);
        self.poll_bg_svg_export(ctx);
    }

    pub(super) fn csv_job_ui(&mut self, ctx: &egui::Context) {
        if let Some(hash) = self.tasks.poll_base_hash(&self.wb, &mut self.doc.collab.wb_base_hash) {
            if let Some(n) = &self.net {
                if n.hosting && !self.wb.dirty {
                    n.set_base_hash(hash);
                }
            }
        }
        self.poll_copy_exports(ctx);
        if self.app.csv_job.is_none() {
            return;
        }
        let en = crate::i18n::is_en();
        let mut open = true;
        let mut cancel = false;
        crate::ui_kit::window(
            ctx,
            if en {
                "Import or Refresh External Data"
            } else {
                "导入或刷新外部数据"
            },
            320.0,
        )
        .open(&mut open)
        .resizable(false)
        .collapsible(false)
        .show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(if en {
                    "Preparing external data..."
                } else {
                    "正在准备外部数据…"
                });
            });
            cancel = crate::ui_kit::footer_close(ui, if en { "Cancel" } else { "取消" });
        });
        if !open || cancel {
            self.cancel_csv_job();
            return;
        }
        self.poll_csv_job();
        if self.app.csv_job.is_some() {
            ctx.request_repaint_after(std::time::Duration::from_millis(40));
        }
    }

    // Used by the explicit synchronous command-line probe and integration tests.
    pub(super) fn finish_csv_probe(&mut self) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while self.app.csv_job.is_some() && std::time::Instant::now() < deadline {
            self.poll_csv_job();
            if self.app.csv_job.is_some() {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }
        if self.app.csv_job.is_some() {
            self.cancel_csv_job();
            self.status = "外部数据自检超时".into();
        }
    }
}

impl CsvDlg {
    pub(super) fn valid(&self, app: &SheetApp) -> bool {
        self.target.valid(app)
    }

    #[cfg(test)]
    pub(super) fn wait_preview(&mut self) {
        let worker = self.pending.take().unwrap();
        self.apply(
            worker
                .rx
                .recv_timeout(std::time::Duration::from_secs(30))
                .expect("CSV preview timed out"),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sheetcore::{Cell, Value};

    fn number(n: f64) -> Cell {
        Cell {
            value: Value::Number(n),
            formula: None,
        }
    }

    #[test]
    fn sheet_link_ribbon_renders_and_import_undo_restores_target_and_binding() {
        let _env = crate::test_env::TestEnv::new("sheet-link-ribbon");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let mut source = Sheet::new("Sales Q1");
        source.set(0, 0, number(11.));
        app.wb.sheets.push(source);
        app.wb.sheets[0].set(0, 0, number(88.));
        app.ribbon_action("LinkSheet", &ctx);
        let mut frame = eframe::Frame::_new_kittest();
        let mut shown = false;
        fn has_prompt(shape: &egui::Shape) -> bool {
            match shape {
                egui::Shape::Text(t) => t.galley.text().contains("格式：表名!A1:C10"),
                egui::Shape::Vec(v) => v.iter().any(has_prompt),
                _ => false,
            }
        }
        for _ in 0..3 {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280., 800.))),
                ..Default::default()
            };
            let out = ctx.run(raw, |ctx| eframe::App::update(&mut *app, ctx, &mut frame));
            shown |= out.shapes.iter().any(|s| has_prompt(&s.shape));
        }
        assert!(shown, "the ribbon command must show the dialog on a normal application frame");
        let (target, _) = app.dialogs.formula.link_dlg.take().unwrap();
        app.start_sheet_link("'sales Q1'!$A$1", target.clone());
        app.finish_csv_probe();
        assert_eq!(app.wb.sheets[0].value(0, 0), Value::Number(11.));
        assert_eq!(app.wb.sources.len(), 1);
        app.do_undo(false);
        assert_eq!(app.wb.sheets[0].value(0, 0), Value::Number(88.));
        assert!(app.wb.sources.is_empty());
        app.do_undo(true);
        assert_eq!(app.wb.sources.len(), 1);
        // An identical import only adds a binding: it must not attach to an older undo step.
        app.start_sheet_link("'Sales Q1'!A1", target.clone());
        app.finish_csv_probe();
        assert_eq!(app.wb.sources.len(), 2);
        app.do_undo(false);
        assert_eq!(app.wb.sources.len(), 1);
        assert_eq!(app.wb.sheets[0].value(0, 0), Value::Number(11.));
        app.start_sheet_link("'Sales Q1'!A1", target.clone());
        assert!(app.set_sheet_name(0, "Renamed Target"));
        app.finish_csv_probe();
        assert_eq!(app.wb.sources.last().unwrap().target_sheet.as_deref(), Some("Renamed Target"));
        let count = app.wb.sources.len();
        app.start_sheet_link("'Sales Q1'!A1", target);
        app.wb.sheets[1].set(0, 0, number(42.));
        app.finish_csv_probe();
        assert_eq!(app.wb.sources.len(), count, "changed input must cancel a pending import");
    }

    #[test]
    fn cancelling_or_replacing_workers_stops_processing_and_discards_ready_writes() {
        let env = crate::test_env::TestEnv::new("csv_cancel_replace");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        let path = env.path("replace.csv");
        std::fs::write(&path, "1,2\n3,4\n").unwrap();
        app.open_csv_dialog(&path);
        let flag = app
            .dialogs.data.csv_dlg
            .as_ref()
            .unwrap()
            .pending
            .as_ref()
            .unwrap()
            .cancelled
            .clone();
        app.dialogs.data.csv_dlg.as_mut().unwrap().reload();
        assert!(flag.load(Ordering::Relaxed));
        let dlg = app.dialogs.data.csv_dlg.as_mut().unwrap();
        dlg.wait_preview();
        let dlg = app.dialogs.data.csv_dlg.take().unwrap();
        app.confirm_csv(dlg);
        let flag = app.app.csv_job.as_ref().unwrap().worker.cancelled.clone();
        app.cancel_csv_job();
        assert!(flag.load(Ordering::Relaxed));
        assert_eq!(app.undo.depth(), (0, 0));
        assert!(app.wb.sources.is_empty() && !app.wb.dirty);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
        let mut checks = 0;
        let enormous = format!("\"{}\"", "x".repeat(100_000));
        assert!(csv::records_strict_while(&enormous, ',', '"', || {
            checks += 1;
            checks < 3
        })
        .is_err());
        assert_eq!(checks, 3);
    }

    #[test]
    fn import_keeps_its_original_sheet_but_rejects_document_changes_and_target_overwrites() {
        let env = crate::test_env::TestEnv::new("csv_target_guard");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        let path = env.path("source.csv");
        std::fs::write(&path, "7").unwrap();
        app.sel = (2, 3);
        app.open_csv_dialog(&path);
        app.dialogs.data.csv_dlg.as_mut().unwrap().wait_preview();
        app.sel = (8, 8);
        let dlg = app.dialogs.data.csv_dlg.take().unwrap();
        app.confirm_csv(dlg);
        app.finish_csv_probe();
        assert_eq!(app.wb.sheet(0).value(2, 3), Value::Number(7.));
        assert_eq!(app.sel, (8, 8));
        assert_eq!(app.wb.sources[0].at, (2, 3));
        app.wb.sheets.push(Sheet::new("Other"));
        app.import_csv_from(&path);
        assert!(app.switch_sheet_view(1));
        app.wb.sheet_mut(0).set(8, 9, number(81.));
        app.finish_csv_probe();
        assert_eq!(app.sheet_idx, 1);
        assert_eq!(app.wb.sheet(0).value(8, 8), Value::Number(7.));
        assert_eq!(app.wb.sheet(0).value(8, 9), Value::Number(81.));
        assert_eq!(app.wb.sheet(1).value(8, 8), Value::Empty);
        app.sel = (8, 8);
        app.import_csv_from(&path);
        app.doc_uid = crate::next_doc_uid();
        app.finish_csv_probe();
        assert_eq!(app.wb.sheet(1).value(8, 8), Value::Empty);
        app.import_csv_from(&path);
        app.wb.sheet_mut(1).set(8, 8, number(90.));
        app.finish_csv_probe();
        assert_eq!(app.wb.sheet(1).value(8, 8), Value::Number(90.));
        assert_eq!(app.undo.depth(), (2, 0));
    }

    #[test]
    fn wizard_checks_only_the_cells_it_will_write_since_opening() {
        let env = crate::test_env::TestEnv::new("csv_preview_edit");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        let path = env.path("ragged.csv");
        std::fs::write(&path, "1,2\n3").unwrap();
        app.wb.sheet_mut(0).set(7, 8, number(0.));
        app.open_csv_dialog(&path);
        app.wb.sheet_mut(0).set(7, 8, number(-0.));
        app.wb.sheet_mut(0).set(1, 1, number(70.)); // the short row leaves B2 alone
        let mut dlg = app.dialogs.data.csv_dlg.take().unwrap();
        assert!(dlg.valid(&app));
        dlg.wait_preview();
        app.confirm_csv(dlg);
        app.finish_csv_probe();
        let Value::Number(zero) = app.wb.sheet(0).value(7, 8) else { panic!("number") };
        assert!(zero.is_sign_negative());
        assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(3.));
        assert_eq!(app.wb.sheet(0).value(1, 1), Value::Number(70.));
        app.open_csv_dialog(&path);
        app.wb.sheet_mut(0).set(1, 0, number(80.));
        let mut dlg = app.dialogs.data.csv_dlg.take().unwrap();
        dlg.wait_preview();
        app.confirm_csv(dlg);
        app.finish_csv_probe();
        assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(80.));
        assert_eq!(app.undo.depth(), (1, 0));
    }

    #[test]
    fn unrelated_edits_and_first_save_receipt_preserve_import_but_target_structure_cancels_it() {
        let env = crate::test_env::TestEnv::new("csv_save_receipt");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.wb.sheets.push(Sheet::new("Other"));
        let csv = env.path("saved.csv");
        let xlsx = env.path("saved.xlsx");
        std::fs::write(&csv, "24").unwrap();
        app.import_csv_from(&csv);
        app.wb.sheet_mut(1).set(1, 1, number(31.));
        app.doc_gen = app.doc_gen.wrapping_add(1);
        let receipt = sheetcore::xlsx::save_atomic_with_receipt(&xlsx, &app.wb).unwrap();
        receipt.apply_to(&mut app.wb);
        app.wb.path = Some(xlsx.clone());
        app.finish_csv_probe();
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(24.));
        assert_eq!(app.wb.sheet(1).value(1, 1), Value::Number(31.));
        assert!(matches!(&app.wb.sources[0].kind, Kind::Csv {path,..} if path == "saved.csv"));
        sheetcore::xlsx::save_atomic(&xlsx, &app.wb).unwrap();
        assert_eq!(
            sheetcore::xlsx::load(&xlsx).unwrap().sheet(0).value(0, 0),
            Value::Number(24.)
        );
        let depth = app.undo.depth();
        app.sel = (50, 0);
        app.import_csv_from(&csv);
        app.wb
            .sheet_mut(0)
            .apply_structural(&sheetcore::structural::Structural::InsertRows { at: 20, n: 1 });
        app.finish_csv_probe();
        assert_eq!(app.wb.sheet(0).value(50, 0), Value::Empty);
        assert_eq!(app.undo.depth(), depth);
    }

    #[test]
    fn csv_room_and_late_locks_guard_commit_and_published_cells_can_be_undone() {
        let env = crate::test_env::TestEnv::new("csv_room_locks");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        let path = env.path("room.csv");
        std::fs::write(&path, "7,8").unwrap();
        app.import_csv_from(&path);
        app.net = Some(crate::net::host_for_test(91, "test", "csv-room", "test").0);
        app.doc.collab.peer = Some(sheetcore::sync::Peer::new(91));
        app.undo.set_site(91);
        app.finish_csv_probe();
        assert!(app.wb.sources.is_empty());
        app.import_csv_from(&path);
        app.doc.collab.locks.request(0, 0, 1, 92, "other", 0);
        app.finish_csv_probe();
        assert!(app.status.contains("other"), "{}", app.status);
        assert!(app.wb.sources.is_empty() && !app.wb.dirty);
        app.doc.collab.locks.release(0, 0, 1, 92);
        app.import_csv_from(&path);
        app.finish_csv_probe();
        assert_eq!(
            app.doc.collab.peer.as_ref().unwrap().cells[&(0, 0, 1)].value,
            sheetcore::sync::ValueWire::Number(8.)
        );
        app.do_undo(false);
        assert_eq!(
            app.doc.collab.peer.as_ref().unwrap().cells[&(0, 0, 1)].value,
            sheetcore::sync::ValueWire::Empty
        );
    }

    #[test]
    fn refresh_commits_successful_sources_together_and_undo_preserves_unrelated_writes() {
        let env = crate::test_env::TestEnv::new("csv_refresh_overlap");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        let path = env.path("main.csv");
        std::fs::write(&path, "1,2").unwrap();
        app.import_csv_from(&path);
        app.finish_csv_probe();
        let mut src = app.wb.sources[0].clone();
        src.name = "bad".into();
        src.kind = Kind::Csv {
            path: env.path("missing.csv").to_string_lossy().into(),
            delim: ',',
            header: false,
        };
        app.wb.sources.push(src);
        let mut other = Sheet::new("Other");
        other.set(0, 0, number(5.));
        app.wb.sheets.push(other);
        app.wb.sources.push(Source {
            name: "internal".into(),
            kind: Kind::Internal {
                sheet: "Other".into(),
                rect: (0, 0, 0, 0),
            },
            at: (1, 0),
            target_sheet: None,
            rows: 1,
            cols: 1,
            csv_opts: None,
        });
        std::fs::write(&path, "3\n4").unwrap();
        app.refresh_import();
        app.finish_csv_probe();
        assert!(app.status.contains("成功 2，失败 1"), "{}", app.status);
        assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(5.));
        app.wb.sheet_mut(0).set(5, 5, number(99.));
        app.do_undo(false);
        assert_eq!((app.wb.sources[0].rows, app.wb.sources[0].cols), (1, 2));
        assert_eq!(app.wb.sheet(0).value(5, 5), Value::Number(99.));
        app.do_undo(true);
        assert_eq!((app.wb.sources[0].rows, app.wb.sources[0].cols), (2, 1));
        assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(5.));
        app.wb.sources.truncate(1);
        std::fs::write(&path, "\"broken").unwrap();
        let depth = app.undo.depth();
        app.wb.dirty = false;
        app.refresh_import();
        app.finish_csv_probe();
        assert_eq!(app.undo.depth(), depth);
        assert!(!app.wb.dirty);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(3.));
    }

    #[test]
    fn refresh_discards_an_old_binding_and_reimport_rebinds_a_detached_source() {
        use sheetcore::structural::{apply_structural_wb, Structural};

        let env = crate::test_env::TestEnv::new("csv_refresh_structural_binding");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        let file = env.path("registered.csv");
        std::fs::write(&file, "1\n2").unwrap();
        app.sel = (4, 0);
        app.import_csv_from(&file);
        app.finish_csv_probe();
        let name = app.wb.sources[0].name.clone();
        app.wb.sheet_mut(0).set(3, 0, number(71.));
        let depth = app.undo.depth();
        std::fs::write(&file, "3").unwrap();
        app.refresh_import();
        apply_structural_wb(&mut app.wb, 0, &Structural::InsertRows { at: 0, n: 1 });
        assert_eq!(app.wb.sources[0].at, (5, 0));
        app.finish_csv_probe();
        assert!(app.status.contains("已取消"), "{}", app.status);
        assert_eq!(app.undo.depth(), depth);
        assert_eq!(app.wb.sheet(0).value(4, 0), Value::Number(71.));
        assert_eq!(app.wb.sheet(0).value(5, 0), Value::Number(1.));

        apply_structural_wb(&mut app.wb, 0, &Structural::DeleteRows { at: 5, n: 1 });
        let pkg = env.path("binding.xlsx");
        sheetcore::xlsx::save_atomic(&pkg, &app.wb).unwrap();
        app.wb = sheetcore::xlsx::load(&pkg).unwrap();
        app.refresh_import();
        app.finish_csv_probe();
        assert!(app.status.contains(external::UNBOUND_SOURCE), "{}", app.status);
        assert_eq!(app.undo.depth(), depth);
        assert_eq!(app.wb.sheet(0).value(5, 0), Value::Number(2.));

        app.sel = (9, 1);
        app.import_csv_from(&file);
        app.finish_csv_probe();
        assert_eq!(app.wb.sources.len(), 1);
        assert_eq!(app.wb.sources[0].name, name);
        assert_eq!(app.wb.sources[0].at, (9, 1));
        std::fs::write(&file, "4").unwrap();
        app.refresh_import();
        app.finish_csv_probe();
        assert_eq!(app.wb.sheet(0).value(9, 1), Value::Number(4.));
        assert_eq!(app.wb.sheet(0).value(5, 0), Value::Number(2.));
    }

    #[test]
    fn partial_cell_shift_restores_imported_cells_and_their_binding_in_one_undo() {
        let env = crate::test_env::TestEnv::new("csv_shift_cell_binding");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        let file = env.path("cell-ray.csv");
        std::fs::write(&file, "1,2").unwrap();
        app.sel = (4, 1);
        app.import_csv_from(&file);
        app.finish_csv_probe();
        let source = app.wb.sources[0].clone();
        let depth = app.undo.depth();
        app.sel = (1, 1);
        app.sel_end = (2, 2);
        let pending = Target::current(&app, (4, 1));
        app.shift_cells(true, false);
        assert!(!pending.valid(&app));
        assert_eq!(app.wb.sources[0].at, (6, 1));
        assert_eq!(app.wb.sheet(0).value(6, 1), Value::Number(1.));
        assert_eq!(app.wb.sheet(0).value(5, 1), Value::Empty);
        assert_eq!(app.undo.depth().0, depth.0 + 1);
        app.do_undo(false);
        assert_eq!(app.wb.sources[0], source);
        assert_eq!(app.wb.sheet(0).value(4, 2), Value::Number(2.));
        app.do_undo(true);
        assert_eq!(app.wb.sources[0].at, (6, 1));
        app.sel = (1, 1);
        app.sel_end = app.sel;
        app.shift_cells(false, false);
        assert!(matches!(app.wb.sources[0].kind, Kind::Unbound(_)));
        assert!(app.status.contains("重新选择区域"), "{}", app.status);
        app.do_undo(false);
        assert_eq!(app.wb.sources[0].at, (6, 1));
        assert!(matches!(app.wb.sources[0].kind, Kind::Csv { .. }));
        assert_eq!(app.wb.sheet(0).value(6, 1), Value::Number(1.));
        assert_eq!(app.wb.sheet(0).value(6, 2), Value::Number(2.));
    }

    #[test]
    fn refresh_checks_internal_source_versions_and_undoes_a_size_only_change() {
        let env = crate::test_env::TestEnv::new("csv_refresh_size_only");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        let path = env.path("shape.csv");
        std::fs::write(&path, "x").unwrap();
        app.import_csv_from(&path);
        app.finish_csv_probe();
        std::fs::write(&path, "x,").unwrap();
        app.refresh_import();
        app.finish_csv_probe();
        assert_eq!(app.wb.sources[0].cols, 2);
        app.do_undo(false);
        assert_eq!(app.wb.sources[0].cols, 1);
        app.do_undo(true);
        assert_eq!(app.wb.sources[0].cols, 2);
        app.wb.sheets.push(Sheet::new("Other"));
        app.wb.sources.push(Source {
            name: "reference".into(),
            kind: Kind::Internal {
                sheet: "Other".into(),
                rect: (0, 0, 0, 0),
            },
            at: (0, 0),
            target_sheet: None,
            rows: 1,
            cols: 1,
            csv_opts: None,
        });
        app.refresh_import();
        app.wb.sheet_mut(1).set(0, 0, number(81.));
        app.finish_csv_probe();
        assert!(app.status.contains("已改变"), "{}", app.status);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("x".into()));
        app.wb.sheet_mut(0).protection = Some(Default::default());
        let depth = app.undo.depth();
        app.refresh_import();
        app.finish_csv_probe();
        assert!(app.status.contains("受保护"), "{}", app.status);
        assert_eq!(app.undo.depth(), depth);
    }

    #[test]
    fn large_csv_validates_tail_and_preserves_columns_outside_preview() {
        let env = crate::test_env::TestEnv::new("csv_large_preview");
        let path = env.path("large.csv");
        let mut csv = "1,2\n".repeat(34_000);
        csv.push_str("late,wide,row\n");
        std::fs::write(&path, &csv).unwrap();
        let ctx = egui::Context::default();
        let app = SheetApp::new_with_context(&ctx, None);
        let mut dialog = CsvDlg::new(&path, Target::current(&app, (0, 0)), &app.wb);
        assert!(dialog.pending.is_some());
        // Wait for this dialog's worker without mutating the UI or workbook.
        dialog.wait_preview();
        assert_eq!(dialog.cols, 3);
        assert_eq!(dialog.preview().len(), 8);
        assert_eq!(dialog.records.as_ref().unwrap().row_count, 34_001);
        csv.push_str("\"unterminated");
        std::fs::write(&path, csv).unwrap();
        dialog.reload();
        dialog.wait_preview();
        assert!(dialog.err.is_some());
        assert!(dialog.preview().is_empty());
    }

    /// 按给定的保留上限预览 `before`，把文件换成 `after`，再确认导入。
    fn confirm_after_replacing(before: &[u8], after: &[u8], retain_cap: usize, check: impl FnOnce(&SheetApp)) {
        let env = crate::test_env::TestEnv::new("csv-replaced-after-preview");
        let path = env.path("scheduled.csv");
        std::fs::write(&path, before).unwrap();
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let mut dialog = CsvDlg::new(&path, Target::current(&app, (0, 0)), &app.wb);
        dialog.wait_preview();
        let (limits, cancel) = (dialog.limits, AtomicBool::new(false));
        dialog.apply(read_csv_summary(&path, None, None, '"', false, limits, retain_cap, &cancel));
        assert!(dialog.err.is_none(), "{:?}", dialog.err);
        assert_eq!(dialog.preview()[0], ["旧", "17"]);
        let seen = dialog.records.as_ref().unwrap();
        let reread = retain_cap == 1;
        assert_eq!(seen.raw_bytes.is_none() && seen.decoded_text.is_none(), reread);
        assert_eq!(seen.source_digest.is_some(), reread);
        std::fs::write(&path, after).unwrap();
        app.confirm_csv(dialog);
        app.finish_csv_probe();
        check(&app);
    }

    #[test]
    fn a_file_replaced_after_its_preview_never_imports_unseen_rows() {
        let old = "旧,17\n乙,23\n";
        // 行列数与预览相同，或者更少、更多，都不是用户看过的内容。
        let replacements = ["新,31\n丙,37\n", "新,31\n", "新,31\n丙,37\n丁,41,x\n"];
        let utf8 = |text: &str| text.as_bytes().to_vec();
        let utf16 = |text: &str| -> Vec<u8> {
            std::iter::once(0xFEFF).chain(text.encode_utf16()).flat_map(u16::to_le_bytes).collect()
        };
        let shows_preview = |app: &SheetApp| {
            assert_eq!(app.wb.sheet(0).value(0, 0), Value::text("旧"), "{}", app.status);
            assert_eq!(app.wb.sheet(0).value(1, 1), Value::Number(23.0));
            assert_eq!(app.wb.sheet(0).used_bounds(), Some((0, 0, 1, 1)));
        };
        for encode in [&utf8 as &dyn Fn(&str) -> Vec<u8>, &utf16] {
            for new in replacements {
                // 内容留在内存里：导入的就是预览时的数据，与磁盘上的新版本无关。
                confirm_after_replacing(&encode(old), &encode(new), RETAIN_CAP, shows_preview);
                // 内容没有保留：重新读到的不是同一份，整次拒绝，不留下任何改动。
                confirm_after_replacing(&encode(old), &encode(new), 1, |app| {
                    assert!(app.status.contains(SOURCE_CHANGED_ERR), "{}", app.status);
                    assert_eq!(app.wb.sheet(0).used_bounds(), None);
                    assert!(!app.wb.dirty && app.wb.sources.is_empty());
                    assert_eq!(app.undo.depth(), (0, 0));
                });
            }
            // 文件没有变，重新读取后照常导入。
            confirm_after_replacing(&encode(old), &encode(old), 1, shows_preview);
        }
    }

    #[test]
    fn phase5_bg_gate_csv_import_rejects_coord_epoch_advance_and_keeps_ordinary_edit() {
        use sheetcore::structural::{Structural, apply_structural_wb};

        let env = crate::test_env::TestEnv::new("phase5-bg-gate-csv-import");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.wb.sheets.push(Sheet::new("Other"));
        let path = env.path("data.csv");
        std::fs::write(&path, "10,20\n").unwrap();

        // Ordinary edit on another sheet must NOT cancel pending CSV import.
        app.sel = (0, 0);
        app.import_csv_from(&path);
        app.wb.sheet_mut(1).set(3, 3, number(5.0));
        app.doc_gen += 1;
        app.finish_csv_probe();
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(10.0));
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(20.0));
        assert_eq!(app.wb.sources.len(), 1);
        let depth = app.undo.depth();

        // Structural edit on ANOTHER sheet advances wb.coord_epoch() while leaving sheet 0's
        // coordinate_revision() unchanged: pending CSV import must abort cleanly.
        app.sel = (4, 0);
        app.import_csv_from(&path);
        let rev_before = app.wb.sheet(0).coordinate_revision();
        apply_structural_wb(&mut app.wb, 1, &Structural::InsertRows { at: 0, n: 1 });
        assert_eq!(app.wb.sheet(0).coordinate_revision(), rev_before);
        app.finish_csv_probe();
        assert!(app.status.contains("已取消"), "{}", app.status);
        assert_eq!(app.wb.sheet(0).value(4, 0), Value::Empty);
        assert_eq!(app.undo.depth(), depth);
        assert_eq!(app.wb.sources.len(), 1);

        // Sheet-link background import also aborts when wb.coord_epoch() advances mid-flight.
        app.wb.sheet_mut(1).set(0, 0, number(88.0));
        app.sel = (6, 0);
        let link_target = Target::current(&app, (6, 0));
        app.start_sheet_link("Other!A1", link_target);
        apply_structural_wb(&mut app.wb, 1, &Structural::InsertCols { at: 5, n: 1 });
        app.finish_csv_probe();
        assert!(app.status.contains("已取消"), "{}", app.status);
        assert_eq!(app.wb.sheet(0).value(6, 0), Value::Empty);
        assert_eq!(app.undo.depth(), depth);
        assert_eq!(app.wb.sources.len(), 1);
    }

    #[test]
    fn cow_fast_path_skips_keys_vec_and_preserves_data_rects_revision_and_undo() {
        let env = crate::test_env::TestEnv::new("csv-cow-skip-keys");
        let ctx = egui::Context::default();

        // Build a 17,000-row x 2-col CSV (34,000 cells > COW_BATCH_THRESHOLD = 16,384).
        let path = env.path("large_cow.csv");
        let mut csv = String::with_capacity(512 * 1024);
        for r in 0..17_000u32 {
            csv.push_str(&format!("{},row_{r:05}\n", r + 1));
        }
        std::fs::write(&path, &csv).unwrap();

        // 1. Direct `prepare()` (no preview): must take CoW fast path with empty keys Vec,
        //    exact bounding rect, and 200-cell leading revision sample.
        let mut app = SheetApp::new_with_context(&ctx, None);
        let target = Target::current(&app, (0, 0));
        let cancel = AtomicBool::new(false);
        let prepared = prepare(
            Request::Import {
                path: path.clone(),
                delim: ',',
                header: false,
                opts: CsvOpts::default(),
                parsed: None,
            }
            .into(),
            target.clone(),
            None,
            Vec::new(),
            app.wb.sheet(0).reorder_snapshot(),
            Vec::new(),
            &cancel,
        )
        .unwrap();
        assert!(prepared.keys.is_empty() && prepared.keys.capacity() == 0);
        assert!(matches!(prepared.history, PreparedHistory::Cow(Some(_))));
        assert_eq!(prepared.rects, vec![(0, 0, 16_999, 1)]);
        assert_eq!(prepared.changed, 34_000);
        assert_eq!(prepared.revision_sample.len(), sheetcore::revision::MAX_CELLS);
        assert_eq!((prepared.revision_sample[0].row, prepared.revision_sample[0].col), (0, 0));
        assert_eq!(prepared.revision_sample[0].after.value, Value::Number(1.0));
        assert_eq!((prepared.revision_sample[1].row, prepared.revision_sample[1].col), (0, 1));
        assert_eq!(prepared.revision_sample[1].after.value, Value::Text("row_00000".into()));

        // 2. End-to-end CsvDlg confirm (`parsed: Some(...)`, row_count > COW_BATCH_THRESHOLD -> key_limit=Some(0)):
        //    preserves exact cells, sources, revision sample, undo, and redo.
        let mut dlg = CsvDlg::new(&path, target, &app.wb);
        dlg.wait_preview();
        assert_eq!(dlg.records.as_ref().unwrap().row_count, 17_000);
        app.confirm_csv(dlg);
        app.finish_csv_probe();
        assert_eq!(app.wb.sheet(0).len(), 34_000);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(1.0));
        assert_eq!(app.wb.sheet(0).value(8_500, 1), Value::Text("row_08500".into()));
        assert_eq!(app.wb.sheet(0).value(16_999, 0), Value::Number(17_000.0));
        assert_eq!(app.wb.sources.len(), 1);
        assert_eq!((app.wb.sources[0].rows, app.wb.sources[0].cols), (17_000, 2));

        // 3. Refresh where first 600 rows (covering > 2 full 256-row pages) are UNCHANGED and row 600+ changed:
        //    `sample_revision_deltas_from_rects` must skip unchanged pages and still sample 200 deltas starting at row 600.
        let mut csv_updated = String::with_capacity(512 * 1024);
        for r in 0..17_000u32 {
            if r < 600 {
                csv_updated.push_str(&format!("{},row_{r:05}\n", r + 1));
            } else {
                csv_updated.push_str(&format!("{},upd_{r:05}\n", r + 100_001));
            }
        }
        std::fs::write(&path, &csv_updated).unwrap();
        let prep_ref = prepare(
            Request::Refresh.into(),
            Target::current(&app, (0, 0)),
            app.wb.path.clone(),
            app.wb.sources.clone(),
            app.wb.sheet(0).reorder_snapshot(),
            Vec::new(),
            &cancel,
        )
        .unwrap();
        assert!(prep_ref.keys.is_empty() && prep_ref.keys.capacity() == 0);
        assert!(matches!(prep_ref.history, PreparedHistory::Cow(Some(_))));
        assert_eq!(prep_ref.revision_sample.len(), sheetcore::revision::MAX_CELLS);
        assert_eq!((prep_ref.revision_sample[0].row, prep_ref.revision_sample[0].col), (600, 0));
        assert_eq!(prep_ref.revision_sample[0].before.value, Value::Number(601.0));
        assert_eq!(prep_ref.revision_sample[0].after.value, Value::Number(100_601.0));

        // 4. Undo & redo of the CoW CSV import restores blank sheet and full data cleanly.
        app.do_undo(false);
        assert!(app.wb.sheet(0).is_empty(), "undo must restore blank sheet cleanly");
        app.do_undo(true);
        assert_eq!(app.wb.sheet(0).len(), 34_000);
        assert_eq!(app.wb.sheet(0).value(16_999, 1), Value::Text("row_16999".into()));
    }

    #[test]
    fn f30_read_csv_bytes_capped_rejects_oversized_declared_growing_stream_and_cancel() {
        let cancel = AtomicBool::new(false);
        // 1. Declared size exceeding cap fails before preallocation (must never abort on huge len).
        let err = read_csv_bytes_capped(std::io::Cursor::new(b"a,b\n"), u64::MAX / 2, 1024, &cancel)
            .err()
            .unwrap();
        assert!(matches!(err, CsvReadError::TooLarge(n) if n == u64::MAX / 2));

        // 2. Growing stream whose actual bytes exceed cap is stopped at cap + 1.
        let payload = vec![b'a'; 2048];
        let err = read_csv_bytes_capped(std::io::Cursor::new(&payload), 16, 1024, &cancel)
            .err()
            .unwrap();
        assert!(matches!(err, CsvReadError::TooLarge(n) if n > 1024));

        // 3. Cancellation stops immediately before reading.
        let cancelled = AtomicBool::new(true);
        let err = read_csv_bytes_capped(std::io::Cursor::new(b"a,b\n"), 4, 1024, &cancelled)
            .err()
            .unwrap();
        assert!(matches!(err, CsvReadError::Cancelled(_)));

        // 4. Within cap succeeds cleanly.
        let ok = read_csv_bytes_capped(std::io::Cursor::new(b"a,b\n"), 4, 1024, &cancel).unwrap();
        assert_eq!(ok, b"a,b\n");
    }

    #[test]
    fn f30_read_csv_summary_rejects_over_grid_and_decode_cancel() {
        let env = crate::test_env::TestEnv::new("f30-csv-summary-bounds");
        let wide_path = env.path("wide.csv");
        let wide = format!("{}\n", "1,".repeat(sheetcore::sync::MAX_COLS as usize + 5));
        std::fs::write(&wide_path, &wide).unwrap();
        let cancel = AtomicBool::new(false);
        let err = read_csv_summary(&wide_path, Some(','), Some(Encoding::Utf8), '"', false, (1_048_576, 16_384), RETAIN_CAP, &cancel)
            .err()
            .unwrap();
        assert!(err.contains("超出工作表边界"), "unexpected error: {err}");

        // Cancelled decode returns cancel error cleanly.
        let cancelled = AtomicBool::new(true);
        let err = decode_csv_cancellable(b"\xFF\xFEa\x00,\x00b\x00", None, &cancelled)
            .err()
            .unwrap();
        assert!(err.contains("已取消"), "unexpected error: {err}");
    }

    #[test]
    fn f62_csv_import_worker_thread_is_named() {
        let worker = Worker::start(|_| {
            Ok(std::thread::current()
                .name()
                .unwrap_or("")
                .to_owned())
        });
        let name = loop {
            if let Some(res) = worker.poll() {
                break res.unwrap();
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        };
        assert_eq!(name, "cellan-csv-import");
    }
}

#[cfg(test)]
mod m5p2a_k;

#[cfg(test)]
#[path = "m5p2c_m_csv.rs"]
mod m5p2c_m;
