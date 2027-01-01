use super::{cell_name, formula, json, range_label, FValue, JsonValue, SheetApp, Value};
use crate::ai_runtime::sheet_ref;
use eframe::egui;
use sheetcore::Workbook;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};

pub(super) fn add_inspect_sizes(
    sh: &sheetcore::Sheet,
    (r1, c1, r2, c2): (u32, u32, u32, u32),
    payload: &mut JsonValue,
) {
    let default_col_w = sh.cols.default_size().round() as i64;
    let default_row_h = sh.rows.default_size().round() as i64;
    let mut col_widths = serde_json::Map::new();
    for cc in c1..=c2 {
        let w = sh.cols.size(cc);
        if (w - sh.cols.default_size()).abs() >= 0.5 {
            let col_lbl = cell_name(0, cc);
            col_widths.insert(
                col_lbl.trim_end_matches('1').to_string(),
                json!(w.round() as i64),
            );
        }
    }
    let mut row_heights = serde_json::Map::new();
    for rr in r1..=r2 {
        let h = sh.rows.size(rr);
        if (h - sh.rows.default_size()).abs() >= 0.5 {
            row_heights.insert((rr + 1).to_string(), json!(h.round() as i64));
        }
    }
    payload["default_col_width_px"] = json!(default_col_w);
    payload["default_row_height_px"] = json!(default_row_h);
    if !col_widths.is_empty() {
        payload["col_widths_px"] = JsonValue::Object(col_widths);
    }
    if !row_heights.is_empty() {
        payload["row_heights_px"] = JsonValue::Object(row_heights);
    }
}

pub(crate) enum AiToolOutput {
    Ready(String, JsonValue),
    Calculating(AiToolCalculation),
    Reordering {
        op_desc: String,
        range_lbl: String,
    },
}

impl From<(String, JsonValue)> for AiToolOutput {
    fn from((label, result): (String, JsonValue)) -> Self {
        Self::Ready(label, result)
    }
}

type ToolRead = Box<dyn Fn(WorkbookToolView<'_>) -> (String, JsonValue) + Send>;
type SnapshotDone = (
    (String, JsonValue),
    Arc<Workbook>,
    Option<Arc<formula::deps::Deps>>,
    ToolRead,
);

/// A calculated copy kept while manual calculation prevents updating the visible workbook.
/// `replay` lists cells the assistant wrote after the copy was calculated.
pub(super) struct AiCalcBase {
    revision: (u64, u64, u64),
    wb: Arc<Workbook>,
    deps: Option<Arc<formula::deps::Deps>>,
    replay: Vec<(usize, u32, u32)>,
}

impl AiCalcBase {
    #[cfg(test)]
    pub(super) fn has_deps(&self) -> bool {
        self.deps.is_some()
    }
}

fn workbook_supports_incremental_ai_calc(wb: &Workbook) -> bool {
    !wb.calc_iterate
        && !wb.sheets.iter().any(|s| {
            !s.spilled.is_empty() || !s.spill_shapes.is_empty() || !s.arrays.is_empty()
        })
}

pub(crate) struct AiToolCalculation {
    kind: CalcKind,
    precomputed: Option<PrecomputedRead>,
}

/// The observation belongs to the job that produced it. A cancelled or stale
/// job cannot replace the verification data of a concurrent read.
pub(super) enum PrecomputedRead {
    Range((u32, u32, u32, u32), u64),
    Search(SearchCacheState),
}

impl AiToolCalculation {
    fn new(kind: CalcKind) -> Self {
        Self {
            kind,
            precomputed: None,
        }
    }

    pub(super) fn take_precomputed_read(&mut self) -> Option<PrecomputedRead> {
        self.precomputed.take()
    }

    pub(super) fn allow_same_session_edits(&mut self) {
        if let CalcKind::Live {
            allow_same_session_edits,
            ..
        } = &mut self.kind
        {
            *allow_same_session_edits = true;
        }
    }
}

const EVAL_PREVIEW_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

type SearchWorkerOutput = Option<(String, JsonValue, SearchCacheState)>;

/// Automatic calculation fingerprint distinguishing pure silent background
/// recalculation completion from local/remote edits, structural changes, restores,
/// tab switches, or collaboration transitions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct CalcLiveToken {
    pub(super) revision: (u64, u64, u64),
    /// `(doc.instance_epoch, doc.collab.collab_session_epoch)`.
    pub(super) session_epochs: (u64, u64),
    pub(super) wb_epoch: u64,
    pub(super) recalc_epoch_bumps: u64,
    pub(super) silent_recalc_bumps: u64,
    /// Steps recorded in this workbook. `UndoStack::checkpoint` would also count other workbooks.
    pub(super) recorded_steps: u64,
    pub(super) coord_epoch: u64,
    pub(super) sheet_count: usize,
}

enum CalcKind {
    Verification {
        rx: mpsc::Receiver<(
            Arc<Workbook>,
            Result<JsonValue, String>,
            Option<((u32, u32, u32, u32), u64)>,
        )>,
        revision: (u64,u64,u64),
    },
    ProfileWaiting { args: JsonValue, calculation: Box<AiToolCalculation> },
    Profile {
        rx: mpsc::Receiver<(
            Result<JsonValue, String>,
            Option<((u32, u32, u32, u32), u64)>,
        )>,
        cancel: Arc<AtomicBool>,
        revision: (u64,u64,u64),
    },
    SearchWaiting { args: JsonValue, calculation: Box<AiToolCalculation> },
    Search {
        rx: mpsc::Receiver<SearchWorkerOutput>,
        cancel: Arc<AtomicBool>,
        revision: (u64, u64, u64),
    },
    EvalPreviewWaiting { args: JsonValue, calculation: Box<AiToolCalculation> },
    EvalPreview {
        rx: mpsc::Receiver<Option<(String, JsonValue)>>,
        cancel: Arc<AtomicBool>,
        revision: (u64, u64, u64),
    },
    /// Automatic calculation: the app's background job (incremental where possible)
    /// writes its result into the live workbook, then the tool reads that.
    Live {
        read: Option<ToolRead>,
        token: CalcLiveToken,
        allow_same_session_edits: bool,
    },
    /// Manual calculation: calculate a private copy without touching the visible values.
    Snapshot {
        rx: mpsc::Receiver<SnapshotDone>,
        cancel: Arc<AtomicBool>,
        progress: Arc<(AtomicUsize, AtomicUsize)>,
        revision: (u64, u64, u64),
    },
}

impl Drop for AiToolCalculation {
    fn drop(&mut self) {
        if let CalcKind::Snapshot { cancel, .. }
            | CalcKind::Profile { cancel, .. }
            | CalcKind::Search { cancel, .. }
            | CalcKind::EvalPreview { cancel, .. } = &self.kind
        {
            cancel.store(true, Ordering::Relaxed);
        }
    }
}

pub(super) enum CalcPoll {
    Pending(Option<(usize, usize)>),
    Ready(#[allow(dead_code)] String, JsonValue),
    Failed(String),
}

impl SheetApp {
    /// Compute on a private read-only snapshot. A late result is discarded if the
    /// workbook changed, and a verified snapshot can be reused by the next script.
    pub(super) fn start_ai_verification(&mut self, ctx: &egui::Context, args: JsonValue) -> AiToolOutput {
        let Some(si) = self.resolve_sheet_index(args["sheet"].as_str()) else {
            return ("核对失败".into(), json!({"ok":false,"error":"未找到核对工作表"})).into();
        };
        if self.ai_calculated_workbook().is_none() {
            return ("核对失败".into(), json!({"ok":false,"error":"工作簿需要先完成重算"})).into();
        }
        let snapshot = self.take_python_snapshot();
        // Fingerprint exactly what the verification worker read. The live
        // manual cache may contain a different value for the same formula.
        let revision = self.ai_calc_revision();
        let wake = ctx.clone();
        let (tx, rx) = mpsc::channel();
        let job = std::thread::Builder::new().name("ai-verify".into()).spawn(move || {
            let result = super::verification::compute(&snapshot, &snapshot, si, &args);
            let range_hash = if result.is_ok() {
                args.get("range")
                    .and_then(JsonValue::as_str)
                    .and_then(super::checked_ai_range)
                    .map(|rect| {
                        let hash = super::turn::python_range_hash(&snapshot, si, rect);
                        (rect, hash)
                    })
            } else {
                None
            };
            let _ = tx.send((snapshot, result, range_hash));
            wake.request_repaint();
        });
        if job.is_err() {
            return ("核对失败".into(), json!({"ok":false,"error":"无法启动后台核对"})).into();
        }
        AiToolOutput::Calculating(AiToolCalculation::new(CalcKind::Verification { rx, revision }))
    }

    pub(super) fn start_ai_profile(
        &mut self,
        ctx: &egui::Context,
        args: JsonValue,
    ) -> AiToolOutput {
        let Some(wb) = self.ai_calculated_workbook() else {
            if let AiToolOutput::Calculating(job) =
                self.with_calculated_ai_view(ctx, Box::new(|_| (String::new(), JsonValue::Null)))
            {
                return AiToolOutput::Calculating(AiToolCalculation::new(
                    CalcKind::ProfileWaiting {
                        args,
                        calculation: Box::new(job),
                    },
                ));
            }
            return (
                "列统计失败".into(),
                json!({"ok":false,"error":"计算结果尚未就绪"}),
            )
                .into();
        };
        let view = WorkbookToolView {
            wb,
            sheet_idx: self.sheet_idx,
        };
        let Some(index) = view.resolve_sheet_index(args["sheet"].as_str()) else {
            return (
                "列统计失败".into(),
                json!({"ok":false,"error":"未找到工作表"}),
            )
                .into();
        };
        let mut sheet = wb.sheet(index).search_snapshot();
        sheet.hidden_rows = wb.sheet(index).hidden_rows.clone();
        sheet.hidden_rows_user = wb.sheet(index).hidden_rows_user.clone();
        let styles = wb.styles.clone();
        let date_system = wb.date_system;
        let date_1904 = date_system.is_1904();
        let wake = ctx.clone();
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        if let Err(error) = std::thread::Builder::new().name("ai-column-profile".into()).spawn(move || {
            let result =
                super::profile::compute(&sheet, &styles, date_system, &args, &worker_cancel);
            let skip_hidden = args
                .get("skip_hidden")
                .and_then(JsonValue::as_bool)
                .unwrap_or(false);
            let range_hash = if result.is_ok()
                && !skip_hidden
                && !worker_cancel.load(Ordering::Relaxed)
            {
                args.get("range")
                    .and_then(JsonValue::as_str)
                    .and_then(super::checked_ai_range)
                    .map(|rect| {
                        let exact = args.get("mode").and_then(JsonValue::as_str) == Some("exact");
                        let header = args.get("header").and_then(JsonValue::as_bool).unwrap_or(false);
                        let obs_rect = super::profile::sampled_rect(rect, exact, header);
                        let hash = super::turn::sheet_range_hash(&sheet, &styles, date_1904, obs_rect);
                        (obs_rect, hash)
                    })
            } else {
                None
            };
            let _ = tx.send((result, range_hash));
            wake.request_repaint();
        }) {
            return ("列统计失败".into(),json!({"ok":false,"error":format!("无法启动列统计：{error}")})).into();
        }
        AiToolOutput::Calculating(AiToolCalculation::new(CalcKind::Profile {
            rx,
            cancel,
            revision: self.ai_calc_revision(),
        }))
    }

    /// Run `search_cells` off the UI thread against CoW sheet snapshots of the calculated
    /// workbook, checking cancellation between sheets and 256-row bands.
    pub(super) fn start_ai_search_cells(
        &mut self,
        ctx: &egui::Context,
        args: &JsonValue,
    ) -> AiToolOutput {
        let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("").trim();
        if query.is_empty() {
            return ("搜索为空".into(), json!({"ok": false, "error": "query 不能为空"})).into();
        }
        let Some(wb) = self.ai_calculated_workbook() else {
            if let AiToolOutput::Calculating(job) =
                self.with_calculated_ai_view(ctx, Box::new(|_| (String::new(), JsonValue::Null)))
            {
                return AiToolOutput::Calculating(AiToolCalculation::new(
                    CalcKind::SearchWaiting {
                        args: args.clone(),
                        calculation: Box::new(job),
                    },
                ));
            }
            return (
                "搜索失败".into(),
                json!({"ok": false, "error": "计算结果尚未就绪"}),
            )
                .into();
        };
        let view = WorkbookToolView {
            wb,
            sheet_idx: self.sheet_idx,
        };
        let sheet_indices: Vec<usize> = match args.get("sheet").and_then(|v| v.as_str()) {
            Some(name) => match view.resolve_sheet_index(Some(name)) {
                Some(i) => vec![i],
                None => {
                    return ("搜索失败".into(), json!({"ok": false, "error": "未找到工作表"})).into();
                }
            },
            None => (0..wb.sheets.len()).collect(),
        };
        let prepared = PreparedSearchQuery::from_args(query, args);
        let skip_hidden = prepared.skip_hidden;
        let snapshots: Vec<sheetcore::model::Sheet> = sheet_indices
            .into_iter()
            .map(|i| search_snapshot_for(wb.sheet(i), skip_hidden))
            .collect();
        let styles = wb.styles.clone();
        let date_system = wb.date_system;
        let query_owned = query.to_owned();
        let wake = ctx.clone();
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        if let Err(error) = std::thread::Builder::new()
            .name("ai-search-cells".into())
            .spawn(move || {
                let output = search_snapshots_with_query(
                    &query_owned,
                    prepared,
                    &styles,
                    date_system,
                    snapshots,
                    Some(&worker_cancel),
                );
                let _ = tx.send(output);
                wake.request_repaint();
            })
        {
            return (
                "搜索失败".into(),
                json!({"ok": false, "error": format!("无法启动后台搜索：{error}")}),
            )
                .into();
        }
        AiToolOutput::Calculating(AiToolCalculation::new(CalcKind::Search {
            rx,
            cancel,
            revision: self.ai_calc_revision(),
        }))
    }

    /// Run `eval_preview` off the UI thread against an immutable calculated workbook snapshot
    /// with cancellation and a bounded evaluation deadline.
    pub(super) fn start_ai_eval_preview(
        &mut self,
        ctx: &egui::Context,
        args: &JsonValue,
    ) -> AiToolOutput {
        self.start_ai_eval_preview_with_timeout(ctx, args, EVAL_PREVIEW_TIMEOUT)
    }

    pub(super) fn start_ai_eval_preview_with_timeout(
        &mut self,
        ctx: &egui::Context,
        args: &JsonValue,
        timeout: std::time::Duration,
    ) -> AiToolOutput {
        let formula_str = args
            .get("formula")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if formula_str.is_empty() {
            return (
                "公式试算失败".into(),
                json!({"ok": false, "error": "formula 不能为空"}),
            )
                .into();
        }
        let Some(wb) = self.ai_calculated_workbook() else {
            if let AiToolOutput::Calculating(job) =
                self.with_calculated_ai_view(ctx, Box::new(|_| (String::new(), JsonValue::Null)))
            {
                return AiToolOutput::Calculating(AiToolCalculation::new(
                    CalcKind::EvalPreviewWaiting {
                        args: args.clone(),
                        calculation: Box::new(job),
                    },
                ));
            }
            return (
                "公式试算失败".into(),
                json!({"ok": false, "error": "计算结果尚未就绪"}),
            )
                .into();
        };
        let view = WorkbookToolView {
            wb,
            sheet_idx: self.sheet_idx,
        };
        let Some(si) = view.resolve_sheet_index(args.get("sheet").and_then(|v| v.as_str())) else {
            return (
                "公式试算失败".into(),
                json!({"ok": false, "error": "未找到工作表"}),
            )
                .into();
        };
        let at_cell = match parse_eval_preview_at_cell(args) {
            Ok(at) => at,
            Err(error) => {
                return (
                    "公式试算失败".into(),
                    json!({"ok": false, "error": error}),
                )
                    .into();
            }
        };
        let wb_path_for_scrub = self.wb.path.clone();
        let src_wb: &Workbook = if !self.ai_values_calculated()
            && let Some(base) = self.ai.calc_base.as_ref()
            && self.wb.calc_manual
            && base.revision == self.ai_calc_revision()
            && base.replay.is_empty()
        {
            base.wb.as_ref()
        } else {
            &self.wb
        };
        let snapshot = Arc::new(build_scrubbed_eval_snapshot(src_wb, si, formula_str));
        let formula_owned = formula_str.to_owned();
        let wake = ctx.clone();
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        if let Err(error) = std::thread::Builder::new()
            .name("ai-eval-preview".into())
            .spawn(move || {
                let deadline = std::time::Instant::now() + timeout;
                let evaluated = match at_cell {
                    Some(at) => formula::eval_formula_at_cancelable(
                        &snapshot,
                        si,
                        at,
                        &formula_owned,
                        Some(&worker_cancel),
                        Some(deadline),
                    ),
                    None => formula::eval_formula_cancelable(
                        &snapshot,
                        si,
                        &formula_owned,
                        Some(&worker_cancel),
                        Some(deadline),
                    ),
                };
                let output = match evaluated {
                    Some(fv) => Some(format_eval_preview_result(
                        &formula_owned,
                        &fv,
                        at_cell,
                        wb_path_for_scrub.as_deref(),
                    )),
                    None if worker_cancel.load(Ordering::Relaxed) => None,
                    None => Some((
                        "公式试算超时".into(),
                        json!({"ok": false, "error": "公式试算超时，请简化公式或缩小引用范围"}),
                    )),
                };
                let _ = tx.send(output);
                wake.request_repaint();
            })
        {
            return (
                "公式试算失败".into(),
                json!({"ok": false, "error": format!("无法启动后台试算：{error}")}),
            )
                .into();
        }
        AiToolOutput::Calculating(AiToolCalculation::new(CalcKind::EvalPreview {
            rx,
            cancel,
            revision: self.ai_calc_revision(),
        }))
    }

    /// Combined monotonic epoch token incorporating workspace `wb_epoch`, in-place
    /// `doc.instance_epoch`, and per-document `doc.collab.collab_session_epoch`.
    pub(super) fn ai_revision_epoch(&self) -> u64 {
        #[inline]
        fn mix64(mut x: u64) -> u64 {
            x ^= x >> 30;
            x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
            x ^= x >> 27;
            x = x.wrapping_mul(0x94D0_49BB_1331_11EB);
            x ^ (x >> 31)
        }
        mix64(
            self.workspace.wb_epoch
                ^ mix64(self.doc.instance_epoch ^ mix64(self.doc.collab.collab_session_epoch)),
        )
    }

    pub(super) fn ai_calc_revision(&self) -> (u64, u64, u64) {
        (self.doc_uid, self.doc_gen, self.ai_revision_epoch())
    }

    pub(super) fn capture_calc_live_token(&self) -> CalcLiveToken {
        CalcLiveToken {
            revision: self.ai_calc_revision(),
            session_epochs: (self.doc.instance_epoch, self.doc.collab.collab_session_epoch),
            wb_epoch: self.workspace.wb_epoch,
            recalc_epoch_bumps: self.doc.calc.recalc_epoch_bumps,
            silent_recalc_bumps: self.doc.calc.silent_recalc_gen_bumps,
            recorded_steps: self.undo.recorded_steps(),
            coord_epoch: self.wb.coord_epoch(),
            sheet_count: self.wb.sheets.len(),
        }
    }

    /// `Some(epoch_delta)` iff the same workbook instance and collaboration session is still
    /// active. Adopting a full recalculation (first calculation after opening, F9) advances
    /// `wb_epoch` too; only those advances are allowed.
    fn calc_token_epoch_delta(&self, before: &CalcLiveToken) -> Option<u64> {
        let epoch_delta = self.workspace.wb_epoch.wrapping_sub(before.wb_epoch);
        let recalc_delta = self
            .doc
            .calc
            .recalc_epoch_bumps
            .wrapping_sub(before.recalc_epoch_bumps);
        (self.doc_uid == before.revision.0
            && (self.doc.instance_epoch, self.doc.collab.collab_session_epoch)
                == before.session_epochs
            && epoch_delta == recalc_delta)
            .then_some(epoch_delta)
    }

    /// Returns `Ok(settled_calc)` iff no non-recalc edit (including remote collab edits),
    /// structural change, restore, tab switch, or collaboration boundary transition occurred
    /// since `before`. `settled_calc` is `true` iff pure silent recalc completed in the interim.
    pub(super) fn verify_calc_live_token(&self, before: CalcLiveToken) -> Result<bool, String> {
        let Some(epoch_delta) = self.calc_token_epoch_delta(&before) else {
            return Err("计算核对期间工作簿已切换、恢复或协作会话已变更，请重新核对。".into());
        };
        if self.undo.recorded_steps() != before.recorded_steps
            || self.wb.coord_epoch() != before.coord_epoch
            || self.wb.sheets.len() != before.sheet_count
        {
            return Err("计算核对期间工作簿内容已发生变更，请重新核对。".into());
        }
        let gen_delta = self.doc_gen.wrapping_sub(before.revision.1);
        let recalc_delta = self
            .doc
            .calc
            .silent_recalc_gen_bumps
            .wrapping_sub(before.silent_recalc_bumps);
        if gen_delta != recalc_delta {
            return Err("计算核对期间工作簿发生非重算编辑，请重新核对。".into());
        }
        Ok(gen_delta > 0 || epoch_delta > 0)
    }

    pub(super) fn ai_values_calculated(&self) -> bool {
        !self.wb.calc_pending && !self.tasks.recalc_pending()
    }

    pub(super) fn ai_calculated_workbook(&self) -> Option<&Workbook> {
        if self.ai_values_calculated() {
            return Some(&self.wb);
        }
        let base = self.ai.calc_base.as_ref()?;
        (self.wb.calc_manual && base.revision == self.ai_calc_revision() && base.replay.is_empty())
            .then_some(base.wb.as_ref())
    }

    /// Whether cells written after `ai_calc_base` was calculated can be recalculated alone.
    fn ai_incremental_safe(&self) -> bool {
        self.doc.calc.deps_built
            && self.doc.calc.pending_dep_updates.is_empty()
            && !self.doc.calc.deps.requires_full_recalc()
            && workbook_supports_incremental_ai_calc(&self.wb)
    }

    /// Post-write readback variant: strictly fails on doc switch, in-place restore,
    /// collaboration boundary change, or `in_snapshot`/`awaiting_open`, while allowing
    /// same-session sheet reordering so `WrittenCells::result` can follow by `sheet.identity`.
    pub(super) fn with_calculated_ai_view_for_write_readback(
        &mut self,
        ctx: &egui::Context,
        read: ToolRead,
    ) -> AiToolOutput {
        let mut out = self.with_calculated_ai_view(ctx, read);
        if let AiToolOutput::Calculating(job) = &mut out {
            job.allow_same_session_edits();
        }
        out
    }

    pub(super) fn with_calculated_ai_view(
        &mut self,
        ctx: &egui::Context,
        read: ToolRead,
    ) -> AiToolOutput {
        let sheet_idx = self.sheet_idx;
        if let Some(wb) = self.ai_calculated_workbook() {
            return read(WorkbookToolView { wb, sheet_idx }).into();
        }
        if !self.wb.calc_manual {
            // Reuse the regular background recalculation instead of cancelling it and
            // calculating the whole workbook again; its result also clears the pending state.
            let token = self.capture_calc_live_token();
            if !self.tasks.recalc_pending() {
                self.request_silent_bg_recalc();
            }
            ctx.request_repaint();
            return AiToolOutput::Calculating(AiToolCalculation::new(CalcKind::Live {
                read: Some(read),
                token,
                allow_same_session_edits: false,
            }));
        }
        let revision = self.ai_calc_revision();
        let base = self.ai.calc_base.take().filter(|b| b.revision == revision);
        let _ = self.flush_pending_dep_updates();
        let incremental = base
            .and_then(|base| {
                let live_safe = self.ai_incremental_safe();
                let base_safe = base.deps.is_some() && workbook_supports_incremental_ai_calc(&self.wb);
                if !live_safe && !base_safe {
                    return None;
                }
                let mut copy = Arc::unwrap_or_clone(base.wb);
                copy.styles = self.wb.styles.clone();
                for &(si, r, c) in &base.replay {
                    let live = self.wb.sheet(si);
                    let target = copy.sheet_mut(si);
                    match live.get(r, c) {
                        Some(cell) => target.set(r, c, cell.into_owned()),
                        None => {
                            let _ = target.remove(r, c);
                        }
                    }
                    target.set_style(r, c, live.style_of(r, c));
                }
                let deps_source = if live_safe {
                    (self.doc.calc.deps.clone(), false)
                } else {
                    (base.deps?, true)
                };
                Some((copy, deps_source, base.replay))
            });
        let cancel = Arc::new(AtomicBool::new(false));
        let progress = Arc::new((AtomicUsize::new(0), AtomicUsize::new(0)));
        let (worker_cancel, worker_progress) = (cancel.clone(), progress.clone());
        let full = incremental.is_none().then(|| {
            // Here the consumer is a whole private recalculation, not a
            // single preview. Avoid a synchronous scan of every formula.
            let mut snap = sheetcore::sync::calc_snapshot_workbook(&self.wb);
            snap.pivots = self.wb.pivots.clone();
            snap.external_pivots = self.wb.external_pivots.clone();
            snap
        });
        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        crate::bg_gate::spawn_named("cellan-ai-agent-sheet-results", move || {
            let calculated = match (incremental, full) {
                (Some((mut copy, (mut deps, needs_seed_sync), seeds)), _) => {
                    if needs_seed_sync {
                        for &key in &seeds {
                            if deps.cell_needs_update(&copy, key) {
                                Arc::make_mut(&mut deps).update_cell(&copy, key);
                            }
                        }
                    }
                    if deps.requires_full_recalc() {
                        let (done, total) = (&worker_progress.0, &worker_progress.1);
                        let ok = formula::recalc_all_force_impl(
                            &mut copy,
                            Some(&worker_cancel),
                            Some((done, total)),
                        );
                        let rebuilt = ok
                            .then(|| {
                                workbook_supports_incremental_ai_calc(&copy)
                                    .then(|| Arc::new(formula::deps::Deps::build(&copy)))
                            })
                            .flatten();
                        ok.then_some((copy, rebuilt))
                    } else {
                        // The copy mirrors manual mode; calculate only the written cells' closure.
                        copy.calc_manual = false;
                        let ok =
                            formula::recalc_dirty_cancelable(&mut copy, &deps, &seeds, &worker_cancel);
                        copy.calc_manual = true;
                        let kept_deps =
                            workbook_supports_incremental_ai_calc(&copy).then_some(deps);
                        ok.then_some((copy, kept_deps))
                    }
                }
                (None, Some(mut copy)) => {
                    let (done, total) = (&worker_progress.0, &worker_progress.1);
                    let ok = formula::recalc_all_force_impl(
                        &mut copy,
                        Some(&worker_cancel),
                        Some((done, total)),
                    );
                    let built_deps = ok
                        .then(|| {
                            workbook_supports_incremental_ai_calc(&copy)
                                .then(|| Arc::new(formula::deps::Deps::build(&copy)))
                        })
                        .flatten();
                    ok.then_some((copy, built_deps))
                }
                (None, None) => None,
            };
            if let Some((copy, deps)) =
                calculated.filter(|_| !worker_cancel.load(Ordering::Relaxed))
            {
                let result = read(WorkbookToolView { wb: &copy, sheet_idx });
                let _ = tx.send((result, Arc::new(copy), deps, read));
            }
            wake.request_repaint();
        });
        AiToolOutput::Calculating(AiToolCalculation::new(
            CalcKind::Snapshot { rx, cancel, progress, revision },
        ))
    }

    /// Cells written by the assistant keep a manual-mode calculated copy reusable.
    pub(super) fn note_ai_written_cells(&mut self, before: (u64, u64, u64), sheet_id: u64, keys: &[(u32, u32)]) {
        self.note_ai_written_batch(before, &[(sheet_id, keys)]);
    }

    pub(super) fn note_ai_written_batch(
        &mut self,
        before: (u64, u64, u64),
        batches: &[(u64, &[(u32, u32)])],
    ) {
        let after = self.ai_calc_revision();
        match self.ai.calc_base.as_mut() {
            Some(base) if base.revision == before && self.wb.calc_manual => {
                for &(sheet_id, keys) in batches {
                    if let Some(sheet) = base.wb.sheets.iter().position(|s| s.identity == sheet_id) {
                        base.replay.extend(keys.iter().map(|&(r, c)| (sheet, r, c)));
                    } else {
                        self.ai.calc_base = None;
                        return;
                    }
                }
                base.revision = after;
            }
            _ => self.ai.calc_base = None,
        }
    }

    pub(super) fn poll_ai_calculation(
        &mut self,
        job: &mut AiToolCalculation,
        ctx: &egui::Context,
    ) -> CalcPoll {
        match &mut job.kind {
            CalcKind::Verification { rx, revision } => {
                if *revision != self.ai_calc_revision() {
                    return CalcPoll::Failed("业务核对期间工作簿已变化，请重新核对".into());
                }
                match rx.try_recv() {
                    Ok((_snapshot, output, range_hash)) => {
                        job.precomputed = range_hash.map(|(rect, hash)| PrecomputedRead::Range(rect, hash));
                        match output {
                            Ok(result) => {
                                let label = if result["matched"] != true {
                                    "业务核对发现差异"
                                } else if result["compared"] == true {
                                    "业务核对通过"
                                } else {
                                    "已统计，未与来源对照"
                                };
                                CalcPoll::Ready(format!("{label}（{} 行）",result["actual"]["nonempty_rows"]),result)
                            }
                            Err(error) => CalcPoll::Ready(format!("核对失败：{error}"),
                                json!({"ok":false,"error":error,"error_code":"invalid_arguments"})),
                        }
                    }
                    Err(mpsc::TryRecvError::Empty) => CalcPoll::Pending(None),
                    Err(mpsc::TryRecvError::Disconnected) => CalcPoll::Failed("核对任务中断".into()),
                }
            }
            CalcKind::ProfileWaiting { args, calculation } => {
                match self.poll_ai_calculation(calculation, ctx) {
                    CalcPoll::Ready(_,_) => match self.start_ai_profile(ctx,args.clone()) {
                        AiToolOutput::Calculating(next) => { *job=next; CalcPoll::Pending(None) }
                        AiToolOutput::Ready(label,result) => CalcPoll::Ready(label,result),
                        AiToolOutput::Reordering { .. } => unreachable!(),
                    },
                    state => state,
                }
            }
            CalcKind::Profile { rx, revision, .. } => {
                if *revision != self.ai_calc_revision() {
                    return CalcPoll::Failed("列统计期间工作簿已变化，请重新读取".into());
                }
                match rx.try_recv() {
                    Ok((Ok(result), range_hash)) => {
                        job.precomputed = range_hash.map(|(rect, hash)| PrecomputedRead::Range(rect, hash));
                        CalcPoll::Ready("列画像与统计".into(),result)
                    }
                    Ok((Err(error), _)) => CalcPoll::Ready("列统计失败".into(),json!({"ok":false,"error":error})),
                    Err(mpsc::TryRecvError::Empty) => CalcPoll::Pending(None),
                    Err(mpsc::TryRecvError::Disconnected) => CalcPoll::Failed("列统计任务中断".into()),
                }
            }
            CalcKind::SearchWaiting { args, calculation } => {
                match self.poll_ai_calculation(calculation, ctx) {
                    CalcPoll::Ready(_, _) => match self.start_ai_search_cells(ctx, &args.clone()) {
                        AiToolOutput::Calculating(next) => {
                            *job = next;
                            CalcPoll::Pending(None)
                        }
                        AiToolOutput::Ready(label, result) => CalcPoll::Ready(label, result),
                        AiToolOutput::Reordering { .. } => unreachable!(),
                    },
                    state => state,
                }
            }
            CalcKind::Search { rx, revision, .. } => {
                if *revision != self.ai_calc_revision() {
                    return CalcPoll::Failed("搜索期间工作簿已变化，请重新读取".into());
                }
                match rx.try_recv() {
                    Ok(Some((label, result, state))) => {
                        job.precomputed = Some(PrecomputedRead::Search(state));
                        CalcPoll::Ready(label, result)
                    }
                    Ok(None) | Err(mpsc::TryRecvError::Disconnected) => {
                        CalcPoll::Failed("搜索任务中断或已取消".into())
                    }
                    Err(mpsc::TryRecvError::Empty) => CalcPoll::Pending(None),
                }
            }
            CalcKind::EvalPreviewWaiting { args, calculation } => {
                match self.poll_ai_calculation(calculation, ctx) {
                    CalcPoll::Ready(_, _) => match self.start_ai_eval_preview(ctx, &args.clone()) {
                        AiToolOutput::Calculating(next) => {
                            *job = next;
                            CalcPoll::Pending(None)
                        }
                        AiToolOutput::Ready(label, result) => CalcPoll::Ready(label, result),
                        AiToolOutput::Reordering { .. } => unreachable!(),
                    },
                    state => state,
                }
            }
            CalcKind::EvalPreview { rx, revision, .. } => {
                if *revision != self.ai_calc_revision() {
                    return CalcPoll::Failed("公式试算期间工作簿已变化，请重新读取".into());
                }
                match rx.try_recv() {
                    Ok(Some((label, result))) => CalcPoll::Ready(label, result),
                    Ok(None) | Err(mpsc::TryRecvError::Disconnected) => {
                        CalcPoll::Failed("公式试算任务中断或已取消".into())
                    }
                    Err(mpsc::TryRecvError::Empty) => CalcPoll::Pending(None),
                }
            }
            CalcKind::Live {
                read,
                token,
                allow_same_session_edits,
            } => {
                if let Err(err) = self.check_ai_workbook_ready() {
                    return CalcPoll::Failed(err.into());
                }
                if self.wb.calc_manual {
                    return CalcPoll::Failed("计算模式在核对期间已切换为手动".into());
                }
                let check_live = |app: &Self| -> Result<(), String> {
                    if *allow_same_session_edits {
                        if app.calc_token_epoch_delta(token).is_none() {
                            return Err("核对表格期间工作簿已切换、恢复或协作会话已变更".into());
                        }
                        Ok(())
                    } else {
                        app.verify_calc_live_token(*token).map(|_| ())
                    }
                };
                if let Err(err) = check_live(self) {
                    return CalcPoll::Failed(err);
                }
                if !self.ai_values_calculated() {
                    if !self.tasks.recalc_pending() {
                        self.request_silent_bg_recalc();
                    }
                    // Idempotent with the frame loop; also drives the job in headless tests.
                    self.poll_silent_recalc();
                    self.start_silent_recalc(ctx);
                    if let Err(err) = check_live(self) {
                        return CalcPoll::Failed(err);
                    }
                    if !self.ai_values_calculated() {
                        return CalcPoll::Pending(self.silent_recalc_progress());
                    }
                }
                if let Err(err) = check_live(self) {
                    return CalcPoll::Failed(err);
                }
                let Some(read) = read.take() else {
                    return CalcPoll::Failed("公式复核任务已结束".into());
                };
                let (label, result) = read(WorkbookToolView { wb: &self.wb, sheet_idx: self.sheet_idx });
                CalcPoll::Ready(label, result)
            }
            CalcKind::Snapshot { rx, progress, revision, .. } => {
                if let Err(err) = self.check_ai_workbook_ready() {
                    return CalcPoll::Failed(err.into());
                }
                match rx.try_recv() {
                Ok(((label, result), wb, deps, read)) => {
                    let current = self.ai_calc_revision();
                    if revision.0 != current.0 || revision.2 != current.2 {
                        return CalcPoll::Failed("核对表格期间工作簿已切换或重新载入".into());
                    }
                    if revision.1 != current.1 || !self.wb.calc_manual {
                        // Re-run only the observation against current data, even for write tools.
                        return match self.with_calculated_ai_view(ctx, read) {
                            AiToolOutput::Ready(label, result) => CalcPoll::Ready(label, result),
                            AiToolOutput::Calculating(next) => {
                                *job = next;
                                CalcPoll::Pending(None)
                            }
                            AiToolOutput::Reordering { .. } => {
                                CalcPoll::Failed("核对结果时不能触发新的重排任务".into())
                            }
                        };
                    }
                    self.ai.calc_base = Some(AiCalcBase {
                        revision: *revision,
                        wb,
                        deps,
                        replay: Vec::new(),
                    });
                    CalcPoll::Ready(label, result)
                }
                Err(mpsc::TryRecvError::Empty) => {
                    let total = progress.1.load(Ordering::Relaxed);
                    CalcPoll::Pending((total > 0).then(|| (progress.0.load(Ordering::Relaxed), total)))
                }
                Err(mpsc::TryRecvError::Disconnected) => CalcPoll::Failed("公式复核任务意外退出".into()),
            }
            }
        }
    }
}

pub(super) const FILL_FORMULA_ASYNC_THRESHOLD: u64 = 2_000;

pub(super) struct FillFormulaSpec {
    pub si: usize,
    pub sheet_id: u64,
    pub sh_name: String,
    pub rect: (u32, u32, u32, u32),
    pub body: String,
    pub fmt: Option<String>,
}

pub(super) struct PreparedFillFormulaRange {
    pub si: usize,
    pub sheet_id: u64,
    pub sh_name: String,
    pub rect: (u32, u32, u32, u32),
    pub fmt: Option<String>,
    pub writes: Vec<sheetcore::tx::CellWrite>,
    pub keys: Vec<(u32, u32)>,
    pub style_sids: Option<(Vec<u16>, Vec<u16>)>,
}

pub(super) fn build_fill_formula_writes(
    spec: &FillFormulaSpec,
    sheet_snap: Option<&sheetcore::model::Sheet>,
    cancel: Option<&AtomicBool>,
) -> Option<PreparedFillFormulaRange> {
    let (r1, c1, r2, c2) = spec.rect;
    let count = ((r2 - r1 + 1) as usize).saturating_mul((c2 - c1 + 1) as usize);
    let mut fill_formulas = sheetcore::refs::FillFormulas::default();
    let mut writes = Vec::with_capacity(count);
    let mut keys = Vec::with_capacity(count);
    let mut cell_sids = sheet_snap.map(|_| Vec::with_capacity(count));
    let mut unique_sids = Vec::new();
    let mut seen_sids = std::collections::HashSet::new();
    let mut idx = 0usize;
    for r in r1..=r2 {
        for c in c1..=c2 {
            if (idx & 511) == 0 && cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                return None;
            }
            idx += 1;
            keys.push((r, c));
            let dr = r as i64 - r1 as i64;
            let dc = c as i64 - c1 as i64;
            let translated = if dr == 0 && dc == 0 {
                spec.body.clone()
            } else {
                fill_formulas.translate(&spec.body, dr, dc)
            };
            if let (Some(snap), Some(sids)) = (sheet_snap, cell_sids.as_mut()) {
                let sid = snap.style_of(r, c);
                sids.push(sid);
                if seen_sids.insert(sid) {
                    unique_sids.push(sid);
                }
            }
            writes.push(sheetcore::tx::CellWrite {
                row: r,
                col: c,
                cell: Some(sheetcore::Cell {
                    value: Value::Empty,
                    formula: Some(translated.into()),
                }),
                style: None,
            });
        }
    }
    Some(PreparedFillFormulaRange {
        si: spec.si,
        sheet_id: spec.sheet_id,
        sh_name: spec.sh_name.clone(),
        rect: spec.rect,
        fmt: spec.fmt.clone(),
        writes,
        keys,
        style_sids: cell_sids.map(|sids| (sids, unique_sids)),
    })
}

pub(super) const STYLE_RANGE_ASYNC_THRESHOLD: u64 = 2_000;

pub(super) struct StyleRangeSpec {
    pub si: usize,
    pub sheet_id: u64,
    pub rect: (u32, u32, u32, u32),
    pub visible_rects: Vec<(u32, u32, u32, u32)>,
    pub style: super::style::AiStyleSpec,
}

pub(super) enum PreparedStylePayload {
    OfflineSheet {
        sheet: sheetcore::Sheet,
        styles: sheetcore::style::StyleTable,
        changed: bool,
    },
    LanBatch {
        cells: Vec<(u32, u32, u16, u8)>,
        unique_keys: Vec<(u16, u8)>,
    },
}

pub(super) struct PreparedStyleRange {
    pub sheet_id: u64,
    pub rect: (u32, u32, u32, u32),
    pub visible_rects: Vec<(u32, u32, u32, u32)>,
    pub style: super::style::AiStyleSpec,
    pub payload: PreparedStylePayload,
}

pub(super) fn build_style_range_prep_offline(
    spec: StyleRangeSpec,
    mut sheet: sheetcore::Sheet,
    mut styles: sheetcore::style::StyleTable,
    cancel: Option<&AtomicBool>,
) -> Option<PreparedStyleRange> {
    let mut changed = false;
    if !spec.style.is_edge_dependent() {
        let mut cache = sheetcore::model::StyleRemapCache::new(&styles);
        for &(r1, c1, r2, c2) in &spec.visible_rects {
            let mut row = r1;
            while row <= r2 {
                if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                    return None;
                }
                let strip_end = row.saturating_add(255).min(r2);
                changed |= sheet.remap_style_rect(row, c1, strip_end, c2, |old_id| {
                    cache.map(&mut styles, old_id, &mut |st| spec.style.apply_uniform(st))
                });
                let Some(next) = strip_end.checked_add(1) else {
                    break;
                };
                row = next;
            }
        }
    } else {
        let mut caches: [Option<sheetcore::model::StyleRemapCache>; 16] =
            std::array::from_fn(|_| None);
        for &vis in &spec.visible_rects {
            for ((sr1, sc1, sr2, sc2), edges) in
                crate::cell_edit_ops::decompose_rect_edge_bands(spec.rect, vis)
            {
                let mask_idx = (edges[0] as usize)
                    | ((edges[1] as usize) << 1)
                    | ((edges[2] as usize) << 2)
                    | ((edges[3] as usize) << 3);
                let cache = caches[mask_idx]
                    .get_or_insert_with(|| sheetcore::model::StyleRemapCache::new(&styles));
                let mut row = sr1;
                while row <= sr2 {
                    if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                        return None;
                    }
                    let strip_end = row.saturating_add(255).min(sr2);
                    changed |= sheet.remap_style_rect(row, sc1, strip_end, sc2, |old_id| {
                        cache.map(&mut styles, old_id, &mut |st| {
                            spec.style.apply_with_edges(st, edges)
                        })
                    });
                    let Some(next) = strip_end.checked_add(1) else {
                        break;
                    };
                    row = next;
                }
            }
        }
    }
    Some(PreparedStyleRange {
        sheet_id: spec.sheet_id,
        rect: spec.rect,
        visible_rects: spec.visible_rects,
        style: spec.style,
        payload: PreparedStylePayload::OfflineSheet {
            sheet,
            styles,
            changed,
        },
    })
}

pub(super) fn build_style_range_prep_lan(
    spec: StyleRangeSpec,
    sheet_snap: sheetcore::Sheet,
    cancel: Option<&AtomicBool>,
) -> Option<PreparedStyleRange> {
    let total: usize = spec
        .visible_rects
        .iter()
        .map(|&(r1, c1, r2, c2)| ((r2 - r1 + 1) as usize).saturating_mul((c2 - c1 + 1) as usize))
        .sum();
    let (or1, oc1, or2, oc2) = spec.rect;
    let edge_dep = spec.style.is_edge_dependent();
    let mut cells = Vec::with_capacity(total);
    let mut unique_keys = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut idx = 0usize;
    for &(r1, c1, r2, c2) in &spec.visible_rects {
        for r in r1..=r2 {
            for c in c1..=c2 {
                if (idx & 511) == 0 && cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                    return None;
                }
                idx += 1;
                let old_sid = sheet_snap.style_of(r, c);
                let mask = if edge_dep {
                    (u8::from(c == oc1))
                        | (u8::from(c == oc2) << 1)
                        | (u8::from(r == or1) << 2)
                        | (u8::from(r == or2) << 3)
                } else {
                    0
                };
                if seen.insert((old_sid, mask)) {
                    unique_keys.push((old_sid, mask));
                }
                cells.push((r, c, old_sid, mask));
            }
        }
    }
    Some(PreparedStyleRange {
        sheet_id: spec.sheet_id,
        rect: spec.rect,
        visible_rects: spec.visible_rects,
        style: spec.style,
        payload: PreparedStylePayload::LanBatch { cells, unique_keys },
    })
}

pub(super) struct WrittenCells {
    pub sheet_id: u64,
    pub label: String,
    pub metadata: JsonValue,
    pub sample_limit: usize,
    pub keys: Vec<(u32, u32)>,
}

impl WrittenCells {
    pub(super) fn result(&self, wb: &Workbook) -> (String, JsonValue) {
        let Some(sheet) = wb.sheets.iter().find(|s| s.identity == self.sheet_id) else {
            return ("写入结果核对失败".into(), json!({"ok": false, "error": "写入的工作表已被删除"}));
        };
        let mut samples = Vec::new();
        let mut errors = Vec::new();
        let mut error_count = 0;
        for &(r, c) in &self.keys {
            let value = sheet.value(r, c);
            if matches!(value, Value::Error(_)) {
                error_count += 1;
                if errors.len() < 32 {
                    errors.push(format!("{}={}", cell_name(r, c), value.display()));
                }
            }
            if samples.len() < self.sample_limit {
                let shown =
                    sheetcore::style::format_cell_display(sheet, &wb.styles, wb.date_system, r, c);
                samples.push(json!({"cell": cell_name(r, c), "value": shown}));
            }
        }
        let mut metadata = self.metadata.clone();
        metadata["samples"] = json!(samples);
        metadata["errors"] = json!(errors);
        metadata["error_count"] = json!(error_count);
        (self.label.clone(), metadata)
    }
}

pub(super) struct WorkbookToolView<'a> {
    pub wb: &'a Workbook,
    pub sheet_idx: usize,
}

pub(crate) struct SheetBandSearchCache {
    pub identity: u64,
    pub snapshot: sheetcore::model::Sheet,
    pub scanned_bands: u32,
    pub bands: SearchBandMap,
}

pub(super) struct SearchCacheState {
    pub(super) date_system: sheetcore::model::DateSystem,
    pub(super) styles: sheetcore::style::StyleTable,
    pub entries: Vec<SheetBandSearchCache>,
    pub stopped_early: bool,
    pub cached_hash: u64,
}

pub(super) enum SearchVerifyOutcome {
    Computed { hash: u64 },
    TimedOut,
}

/// Canonical hash for read results; sorts `hits` so sparse-store page layout
/// shifts never cause false drift when search matches are unchanged.
pub(super) fn read_json_hash(result: &JsonValue) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    if let Some(hits) = result["hits"].as_array() {
        let mut sorted: Vec<_> = hits.iter().collect();
        sorted.sort_unstable_by_key(|hit| (hit["sheet"].as_str(), hit["cell"].as_str()));
        sorted.hash(&mut hash);
        result["has_more"].hash(&mut hash);
    } else {
        result.hash(&mut hash);
    }
    hash.finish()
}

#[derive(Clone, Debug)]
pub(crate) struct PreparedSearchQuery {
    pub q_low: String,
    pub q_raw: String,
    pub q_ascii: bool,
    pub q_caseless_cjk: bool,
    pub can_match_num: bool,
    pub can_match_true: bool,
    pub can_match_false: bool,
    pub match_case: bool,
    pub whole_cell: bool,
    pub skip_hidden: bool,
    pub offset: usize,
}

impl PreparedSearchQuery {
    pub(super) fn new(query: &str) -> Self {
        Self::with_options(query, false, false, false, 0)
    }

    pub(super) fn with_options(
        query: &str,
        match_case: bool,
        whole_cell: bool,
        skip_hidden: bool,
        offset: usize,
    ) -> Self {
        let q_raw = query.to_owned();
        let q_low = query.to_lowercase();
        let q_ascii = q_low.is_ascii();
        let q_caseless_cjk = !q_low.is_empty()
            && q_low
                .chars()
                .all(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c));
        let can_match_num = q_ascii
            && q_low
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'.' | b'-' | b'+' | b'e'));
        let can_match_true = "true".contains(&q_low);
        let can_match_false = "false".contains(&q_low);
        Self {
            q_low,
            q_raw,
            q_ascii,
            q_caseless_cjk,
            can_match_num,
            can_match_true,
            can_match_false,
            match_case,
            whole_cell,
            skip_hidden,
            offset,
        }
    }

    pub(super) fn from_args(query: &str, args: &JsonValue) -> Self {
        let match_case = args
            .get("match_case")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        let whole_cell = args
            .get("whole_cell")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        let skip_hidden = args
            .get("skip_hidden")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        let offset = args
            .get("offset")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0)
            .min(usize::MAX as u64) as usize;
        Self::with_options(query, match_case, whole_cell, skip_hidden, offset)
    }

    #[inline]
    pub(super) fn matches_str(&self, s: &str) -> bool {
        if self.whole_cell {
            if self.match_case {
                return s == self.q_raw;
            }
            if s.is_ascii() {
                return self.q_ascii
                    && s.len() == self.q_low.len()
                    && s.eq_ignore_ascii_case(&self.q_low);
            }
            if self.q_caseless_cjk {
                return s == self.q_low;
            }
            return s.to_lowercase() == self.q_low;
        }
        if self.match_case {
            return s.contains(&self.q_raw);
        }
        if s.is_ascii() {
            if !self.q_ascii || s.len() < self.q_low.len() {
                return false;
            }
            let needle = self.q_low.as_bytes();
            if needle.is_empty() {
                return true;
            }
            return s
                .as_bytes()
                .windows(needle.len())
                .any(|w| w.eq_ignore_ascii_case(needle));
        }
        if self.q_caseless_cjk {
            return s.contains(&self.q_low);
        }
        s.to_lowercase().contains(&self.q_low)
    }

    /// 栈缓冲区零堆分配格式化数字并与 `sheetcore::model::format_number` 保持字节级一致。
    #[inline]
    fn matches_number(&self, n: f64) -> bool {
        if n.is_nan() || n.is_infinite() {
            return self.matches_str("#NUM!");
        }
        if !self.can_match_num {
            return false;
        }
        sheetcore::model::with_formatted_number(n, |s| self.matches_str(s))
    }

    #[inline]
    fn matches_value(&self, value: &Value) -> bool {
        match value {
            Value::Empty => false,
            Value::Number(n) => self.matches_number(*n),
            Value::Bool(b) => {
                if !self.match_case && !self.whole_cell {
                    if *b {
                        self.can_match_true
                    } else {
                        self.can_match_false
                    }
                } else {
                    self.matches_str(if *b { "TRUE" } else { "FALSE" })
                }
            }
            Value::Text(s) => self.matches_str(s),
            Value::Error(e) => self.matches_str(e.text()),
        }
    }

    #[inline]
    fn matches_formula(&self, f: &str) -> bool {
        let body = f.trim_start_matches('=');
        if body.is_empty() {
            return false;
        }
        if self.whole_cell {
            if self.matches_str(body) {
                return true;
            }
            if self.q_raw.starts_with('=') {
                let with_eq = format!("={body}");
                return self.matches_str(&with_eq);
            }
            false
        } else if self.q_raw.starts_with('=') {
            let with_eq = format!("={body}");
            self.matches_str(&with_eq)
        } else {
            self.matches_str(body)
        }
    }

    /// Displayed value and formula when the cell matches. A formula hidden by sheet protection
    /// is neither searched nor returned; otherwise a query could confirm its text.
    #[inline]
    fn hit(
        &self,
        styles: &sheetcore::style::StyleTable,
        date_system: sheetcore::model::DateSystem,
        sh: &sheetcore::model::Sheet,
        r: u32,
        c: u32,
        cell: &sheetcore::model::Cell,
    ) -> Option<(String, Option<String>)> {
        let formula = cell
            .formula
            .as_deref()
            .filter(|_| !crate::ai_quick_actions::formula_hidden(styles, sh, r, c));
        let matched = self.matches_value(&cell.value)
            || formula.is_some_and(|f| self.matches_formula(f));
        let style = sh.style_of(r, c);
        if !matched {
            let fmt = styles.get(style).format.trim();
            if fmt.is_empty() || sheetcore::style::is_general_format_code(fmt) {
                // Preserve the no-allocation miss path for ordinary text and
                // short integer General. A rounded or exponent-form General
                // number can differ from its original numeric representation.
                match &cell.value {
                    Value::Number(n) if n.fract() != 0.0 || n.abs() >= 1e10 => {}
                    _ => return None,
                }
            }
        }
        let shown =
            sheetcore::style::format_cell_value_display(&cell.value, style, styles, date_system);
        (matched || self.matches_str(&shown))
            .then(|| (shown, formula.map(|f| format!("={}", f.trim_start_matches('=')))))
    }
}

fn rgb_hex(rgb: [u8; 3]) -> String {
    format!("#{:02X}{:02X}{:02X}", rgb[0], rgb[1], rgb[2])
}

fn cell_value_type(value: &Value, has_formula: bool, is_date_fmt: bool) -> &'static str {
    if has_formula {
        match value {
            Value::Number(_) if is_date_fmt => "formula_date",
            Value::Number(_) => "formula_number",
            Value::Text(_) => "formula_text",
            Value::Bool(_) => "formula_bool",
            Value::Error(_) => "formula_error",
            Value::Empty => "formula_empty",
        }
    } else {
        match value {
            Value::Number(_) if is_date_fmt => "date",
            Value::Number(_) => "number",
            Value::Text(_) => "text",
            Value::Bool(_) => "bool",
            Value::Error(_) => "error",
            Value::Empty => "empty",
        }
    }
}

fn compact_cell_style_json(st: &sheetcore::style::CellStyle) -> Option<JsonValue> {
    let mut map = serde_json::Map::new();
    if !st.font.is_empty() {
        map.insert("font".into(), json!(st.font));
    }
    if st.size.is_finite() && st.size > 0.0 && (st.size - 11.0).abs() > 0.01 {
        map.insert("size".into(), json!(st.size));
    }
    if st.bold {
        map.insert("bold".into(), json!(true));
    }
    if st.italic {
        map.insert("italic".into(), json!(true));
    }
    if st.underline {
        map.insert("underline".into(), json!(true));
    }
    if st.double_underline {
        map.insert("double_underline".into(), json!(true));
    }
    if st.accounting_underline {
        map.insert("accounting_underline".into(), json!(true));
    }
    if st.strikethrough {
        map.insert("strikethrough".into(), json!(true));
    }
    match st.vert_align {
        1 => {
            map.insert("vert_align".into(), json!("superscript"));
        }
        2 => {
            map.insert("vert_align".into(), json!("subscript"));
        }
        _ => {}
    }
    if st.color != [0, 0, 0] {
        map.insert("color_hex".into(), json!(rgb_hex(st.color)));
    }
    if let Some(fill) = st.fill {
        map.insert("fill_hex".into(), json!(rgb_hex(fill)));
    }
    if let Some(fp) = st.fill_pattern
        && fp.kind != 0
    {
        map.insert(
            "fill_pattern".into(),
            json!({
                "kind": fp.ooxml_name(),
                "fg_hex": rgb_hex(fp.fg),
            }),
        );
    }
    match st.halign {
        1 => {
            map.insert("halign".into(), json!("left"));
        }
        2 => {
            map.insert("halign".into(), json!("center"));
        }
        3 => {
            map.insert("halign".into(), json!("right"));
        }
        4 => {
            map.insert("halign".into(), json!("center_across"));
        }
        5 => {
            map.insert("halign".into(), json!("distributed"));
        }
        _ => {}
    }
    match st.valign {
        1 => {
            map.insert("valign".into(), json!("top"));
        }
        2 => {
            map.insert("valign".into(), json!("middle"));
        }
        3 => {
            map.insert("valign".into(), json!("bottom"));
        }
        _ => {}
    }
    if st.wrap {
        map.insert("wrap".into(), json!(true));
    }
    if st.shrink_to_fit {
        map.insert("shrink_to_fit".into(), json!(true));
    }
    if st.indent > 0 {
        map.insert("indent".into(), json!(st.indent));
    }
    if st.rotation != 0 {
        map.insert("rotation".into(), json!(st.rotation));
    }
    if st.vertical_text {
        map.insert("vertical_text".into(), json!(true));
    }
    let mut borders = serde_json::Map::new();
    for (side, bd) in [
        ("left", st.border[0]),
        ("right", st.border[1]),
        ("top", st.border[2]),
        ("bottom", st.border[3]),
    ] {
        if !bd.is_none() {
            if bd.color == [0, 0, 0] {
                borders.insert(side.into(), json!(sheetcore::style::Border::ooxml_name(bd.style)));
            } else {
                borders.insert(
                    side.into(),
                    json!({
                        "style": sheetcore::style::Border::ooxml_name(bd.style),
                        "color_hex": rgb_hex(bd.color),
                    }),
                );
            }
        }
    }
    if !borders.is_empty() {
        map.insert("borders".into(), JsonValue::Object(borders));
    }
    if let Some(diag) = &st.diagonal
        && (diag.up || diag.down)
    {
        map.insert(
            "diagonal".into(),
            json!({
                "style": diag.style,
                "up": diag.up,
                "down": diag.down,
                "color_hex": rgb_hex(diag.color),
            }),
        );
    }
    if !st.locked {
        map.insert("locked".into(), json!(false));
    }
    if st.hidden {
        map.insert("hidden".into(), json!(true));
    }
    (!map.is_empty()).then_some(JsonValue::Object(map))
}

fn rich_runs_json(runs: &[sheetcore::richtext::RichRun]) -> JsonValue {
    let items: Vec<JsonValue> = runs
        .iter()
        .map(|run| {
            let mut obj = serde_json::Map::new();
            obj.insert("text".into(), json!(run.text));
            if run.bold {
                obj.insert("bold".into(), json!(true));
            }
            if run.italic {
                obj.insert("italic".into(), json!(true));
            }
            if run.underline {
                obj.insert("underline".into(), json!(true));
            }
            if run.strikethrough {
                obj.insert("strikethrough".into(), json!(true));
            }
            match run.vert_align {
                1 => {
                    obj.insert("vert_align".into(), json!("superscript"));
                }
                2 => {
                    obj.insert("vert_align".into(), json!("subscript"));
                }
                _ => {}
            }
            if let Some(color) = run.color {
                obj.insert("color_hex".into(), json!(rgb_hex(color)));
            }
            if let Some(sz) = run.size.filter(|v| v.is_finite() && *v > 0.0) {
                obj.insert("size".into(), json!(sz));
            }
            if let Some(font) = run.font.as_deref().filter(|s| !s.is_empty()) {
                obj.insert("font".into(), json!(font));
            }
            JsonValue::Object(obj)
        })
        .collect();
    JsonValue::Array(items)
}

fn add_inspect_window_meta(
    sh: &sheetcore::Sheet,
    (r1, c1, r2, c2): (u32, u32, u32, u32),
    payload: &mut JsonValue,
) {
    let merges: Vec<String> = sh
        .merges
        .overlapping_rect(r1, c1, r2, c2)
        .into_iter()
        .map(|(mr1, mc1, mr2, mc2)| range_label((mr1, mc1), (mr2, mc2)))
        .collect();
    let mut links: Vec<((u32, u32), &sheetcore::hyperlinks::Hyperlink)> = sh
        .hyperlinks
        .iter()
        .filter_map(|(&pos, link)| {
            let (lr1, lc1, lr2, lc2) = link.rect(pos);
            (!(lr2 < r1 || lr1 > r2 || lc2 < c1 || lc1 > c2)).then_some((pos, link))
        })
        .collect();
    links.sort_unstable_by_key(|&(pos, _)| pos);
    let hyperlinks: Vec<JsonValue> = links
        .into_iter()
        .take(160)
        .map(|((hr, hc), link)| {
            let mut obj = json!({
                "cell": cell_name(hr, hc),
                "target": link.target,
                "location": link.location,
                "tooltip": link.tooltip,
                "external": link.external,
            });
            if link.span != (0, 0) {
                let (lr1, lc1, lr2, lc2) = link.rect((hr, hc));
                obj["range"] = json!(range_label((lr1, lc1), (lr2, lc2)));
            }
            obj
        })
        .collect();
    let mut hidden_rows_indices = Vec::new();
    let mut hidden_rows_filter = 0usize;
    let mut hidden_rows_user = 0usize;
    for rr in r1..=r2 {
        let by_filter = sh.hidden_rows.contains(&rr);
        let by_user = sh.hidden_rows_user.contains(&rr);
        if by_filter {
            hidden_rows_filter += 1;
        }
        if by_user {
            hidden_rows_user += 1;
        }
        if by_filter || by_user {
            hidden_rows_indices.push(rr + 1);
        }
    }
    let mut hidden_cols_labels = Vec::new();
    for cc in c1..=c2 {
        if sh.hidden_cols.contains(&cc) {
            hidden_cols_labels.push(sheetcore::model::col_label(cc));
        }
    }
    payload["merges"] = json!(merges);
    payload["hyperlinks"] = json!(hyperlinks);
    payload["hidden_rows"] = json!({
        "count": hidden_rows_indices.len(),
        "filter_count": hidden_rows_filter,
        "user_count": hidden_rows_user,
        "sample_rows": hidden_rows_indices,
    });
    payload["hidden_cols"] = json!({
        "count": hidden_cols_labels.len(),
        "sample_cols": hidden_cols_labels,
    });
}

fn parse_eval_preview_at_cell(args: &JsonValue) -> Result<Option<(u32, u32)>, &'static str> {
    let Some(raw) = args.get("at_cell") else {
        return Ok(None);
    };
    if raw.is_null() {
        return Ok(None);
    }
    let Some(s) = raw.as_str() else {
        return Err("at_cell 需为单元格坐标字符串（例如 \"C5\"）");
    };
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    super::checked_address(trimmed)
        .map(Some)
        .ok_or("at_cell 单元格坐标无效")
}

fn fvalue_type_name(fv: &FValue) -> &'static str {
    match fv {
        FValue::Empty => "empty",
        FValue::Number(_) => "number",
        FValue::Text(_) => "text",
        FValue::Bool(_) => "bool",
        FValue::Error(_) => "error",
        FValue::Array(_) => "array",
        FValue::Lambda(_) => "lambda",
    }
}

fn format_eval_preview_result(
    formula_str: &str,
    fv: &FValue,
    at_cell: Option<(u32, u32)>,
    wb_path: Option<&std::path::Path>,
) -> (String, JsonValue) {
    let displayed = scrub_eval_preview_output(&fv.display(), wb_path);
    let mut payload = json!({
        "ok": !matches!(fv, FValue::Error(_)),
        "result": displayed,
        "value_type": fvalue_type_name(fv),
    });
    if let Some((r, c)) = at_cell {
        payload["at_cell"] = json!(cell_name(r, c));
    }
    if let FValue::Array(arr) = fv {
        const MAX_PREVIEW_DIM: usize = 10;
        let preview_rows = arr.rows.min(MAX_PREVIEW_DIM);
        let preview_cols = arr.cols.min(MAX_PREVIEW_DIM);
        let mut grid = Vec::with_capacity(preview_rows);
        for r in 0..preview_rows {
            let mut row_vals = Vec::with_capacity(preview_cols);
            for c in 0..preview_cols {
                row_vals.push(scrub_eval_preview_output(&arr.get(r, c).display(), wb_path));
            }
            grid.push(row_vals);
        }
        payload["array_shape"] = json!([arr.rows, arr.cols]);
        payload["array_preview"] = json!(grid);
        if arr.rows > MAX_PREVIEW_DIM || arr.cols > MAX_PREVIEW_DIM {
            payload["array_truncated"] = json!(true);
        }
    }
    (format!("试算 {formula_str} = {displayed}"), payload)
}

impl WorkbookToolView<'_> {
    pub(super) fn resolve_sheet_index(&self, name: Option<&str>) -> Option<usize> {
        match sheet_ref::given(name) {
            None => Some(self.sheet_idx),
            Some(n) => sheet_ref::find(self.wb.sheets.iter().map(|s| s.name.as_str()), n),
        }
    }

    pub(super) fn tool_inspect_sheet(&self, args: &JsonValue) -> (String, JsonValue) {
        let Some(si) = self.resolve_sheet_index(args.get("sheet").and_then(|v| v.as_str())) else {
            return (
                "读取工作表失败".into(),
                json!({"ok": false, "error": "未找到指定工作表"}),
            );
        };
        let sh = self.wb.sheet(si);
        let used_bounds = sh.used_bounds();
        let bounds = match args.get("range") {
            Some(range) => match range.as_str().and_then(super::checked_ai_range) {
                Some(rect) => rect,
                None => return ("读取工作表失败".into(), json!({"ok": false, "error": "range 格式无效"})),
            },
            None => used_bounds.unwrap_or((0, 0, 9, 7)),
        };
        let include_styles = args
            .get("include_styles")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        let include_rich = args
            .get("include_rich")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        let include_meta = args
            .get("include_meta")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        let (r1, c1, r2, c2) = (
            bounds.0,
            bounds.1,
            bounds.2.min(bounds.0 + 39),
            bounds.3.min(bounds.1 + 15),
        );
        let mut cells = Vec::new();
        let mut next_cell = None;
        let mut total_non_blank_in_window = 0usize;
        for rr in r1..=r2 {
            for cc in c1..=c2 {
                if let Some(cell) = sh.get(rr, cc) {
                    if !cell.is_blank() {
                        total_non_blank_in_window += 1;
                        if cells.len() == 160 {
                            if next_cell.is_none() {
                                next_cell = Some(cell_name(rr, cc));
                            }
                            continue;
                        }
                        let st = self.wb.styles.get(sh.style_of(rr, cc));
                        let disp = sheetcore::style::format_value_in(
                            self.wb.date_system,
                            &cell.value,
                            &st.format,
                        );
                        let visible_formula = cell
                            .formula
                            .as_deref()
                            .filter(|_| !self.wb.is_formula_hidden(si, rr, cc));
                        let is_date_fmt = sheetcore::style::is_date_format(&st.format);
                        let mut item = json!({
                            "cell": cell_name(rr, cc),
                            "value": disp,
                            "value_type": cell_value_type(
                                &cell.value,
                                visible_formula.is_some(),
                                is_date_fmt,
                            ),
                        });
                        if let Some(f) = visible_formula {
                            item["formula"] = json!(format!("={}", f.trim_start_matches('=')));
                        }
                        if !st.format.is_empty() {
                            item["format"] = json!(st.format);
                        }
                        if include_styles
                            && let Some(style_json) = compact_cell_style_json(st)
                        {
                            item["style"] = style_json;
                        }
                        if include_rich
                            && let Some(runs) = sh.rich.get(&(rr, cc))
                            && !runs.is_empty()
                        {
                            item["rich_runs"] = rich_runs_json(runs);
                        }
                        cells.push(item);
                    }
                }
            }
        }
        let span = range_label((r1, c1), (r2, c2));
        // Later writes are checked against the cells read. The sheet's extent is part of that
        // only when the whole sheet was asked for, so it is reported only then.
        let used_bounds_label = used_bounds
            .filter(|_| args.get("range").is_none())
            .map(|(ur1, uc1, ur2, uc2)| range_label((ur1, uc1), (ur2, uc2)));
        let mut payload = json!({
            "ok": true,
            "sheet": sh.name,
            "range": span,
            "used_bounds": used_bounds_label,
            "truncated": next_cell.is_some() || r2 < bounds.2 || c2 < bounds.3,
            "total_non_blank_in_window": total_non_blank_in_window,
            "next_cell": next_cell.or_else(|| {
                if c2 < bounds.3 { Some(cell_name(r1, c2 + 1)) }
                else if r2 < bounds.2 { Some(cell_name(r2 + 1, c1)) }
                else { None }
            }),
            "cells": cells
        });
        add_inspect_sizes(sh, (r1, c1, r2, c2), &mut payload);
        if include_meta {
            add_inspect_window_meta(sh, (r1, c1, r2, c2), &mut payload);
        }
        (
            format!("查看 {}!{span}（{} 项）", sh.name, cells.len()),
            payload,
        )
    }

    pub(super) fn tool_search_cells(&self, args: &JsonValue) -> (String, JsonValue) {
        let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("").trim();
        if query.is_empty() {
            return ("搜索为空".into(), json!({"ok": false, "error": "query 不能为空"}));
        }
        let sheets: Vec<usize> = match args.get("sheet").and_then(|v| v.as_str()) {
            Some(name) => match self.resolve_sheet_index(Some(name)) {
                Some(i) => vec![i],
                None => {
                    return ("搜索失败".into(), json!({"ok": false, "error": "未找到工作表"}));
                }
            },
            None => (0..self.wb.sheets.len()).collect(),
        };
        let prepared = PreparedSearchQuery::from_args(query, args);
        let mut hits = Vec::with_capacity(SEARCH_HIT_LIMIT);
        let mut skipped = 0usize;
        let mut has_more = false;
        for si in sheets {
            let sh = self.wb.sheet(si);
            let scanned = scan_sheet_search_bands(
                sh,
                &self.wb.styles,
                self.wb.date_system,
                &prepared,
                &mut hits,
                &mut skipped,
                None,
                None,
            )
            .expect("non-cancelable sync search cannot abort");
            if scanned != u32::MAX {
                has_more = true;
                break;
            }
        }
        let label = format_search_label(query, prepared.offset, hits.len(), has_more);
        let next_offset = has_more.then_some(prepared.offset.saturating_add(hits.len()));
        (
            label,
            json!({
                "ok": true,
                "has_more": has_more,
                "offset": prepared.offset,
                "next_offset": next_offset,
                "hits": hits,
            }),
        )
    }

    pub(super) fn tool_eval_preview(&self, args: &JsonValue) -> (String, JsonValue) {
        let f = args.get("formula").and_then(|v| v.as_str()).unwrap_or("").trim();
        if f.is_empty() {
            return ("公式试算失败".into(), json!({"ok": false, "error": "formula 不能为空"}));
        }
        let Some(si) = self.resolve_sheet_index(args.get("sheet").and_then(|v| v.as_str())) else {
            return ("公式试算失败".into(), json!({"ok": false, "error": "未找到工作表"}));
        };
        let at_cell = match parse_eval_preview_at_cell(args) {
            Ok(at) => at,
            Err(error) => {
                return ("公式试算失败".into(), json!({"ok": false, "error": error}));
            }
        };
        let snap = build_scrubbed_eval_snapshot(self.wb, si, f);
        let fv = match at_cell {
            Some(at) => formula::eval_formula_at(&snap, si, at, f),
            None => formula::eval_formula(&snap, si, f),
        };
        format_eval_preview_result(f, &fv, at_cell, self.wb.path.as_deref())
    }
}

/// Builds a lightweight formula-evaluation snapshot with `wb.path = None` so
/// `=INFO("directory")` and `=CELL("filename")` never expose local/UNC host paths
/// or Windows usernames to the LLM.
fn build_scrubbed_eval_snapshot(wb: &Workbook, si: usize, formula_str: &str) -> Workbook {
    let mut snap = sheetcore::sync::calc_snapshot_workbook(wb);
    snap.path = None;
    if (!wb.pivots.is_empty() || !wb.external_pivots.is_empty())
        && sheetcore::formula::deps::FormulaSnapshotReads::new(wb)
            .may_use_pivot_data(si, formula_str)
    {
        snap.pivots = wb.pivots.clone();
        snap.external_pivots = wb.external_pivots.clone();
    }
    snap
}

/// Redacts host workbook parent directories and Windows profile prefixes from
/// `eval_preview` output strings (defense-in-depth when a formula reads a cell
/// whose cached string previously captured a local/UNC path).
pub(super) fn scrub_eval_preview_output(raw: &str, wb_path: Option<&std::path::Path>) -> String {
    if raw.is_empty() {
        return String::new();
    }
    let mut needles: Vec<String> = Vec::new();
    let mut push_path_variants = |path: &std::path::Path| {
        let s = path.to_string_lossy();
        let clean = s.strip_prefix(r"\\?\").unwrap_or(&s).trim_end_matches(['\\', '/']);
        if clean.len() < 4 {
            return;
        }
        needles.push(format!("{clean}\\"));
        needles.push(format!("{clean}/"));
        needles.push(clean.to_owned());
        let fwd = clean.replace('\\', "/");
        if fwd != clean {
            needles.push(format!("{fwd}/"));
            needles.push(fwd);
        }
    };
    if let Some(p) = wb_path {
        if let Some(parent) = p.parent()
            && !parent.as_os_str().is_empty()
        {
            push_path_variants(parent);
        }
        push_path_variants(p);
    }
    for env_key in ["USERPROFILE", "HOME", "LOCALAPPDATA", "APPDATA"] {
        if let Some(val) = std::env::var_os(env_key) {
            let p = std::path::PathBuf::from(val);
            if p.components().count() >= 2 {
                push_path_variants(&p);
            }
        }
    }
    needles.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    needles.dedup_by(|a, b| a.eq_ignore_ascii_case(b));

    let mut out = raw.to_owned();
    for needle in &needles {
        let needle_lower = needle.to_ascii_lowercase();
        let cur_lower = out.to_ascii_lowercase();
        if !cur_lower.contains(&needle_lower) {
            continue;
        }
        let mut rebuilt = String::with_capacity(out.len());
        let mut cursor = 0usize;
        while let Some(rel) = cur_lower[cursor..].find(&needle_lower) {
            let start = cursor + rel;
            rebuilt.push_str(&out[cursor..start]);
            rebuilt.push_str("<redacted_path>");
            cursor = start + needle_lower.len();
        }
        rebuilt.push_str(&out[cursor..]);
        out = rebuilt;
    }
    out
}

const SEARCH_HIT_LIMIT: usize = 30;
const SEARCH_BAND_ROWS: u32 = sheetcore::store::PAGE_ROWS;

fn search_snapshot_for(
    sh: &sheetcore::model::Sheet,
    skip_hidden: bool,
) -> sheetcore::model::Sheet {
    let mut snapshot = sh.search_snapshot();
    // Decides whether hidden formulas may be reported.
    snapshot.protection = sh.protection.clone();
    if skip_hidden {
        snapshot.hidden_rows = sh.hidden_rows.clone();
        snapshot.hidden_rows_user = sh.hidden_rows_user.clone();
        snapshot.hidden_cols = sh.hidden_cols.clone();
    }
    snapshot
}

fn format_search_label(query: &str, offset: usize, hit_count: usize, has_more: bool) -> String {
    if offset > 0 {
        if hit_count == 0 {
            format!("搜索「{query}」（偏移 {offset} 后无更多命中）")
        } else if has_more {
            format!(
                "搜索「{query}」（第 {}-{} 处，还有更多）",
                offset + 1,
                offset + hit_count
            )
        } else {
            format!("搜索「{query}」（第 {}-{} 处）", offset + 1, offset + hit_count)
        }
    } else if has_more {
        format!("搜索「{query}」（仅显示前 {SEARCH_HIT_LIMIT} 处）")
    } else {
        format!("搜索「{query}」（命中 {hit_count} 处）")
    }
}

type SearchBandMap = std::collections::BTreeMap<u32, Vec<(u32, u32, String, Option<String>)>>;

/// Return the first incomplete band, or u32::MAX after a complete scan.
/// Only background reads that will be checked for drift retain full bands.
fn scan_sheet_search_bands(
    sh: &sheetcore::model::Sheet,
    styles: &sheetcore::style::StyleTable,
    date_system: sheetcore::model::DateSystem,
    prepared: &PreparedSearchQuery,
    hits: &mut Vec<JsonValue>,
    skipped: &mut usize,
    mut bands: Option<&mut SearchBandMap>,
    cancel: Option<&AtomicBool>,
) -> Option<u32> {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return None;
    }
    let Some((_, _, r2, _)) = sh.used_bounds() else {
        return Some(u32::MAX);
    };
    for b in 0..=r2 / SEARCH_BAND_ROWS {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return None;
        }
        let band_start = b * SEARCH_BAND_ROWS;
        let band_end = band_start.saturating_add(SEARCH_BAND_ROWS - 1);
        let mut band_hits = Vec::new();
        for (i, (cr, cell)) in
            sheetcore::sync::iter_sheet_rect(sh, (band_start, 0, band_end, u32::MAX)).enumerate()
        {
            if i % 256 == 255 && cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return None;
            }
            if prepared.skip_hidden
                && (sh.hidden_rows.contains(&cr.row)
                    || sh.hidden_rows_user.contains(&cr.row)
                    || sh.hidden_cols.contains(&cr.col))
            {
                continue;
            }
            let Some((value, formula)) =
                prepared.hit(styles, date_system, sh, cr.row, cr.col, cell.as_ref())
            else {
                continue;
            };
            if hits.len() == SEARCH_HIT_LIMIT {
                return Some(b);
            }
            if *skipped < prepared.offset {
                *skipped += 1;
                if bands.is_some() {
                    band_hits.push((cr.row, cr.col, value, formula));
                }
                continue;
            }
            hits.push(json!({
                "sheet": sh.name,
                "cell": cell_name(cr.row, cr.col),
                "value": value,
                "display": value,
                "formula": formula,
            }));
            if bands.is_some() {
                band_hits.push((cr.row, cr.col, value, formula));
            }
        }
        if let Some(cache) = bands.as_deref_mut() && !band_hits.is_empty() {
            cache.insert(b, band_hits);
        }
    }
    Some(u32::MAX)
}

/// Incrementally verify or refresh a cached `search_cells` observation.
///
/// Fast-paths in O(sheets) when every scanned sheet keeps the same identity,
/// name, and `cell_version()`, and otherwise reuses untouched 256-row CoW bands
/// in O(1) via `same_cells_in` while bounding dirty-band rescans by `deadline`.
pub(super) fn verify_or_update_search_cache(
    wb: &Workbook,
    sheet_indices: &[usize],
    prepared: &PreparedSearchQuery,
    state: &mut SearchCacheState,
    deadline: std::time::Instant,
) -> SearchVerifyOutcome {
    let scope_matches = if state.stopped_early {
        !state.entries.is_empty() && sheet_indices.len() >= state.entries.len()
    } else {
        sheet_indices.len() == state.entries.len()
    };
    let same_display =
        state.date_system == wb.date_system && state.styles.is_unchanged_in(&wb.styles);
    let same_hidden = |a: &sheetcore::model::Sheet, b: &sheetcore::model::Sheet| -> bool {
        !prepared.skip_hidden
            || (a.hidden_rows == b.hidden_rows
                && a.hidden_rows_user == b.hidden_rows_user
                && a.hidden_cols == b.hidden_cols)
    };
    if same_display
        && scope_matches
        && sheet_indices
            .iter()
            .zip(state.entries.iter())
            .all(|(&si, entry)| {
                let sh = wb.sheet(si);
                let prot_now = sh.protection.as_ref().is_some_and(|p| p.sheet);
                let prot_was = entry.snapshot.protection.as_ref().is_some_and(|p| p.sheet);
                sh.identity == entry.identity
                    && sh.name == entry.snapshot.name
                    && sh.cell_version() == entry.snapshot.cell_version()
                    && prot_now == prot_was
                    && sh.display_style_revision() == entry.snapshot.display_style_revision()
                    && same_hidden(sh, &entry.snapshot)
            })
    {
        return SearchVerifyOutcome::Computed {
            hash: state.cached_hash,
        };
    }

    let mut old_entries = std::mem::take(&mut state.entries);
    let mut next_entries = Vec::with_capacity(sheet_indices.len());
    let mut hits = Vec::with_capacity(SEARCH_HIT_LIMIT);
    let mut skipped = 0usize;
    let mut has_more = false;

    'sheets: for &si in sheet_indices {
        let sh = wb.sheet(si);
        let mut entry = match old_entries.iter().position(|c| c.identity == sh.identity) {
            Some(pos) => old_entries.swap_remove(pos),
            None => SheetBandSearchCache {
                identity: sh.identity,
                snapshot: search_snapshot_for(sh, prepared.skip_hidden),
                scanned_bands: 0,
                bands: SearchBandMap::new(),
            },
        };
        let sh_max = sh.used_bounds().map(|(_, _, r2, _)| r2 / SEARCH_BAND_ROWS);
        let cached_max = entry.bands.keys().next_back().copied();
        let max_band = match (sh_max, cached_max) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        let Some(last_band) = max_band else {
            entry.snapshot = search_snapshot_for(sh, prepared.skip_hidden);
            entry.scanned_bands = u32::MAX;
            entry.bands.clear();
            next_entries.push(entry);
            continue;
        };
        let prot_now = sh.protection.as_ref().is_some_and(|p| p.sheet);
        let prot_was = entry.snapshot.protection.as_ref().is_some_and(|p| p.sheet);
        let same_prot_and_styles = same_display
            && prot_now == prot_was
            && sh.display_style_revision() == entry.snapshot.display_style_revision()
            && same_hidden(sh, &entry.snapshot);
        let same_ver =
            sh.cell_version() == entry.snapshot.cell_version() && same_prot_and_styles;
        if same_ver && entry.scanned_bands > last_band {
            for band_vec in entry.bands.values() {
                for (r, c, val, form) in band_vec {
                    if hits.len() == SEARCH_HIT_LIMIT {
                        has_more = true;
                        next_entries.push(entry);
                        break 'sheets;
                    }
                    if skipped < prepared.offset {
                        skipped += 1;
                        continue;
                    }
                    hits.push(json!({
                        "sheet": sh.name,
                        "cell": cell_name(*r, *c),
                        "value": val,
                        "display": val,
                        "formula": form,
                    }));
                }
            }
            if entry.snapshot.name != sh.name {
                entry.snapshot.name = sh.name.clone();
            }
            next_entries.push(entry);
            continue;
        }
        let mut stopped_early = false;
        let mut b = 0u32;
        while b <= last_band {
            let band_start = b * SEARCH_BAND_ROWS;
            let band_end = band_start.saturating_add(SEARCH_BAND_ROWS - 1);
            let rect = [(band_start, 0, band_end, u32::MAX)];
            let reuse_band = b < entry.scanned_bands
                && same_prot_and_styles
                && (same_ver
                    || (sh.same_cells_in(&entry.snapshot, &rect, false)
                        && sh.same_cells_in(&entry.snapshot, &rect, true)));
            if !reuse_band {
                if std::time::Instant::now() >= deadline {
                    // A partially visited prefix cannot attest the old hash.
                    state.entries.clear();
                    return SearchVerifyOutcome::TimedOut;
                }
                let need_hits = prepared
                    .offset
                    .saturating_sub(skipped)
                    .saturating_add(SEARCH_HIT_LIMIT);
                let mut band_hits = Vec::new();
                for (i, (cr, cell)) in
                    sheetcore::sync::iter_sheet_rect(sh, (band_start, 0, band_end, u32::MAX))
                        .enumerate()
                {
                    if i % 256 == 255 && std::time::Instant::now() >= deadline {
                        state.entries.clear();
                        return SearchVerifyOutcome::TimedOut;
                    }
                    if prepared.skip_hidden
                        && (sh.hidden_rows.contains(&cr.row)
                            || sh.hidden_rows_user.contains(&cr.row)
                            || sh.hidden_cols.contains(&cr.col))
                    {
                        continue;
                    }
                    if let Some((value, formula)) =
                        prepared.hit(&wb.styles, wb.date_system, sh, cr.row, cr.col, cell.as_ref())
                    {
                        band_hits.push((cr.row, cr.col, value, formula));
                        if band_hits.len() > need_hits {
                            break;
                        }
                    }
                }
                if band_hits.is_empty() {
                    entry.bands.remove(&b);
                } else {
                    entry.bands.insert(b, band_hits);
                }
            }
            if let Some(band_vec) = entry.bands.get(&b) {
                for (r, c, val, form) in band_vec {
                    if hits.len() == SEARCH_HIT_LIMIT {
                        has_more = true;
                        stopped_early = true;
                        break;
                    }
                    if skipped < prepared.offset {
                        skipped += 1;
                        continue;
                    }
                    hits.push(json!({
                        "sheet": sh.name,
                        "cell": cell_name(*r, *c),
                        "value": val,
                        "display": val,
                        "formula": form,
                    }));
                }
            }
            if stopped_early {
                let _ = entry.bands.split_off(&b);
                entry.scanned_bands = b;
                entry.snapshot = search_snapshot_for(sh, prepared.skip_hidden);
                next_entries.push(entry);
                break 'sheets;
            }
            b += 1;
        }
        let _ = entry.bands.split_off(&(last_band.saturating_add(1)));
        entry.scanned_bands = u32::MAX;
        entry.snapshot = search_snapshot_for(sh, prepared.skip_hidden);
        next_entries.push(entry);
    }

    let hash = read_json_hash(&json!({"ok": true, "has_more": has_more, "hits": hits}));
    state.date_system = wb.date_system;
    state.styles = wb.styles.clone();
    state.entries = next_entries;
    state.stopped_early = has_more;
    state.cached_hash = hash;
    SearchVerifyOutcome::Computed { hash }
}

fn search_snapshots_with_query(
    query: &str,
    prepared: PreparedSearchQuery,
    styles: &sheetcore::style::StyleTable,
    date_system: sheetcore::model::DateSystem,
    snapshots: Vec<sheetcore::model::Sheet>,
    cancel: Option<&AtomicBool>,
) -> SearchWorkerOutput {
    let mut hits = Vec::with_capacity(SEARCH_HIT_LIMIT);
    let mut skipped = 0usize;
    let mut stopped_early = false;
    let mut entries = Vec::new();
    for sh in snapshots {
        let mut bands = SearchBandMap::new();
        let scanned_bands = scan_sheet_search_bands(
            &sh,
            styles,
            date_system,
            &prepared,
            &mut hits,
            &mut skipped,
            Some(&mut bands),
            cancel,
        )?;
        entries.push(SheetBandSearchCache {
            identity: sh.identity,
            snapshot: sh,
            scanned_bands,
            bands,
        });
        if scanned_bands != u32::MAX {
            stopped_early = true;
            break;
        }
    }
    let label = format_search_label(query, prepared.offset, hits.len(), stopped_early);
    let next_offset = stopped_early.then_some(prepared.offset.saturating_add(hits.len()));
    let result = json!({
        "ok": true,
        "has_more": stopped_early,
        "offset": prepared.offset,
        "next_offset": next_offset,
        "hits": hits,
    });
    let state = SearchCacheState {
        date_system,
        styles: styles.clone(),
        entries,
        stopped_early,
        cached_hash: read_json_hash(&result),
    };
    Some((label, result, state))
}

#[cfg(test)]
fn search_snapshots(
    query: &str,
    styles: &sheetcore::style::StyleTable,
    date_system: sheetcore::model::DateSystem,
    snapshots: Vec<sheetcore::model::Sheet>,
    cancel: Option<&AtomicBool>,
) -> SearchWorkerOutput {
    search_snapshots_with_query(
        query,
        PreparedSearchQuery::new(query),
        styles,
        date_system,
        snapshots,
        cancel,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai_agent::{build_workbook_context, ToolCallSpec};
    use sheetcore::Cell;
    use std::time::{Duration, Instant};

    fn tool(name: &str, arguments: JsonValue) -> ToolCallSpec {
        ToolCallSpec { name: name.into(), arguments }
    }

    fn calculated(app: &mut SheetApp, ctx: &egui::Context, output: AiToolOutput) -> JsonValue {
        let AiToolOutput::Calculating(mut job) = output else { panic!("pending formula caches require calculation") };
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match app.poll_ai_calculation(&mut job, ctx) {
                CalcPoll::Ready(_, result) => {
                    if matches!(job.kind, CalcKind::Search { .. }) {
                        let Some(PrecomputedRead::Search(state)) = job.take_precomputed_read() else {
                            panic!("search result must carry the corresponding verification cache")
                        };
                        assert_eq!(state.cached_hash, read_json_hash(&result));
                        assert_eq!(result["has_more"], state.stopped_early);
                    }
                    return result;
                }
                CalcPoll::Failed(error) => panic!("{error}"),
                CalcPoll::Pending(_) => {
                    assert!(Instant::now() < deadline, "calculation did not finish");
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        }
    }

    fn immediate(output: AiToolOutput) -> JsonValue {
        let AiToolOutput::Ready(_, result) = output else { panic!("calculated values must be reused") };
        result
    }

    #[test]
    fn protected_hidden_formulas_never_reach_the_model() {
        let _env = crate::test_env::TestEnv::new("ai-hidden-formula-tools");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let hidden = app
            .wb
            .styles
            .intern(sheetcore::style::CellStyle { hidden: true, ..Default::default() });
        let sh = app.wb.sheet_mut(0);
        for r in 0..2 {
            sh.set(r, 0, Cell { value: Value::Number(8.0), formula: Some("4+4".into()) });
        }
        sh.set_style(0, 0, hidden);
        let look = |app: &SheetApp| {
            let view = WorkbookToolView { wb: &app.wb, sheet_idx: 0 };
            let sheet = view.tool_inspect_sheet(&json!({"range": "A1:A2"})).1;
            let by_formula = view.tool_search_cells(&json!({"query": "4+4"})).1;
            let by_value = view.tool_search_cells(&json!({"query": "8"})).1;
            (sheet, by_formula, by_value, build_workbook_context(app, 0, (0, 0, 1, 0)))
        };
        let (_, by_formula, ..) = look(&app);
        assert_eq!(by_formula["hits"].as_array().unwrap().len(), 2, "only protection hides it");

        app.wb.sheets[0].protection = Some(Default::default());
        let (sheet, by_formula, by_value, context) = look(&app);
        assert!(sheet["cells"][0].get("formula").is_none(), "{sheet}");
        assert_eq!(sheet["cells"][0]["value"], "8");
        assert_eq!(sheet["cells"][1]["formula"], "=4+4");
        // Not even a hit: that would confirm a guessed formula.
        assert_eq!(by_formula["hits"].as_array().unwrap().len(), 1, "{by_formula}");
        assert_eq!(by_value["hits"].as_array().unwrap().len(), 2);
        assert!(by_value["hits"][0]["formula"].is_null(), "{by_value}");
        assert!(!context.contains("A1=[=") && !context.contains("A1:8 [="), "{context}");
        assert!(context.contains("4+4"), "visible formulas are still sent: {context}");
        let output = app.start_ai_search_cells(&ctx, &json!({"query": "4+4"}));
        assert_eq!(calculated(&mut app, &ctx, output)["hits"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn search_marks_additional_hits_only_when_another_match_exists() {
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.add_sheet();
        let entry = Cell { value: Value::Text("Invoice".into()), formula: None };
        for row in 0..30 {
            app.wb.sheet_mut(0).set(row, 0, entry.clone());
        }
        let search = tool("search_cells", json!({"query": "invoice"}));
        let complete = immediate(app.execute_ai_tool(&search, &ctx));
        assert_eq!(complete["has_more"], false);
        assert_eq!(complete["hits"].as_array().unwrap().len(), 30);

        app.wb.sheet_mut(1).set(0, 0, entry);
        let limited = immediate(app.execute_ai_tool(&search, &ctx));
        assert_eq!(limited["hits"], complete["hits"]);
        assert_eq!(limited["has_more"], true);
    }

    #[test]
    fn manual_mode_verifies_writes_and_inspection_against_a_calculated_snapshot() {
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.doc.calc.manual_calc = true;
        app.wb.calc_manual = true;
        let output = app.execute_ai_tool(&tool("set_cells", json!({"edits": [
            {"cell":"A1","value":4}, {"cell":"B1","formula":"=A1*3"}, {"cell":"C1","formula":"=1/0"}
        ]})), &ctx);
        let written = calculated(&mut app, &ctx, output);
        assert_eq!(written["samples"][1]["value"], "12");
        assert_eq!(written["errors"], json!(["C1=#DIV/0!"]));
        assert!(app.wb.calc_manual && app.wb.calc_pending);
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Empty);
        assert!(build_workbook_context(&app, app.sheet_idx, app.sel_rect()).contains("待重算"));
        // The calculated copy is reused while nothing else changed.
        let output = app.execute_ai_tool(&tool("inspect_sheet", json!({"range":"B1"})), &ctx);
        assert_eq!(immediate(output)["cells"][0]["value"], "12");
        // A later write is replayed onto that copy and only its dependents are recalculated.
        let output = app.execute_ai_tool(&tool("set_cells", json!({"edits": [{"cell":"A1","value":5}]})), &ctx);
        assert_eq!(calculated(&mut app, &ctx, output)["samples"][0]["value"], "5");
        let output = app.execute_ai_tool(&tool("inspect_sheet", json!({"range":"B1"})), &ctx);
        assert_eq!(immediate(output)["cells"][0]["value"], "15");
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Empty, "manual mode keeps visible values");
        // Any other change makes the copy unusable.
        app.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(6.0), formula: None });
        app.doc_gen += 1;
        let output = app.execute_ai_tool(&tool("inspect_sheet", json!({"range":"B1"})), &ctx);
        assert_eq!(calculated(&mut app, &ctx, output)["cells"][0]["value"], "18");
    }

    #[test]
    fn deferred_large_sheet_verifies_a_spill_before_answering() {
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        for row in 0..1300 {
            app.wb.sheet_mut(0).set(row, 4, Cell { value: Value::Number(10.0), formula: None });
        }
        let output = app.execute_ai_tool(&tool("fill_formula_range", json!({
            "range":"A1", "top_left_formula":"=SEQUENCE(2)"
        })), &ctx);
        assert_eq!(calculated(&mut app, &ctx, output)["samples"][0]["value"], "1");
        // The background job wrote its result into the live workbook, so the next read is immediate.
        assert!(!app.wb.calc_pending && !app.tasks.recalc_pending());
        assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(2.0));
        let output = app.execute_ai_tool(&tool("inspect_sheet", json!({"range":"A2"})), &ctx);
        assert_eq!(immediate(output)["cells"][0]["value"], "2");
    }

    /// A live calculation that is still waiting for the background recalculation.
    fn pending_live_read(app: &mut SheetApp, ctx: &egui::Context) -> AiToolOutput {
        app.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Empty, formula: Some("10+5".into()) });
        app.wb.calc_manual = false;
        app.wb.calc_pending = true;
        let output = app.execute_ai_tool(&tool("inspect_sheet", json!({"range":"A1"})), ctx);
        assert!(matches!(output, AiToolOutput::Calculating(_)));
        output
    }

    fn record_step(app: &mut SheetApp) {
        let cell = |n| Cell { value: Value::Number(n), formula: None };
        app.undo.push(sheetcore::undo::Action {
            label: "输入".into(),
            deltas: vec![sheetcore::undo::CellDelta {
                dynamic: None,
                sheet: 0,
                row: 8,
                col: 8,
                before: cell(1.0),
                after: cell(2.0),
                before_style: 0,
                after_style: 0,
            }],
            focus: (0, 8, 8),
            snap_before: None,
            snap_after: None,
            by_site: 0,
            shapes: None,
            pictures: None,
            merges: None,
            refresh_sizes: None,
        });
    }

    #[test]
    fn live_check_ignores_steps_recorded_in_another_workbook() {
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let mut other = SheetApp::new_with_context(&ctx, None);
        let output = pending_live_read(&mut app, &ctx);

        record_step(&mut other);
        assert_eq!(other.undo.depth(), (1, 0));

        assert_eq!(calculated(&mut app, &ctx, output)["cells"][0]["value"], "15");
    }

    #[test]
    fn live_check_rejects_a_step_recorded_in_the_same_workbook() {
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let AiToolOutput::Calculating(mut job) = pending_live_read(&mut app, &ctx) else { panic!() };

        // `doc_gen` is left alone: the recorded step has to be noticed on its own.
        let doc_gen = app.doc_gen;
        record_step(&mut app);
        assert_eq!(app.doc_gen, doc_gen);

        let CalcPoll::Failed(error) = app.poll_ai_calculation(&mut job, &ctx) else {
            panic!("an edit in the checked workbook must stop the check")
        };
        assert!(error.contains("内容已发生变更"), "{error}");
    }

    #[test]
    fn clear_create_and_rename_leave_ordered_undo_and_redo_entries() {
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(9.0), formula: None });
        let original_name = app.wb.sheet(0).name.clone();
        let dangling = "='Summary'!A1";
        app.wb.sheet_mut(0).set(1, 0, Cell { value: Value::Empty, formula: Some(dangling.into()) });
        let reference = "=Draft!A1";
        app.wb.sheet_mut(0).set(2, 0, Cell { value: Value::Empty, formula: Some(reference.into()) });
        app.wb.names.push(("before".into(), None, reference.into()));
        app.wb.names.push(("unresolved".into(), None, dangling.into()));
        for call in [
            tool("data_operation", json!({"op":"clear_contents","range":"A1"})),
            tool("manage_sheet", json!({"op":"create","name":"Draft"})),
            tool("manage_sheet", json!({"op":"rename","name":"Draft","new_name":"Summary"})),
        ] {
            let AiToolOutput::Ready(_, result) = app.execute_ai_tool(&call, &ctx) else { panic!() };
            assert_eq!(result["ok"], true);
        }
        assert_eq!(app.undo.depth(), (3, 0));
        assert_eq!(app.wb.names[0].2, dangling);
        let id = app.wb.sheet(1).identity;
        assert!(app.apply_undo(false));
        assert_eq!(app.wb.sheet(1).name, "Draft");
        assert_eq!(app.wb.sheet(0).get(1, 0).unwrap().formula.as_deref(), Some(dangling));
        assert_eq!(app.wb.sheet(0).get(2, 0).unwrap().formula.as_deref(), Some(reference));
        assert_eq!(app.wb.names[0].2, reference);
        assert_eq!(app.wb.names[1].2, dangling);
        assert!(app.apply_undo(false));
        assert_eq!(app.wb.sheets.len(), 1);
        assert_eq!(app.wb.sheet(app.sheet_idx).name, original_name);
        assert!(app.apply_undo(false));
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(9.0));
        for _ in 0..3 { assert!(app.apply_undo(true)); }
        assert_eq!(app.wb.sheet(1).identity, id);
        assert_eq!(app.wb.sheet(1).name, "Summary");
    }

    #[test]
    fn sort_operates_only_within_requested_cells_and_rejects_invalid_ranges() {
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        for (row, n) in [3.0, 1.0, 2.0].into_iter().enumerate() {
            for col in 0..2 {
                app.wb.sheet_mut(0).set(row as u32, col, Cell { value: Value::Number(n), formula: None });
            }
        }
        let AiToolOutput::Ready(_, result) = app.execute_ai_tool(
            &tool("data_operation", json!({"op":"sort_asc", "range":"A1:A2"})), &ctx,
        ) else { panic!() };
        assert_eq!(result["ok"], true);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(1.0));
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(3.0));
        assert_eq!(app.wb.sheet(0).value(2, 0), Value::Number(2.0));
        let AiToolOutput::Ready(_, result) = app.execute_ai_tool(
            &tool("data_operation", json!({"op":"clear_contents","range":"A0"})), &ctx,
        ) else { panic!() };
        assert_eq!(result["ok"], false);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(1.0));
    }

    #[test]
    fn prepared_search_query_handles_ascii_cjk_numbers_booleans_and_formulas_zero_alloc() {
        let _env = crate::test_env::TestEnv::new("ai_prepared_search");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let sh = app.wb.sheet_mut(0);
        for row in 0..600u32 {
            sh.set(
                row,
                0,
                Cell {
                    value: Value::Number(f64::from(row) * 1.5),
                    formula: None,
                },
            );
        }
        sh.set(
            12,
            1,
            Cell {
                value: Value::Text("InVoIcE-2026-Alpha".into()),
                formula: None,
            },
        );
        sh.set(
            310,
            2,
            Cell {
                value: Value::Text("华东大区应收账款明细".into()),
                formula: None,
            },
        );
        sh.set(
            520,
            3,
            Cell {
                value: Value::Bool(true),
                formula: Some("SUM(A1:A10)>0".into()),
            },
        );

        let view = WorkbookToolView { wb: &app.wb, sheet_idx: 0 };
        let (_, ascii_res) = view.tool_search_cells(&json!({"query": "invoice-2026"}));
        assert_eq!(ascii_res["hits"].as_array().unwrap().len(), 1);
        assert_eq!(ascii_res["hits"][0]["cell"], "B13");

        let (_, cjk_res) = view.tool_search_cells(&json!({"query": "应收账款"}));
        assert_eq!(cjk_res["hits"].as_array().unwrap().len(), 1);
        assert_eq!(cjk_res["hits"][0]["cell"], "C311");

        let (_, formula_res) = view.tool_search_cells(&json!({"query": "sum(a1:a10)"}));
        assert_eq!(formula_res["hits"].as_array().unwrap().len(), 1);
        assert_eq!(formula_res["hits"][0]["cell"], "D521");

        // Stack-formatted numeric search matches exact display values across ints, negatives, fractions & NaN/Inf.
        let samples = [
            0.0_f64,
            -0.0_f64,
            -42.0,
            123456789012345.0,
            3.1415926535,
            -0.005,
            1.25e16,
            f64::NAN,
            f64::INFINITY,
        ];
        for n in samples {
            let cell = Cell {
                value: Value::Number(n),
                formula: None,
            };
            let displayed = cell.value.display();
            let q = PreparedSearchQuery::new(&displayed);
            assert!(
                q.matches_value(&cell.value),
                "stack number search must match exact display string for {n:?} -> {displayed:?}"
            );
            if n.is_finite() {
                let miss = PreparedSearchQuery::new("not-a-number");
                assert!(!miss.matches_value(&cell.value));
            }
        }
    }

    #[test]
    fn async_search_cells_runs_off_ui_thread_respects_limit_cancel_and_stale_revision() {
        let _env = crate::test_env::TestEnv::new("ai_async_search_cells");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.add_sheet();
        let entry = Cell {
            value: Value::Text("Target-Row".into()),
            formula: None,
        };
        for row in 0..35u32 {
            app.wb.sheet_mut(0).set(row * 16, 0, entry.clone());
        }

        // 1) Normal background search returns Calculating, enforces HIT_LIMIT=30, has_more=true.
        let out = app.start_ai_search_cells(&ctx, &json!({"query": "target-row"}));
        assert!(
            matches!(out, AiToolOutput::Calculating(_)),
            "start_ai_search_cells must run off the UI thread"
        );
        let result = calculated(&mut app, &ctx, out);
        assert_eq!(result["ok"], true);
        assert_eq!(result["has_more"], true);
        assert_eq!(result["hits"].as_array().unwrap().len(), SEARCH_HIT_LIMIT);

        // 2) Cancellation flag aborts multi-band search promptly.
        let cancel = AtomicBool::new(true);
        let snaps = vec![app.wb.sheet(0).search_snapshot()];
        assert!(
            search_snapshots(
                "target-row",
                &app.wb.styles,
                app.wb.date_system,
                snaps,
                Some(&cancel)
            )
            .is_none(),
            "pre-cancelled search must abort before scanning bands"
        );

        // 3) Stale workbook revision discards late async search results.
        let AiToolOutput::Calculating(mut stale_job) =
            app.start_ai_search_cells(&ctx, &json!({"query": "target-row"}))
        else {
            panic!("expected async Calculating job");
        };
        app.doc_gen = app.doc_gen.wrapping_add(1);
        match app.poll_ai_calculation(&mut stale_job, &ctx) {
            CalcPoll::Failed(msg) => assert!(msg.contains("变化"), "{msg}"),
            CalcPoll::Ready(_, _) => panic!("stale search result must not be accepted"),
            CalcPoll::Pending(_) => panic!("stale revision check must reject immediately"),
        }
        assert!(stale_job.take_precomputed_read().is_none());
    }

    #[test]
    fn async_eval_preview_runs_off_ui_thread_honors_deadline_cancel_and_stale_revision() {
        let _env = crate::test_env::TestEnv::new("ai_async_eval_preview");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Number(21.0),
                formula: None,
            },
        );

        // 1) Normal background eval_preview returns exact JSON off the UI thread.
        let out = app.start_ai_eval_preview(&ctx, &json!({"formula": "=A1*2"}));
        assert!(
            matches!(out, AiToolOutput::Calculating(_)),
            "start_ai_eval_preview must run off the UI thread"
        );
        let result = calculated(&mut app, &ctx, out);
        assert_eq!(result, json!({"ok": true, "result": "42", "value_type": "number"}));

        // 2) Core eval_formula_cancelable respects both pre-set cancel and expired deadline.
        let cancel = AtomicBool::new(true);
        assert!(
            formula::eval_formula_cancelable(&app.wb, 0, "=A1*2", Some(&cancel), None).is_none()
        );
        let expired = Instant::now() - Duration::from_millis(1);
        assert!(
            formula::eval_formula_cancelable(&app.wb, 0, "=A1*2", None, Some(expired)).is_none()
        );

        // 3) Zero-duration timeout surfaces clean timeout JSON error without hanging.
        let timed_out = app.start_ai_eval_preview_with_timeout(
            &ctx,
            &json!({"formula": "=SUM(A1:A1000)"}),
            Duration::ZERO,
        );
        let timeout_res = calculated(&mut app, &ctx, timed_out);
        assert_eq!(timeout_res["ok"], false, "{timeout_res}");
        assert!(
            timeout_res["error"]
                .as_str()
                .is_some_and(|e| e.contains("超时")),
            "{timeout_res}"
        );

        // 4) Stale revision rejects late async eval_preview result cleanly.
        let AiToolOutput::Calculating(mut stale_job) =
            app.start_ai_eval_preview(&ctx, &json!({"formula": "=A1+1"}))
        else {
            panic!("expected async Calculating job");
        };
        app.doc_gen = app.doc_gen.wrapping_add(1);
        match app.poll_ai_calculation(&mut stale_job, &ctx) {
            CalcPoll::Failed(msg) => assert!(msg.contains("变化"), "{msg}"),
            CalcPoll::Ready(_, _) => panic!("stale eval_preview result must not be accepted"),
            CalcPoll::Pending(_) => panic!("stale revision check must reject immediately"),
        }
    }

    #[test]
    fn eval_preview_scrubs_host_path_and_username_in_sync_and_async_paths() {
        let _env = crate::test_env::TestEnv::new("ai_eval_preview_scrub_paths");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.path = Some(std::path::PathBuf::from(
            r"C:\Users\secret_alice\Documents\Finance\budget.xlsx",
        ));
        app.wb.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Text(
                    r"C:\Users\secret_alice\Documents\Finance\[budget.xlsx]Sheet1".into(),
                ),
                formula: None,
            },
        );

        let check_no_leak = |text: &str, label: &str| {
            for secret in ["secret_alice", "Documents", r"C:\Users"] {
                assert!(
                    !text.contains(secret),
                    "{label} leaked `{secret}`: {text}"
                );
            }
        };

        // 1. Sync tool_eval_preview
        let view = WorkbookToolView {
            wb: &app.wb,
            sheet_idx: 0,
        };
        for f in [r#"=INFO("directory")"#, r#"=CELL("filename")"#, "=A1"] {
            let (lbl, res) = view.tool_eval_preview(&json!({"formula": f}));
            check_no_leak(&lbl, f);
            check_no_leak(&res.to_string(), f);
        }
        let (_, math_res) = view.tool_eval_preview(&json!({"formula": "=21+21"}));
        assert_eq!(math_res, json!({"ok": true, "result": "42", "value_type": "number"}));

        // 2. Async eval_preview_async (including UNC path)
        app.wb.path = Some(std::path::PathBuf::from(
            r"\\corp-nas\finance\secret_bob\ledger.xlsx",
        ));
        app.wb.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Text(
                    r"\\corp-nas\finance\secret_bob\[ledger.xlsx]Sheet1".into(),
                ),
                formula: None,
            },
        );
        for f in [r#"=INFO("directory")"#, r#"=CELL("filename")"#, "=A1"] {
            let out = app.start_ai_eval_preview(&ctx, &json!({"formula": f}));
            let res = calculated(&mut app, &ctx, out);
            let s = res.to_string();
            assert!(
                !s.contains("corp-nas") && !s.contains("secret_bob"),
                "async eval_preview leaked UNC path for {f}: {s}"
            );
        }
    }

    #[test]
    fn h9_ai_inspect_search_and_context_redact_hidden_formulas() {
        let _env = crate::test_env::TestEnv::new("h9-ai-hidden-formulas");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let hidden_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
            hidden: true,
            ..Default::default()
        });
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Number(6.0), formula: None });
            sh.set(
                0,
                1,
                Cell {
                    value: Value::Number(42.0),
                    formula: Some("=SECRET_TOKEN*7".into()),
                },
            );
            sh.set_style(0, 1, hidden_sid);
            sh.set(
                1,
                1,
                Cell {
                    value: Value::Number(12.0),
                    formula: Some("=VISIBLE_TOKEN*2".into()),
                },
            );
            sh.protection = Some(sheetcore::protection::SheetProtection::default());
        }

        // 1) tool_inspect_sheet omits formula for hidden B1, includes for visible B2.
        let view = WorkbookToolView {
            wb: &app.wb,
            sheet_idx: 0,
        };
        let (_, insp) = view.tool_inspect_sheet(&json!({"range": "A1:B2"}));
        let insp_s = insp.to_string();
        assert!(!insp_s.contains("SECRET_TOKEN"), "inspect_sheet leaked hidden formula: {insp_s}");
        assert!(insp_s.contains("VISIBLE_TOKEN"), "inspect_sheet should include visible formula: {insp_s}");

        // 2) Sync tool_search_cells skips hidden formula text and omits formula field on value match.
        let (_, secret_res) = view.tool_search_cells(&json!({"query": "SECRET_TOKEN"}));
        assert_eq!(secret_res["hits"].as_array().unwrap().len(), 0);
        let (_, val_res) = view.tool_search_cells(&json!({"query": "42"}));
        let val_hits = val_res["hits"].as_array().unwrap();
        assert_eq!(val_hits.len(), 1);
        assert!(val_hits[0]["formula"].is_null(), "value hit must not expose hidden formula: {val_hits:?}");
        let (_, vis_res) = view.tool_search_cells(&json!({"query": "VISIBLE_TOKEN"}));
        assert_eq!(vis_res["hits"].as_array().unwrap().len(), 1);

        // 3) Async start_ai_search_cells also redacts hidden formulas.
        let out_secret = app.start_ai_search_cells(&ctx, &json!({"query": "SECRET_TOKEN"}));
        let res_secret = calculated(&mut app, &ctx, out_secret);
        assert_eq!(res_secret["hits"].as_array().unwrap().len(), 0);
        let out_val = app.start_ai_search_cells(&ctx, &json!({"query": "42"}));
        let res_val = calculated(&mut app, &ctx, out_val);
        assert_eq!(res_val["hits"].as_array().unwrap().len(), 1);
        assert!(res_val["hits"][0]["formula"].is_null(), "{res_val}");

        // 4) build_workbook_context must not leak hidden formula text.
        let wb_ctx = super::super::build_workbook_context(&app, 0, (0, 0, 1, 1));
        assert!(!wb_ctx.contains("SECRET_TOKEN"), "build_workbook_context leaked hidden formula: {wb_ctx}");
        assert!(wb_ctx.contains("VISIBLE_TOKEN"), "build_workbook_context should retain visible formula: {wb_ctx}");
    }

    use crate::test_env::FixtureSheets as _;

    #[test]
    fn preview_uses_native_and_imported_pivots_through_names() {
        let env = crate::test_env::TestEnv::new("pivot-eval-preview");
        env.sc("SC_AUTO_SHARE", "0");
        let ctx = egui::Context::default();
        for imported in [false, true] {
            let path = env.path(&format!("pivot-{imported}.xlsx"));
            std::fs::copy(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../core/tests/fixtures/pivot-review/native-pivot-controls.xlsx"),
                &path,
            )
            .unwrap();
            if imported {
                sheetcore::patch::rewrite_zip_where(
                    &path,
                    |part| part == "xl/pivotCache/pivotCacheDefinition1.xml",
                    |_, data| {
                        let xml = String::from_utf8(data).unwrap();
                        let start = xml.find("<cacheSource ").unwrap();
                        let end = xml.find("</cacheSource>").unwrap() + "</cacheSource>".len();
                        format!(
                            r#"{}<cacheSource type="external" connectionId="96"/>{}"#,
                            &xml[..start],
                            &xml[end..]
                        )
                        .into_bytes()
                    },
                )
                .unwrap();
            }
            let mut a = SheetApp::new_with_context(&ctx, None);
            a.app.autosave = false;
            a.doc.collab.auto_share = false;
            a.wb = sheetcore::xlsx::load(&path).unwrap();
            a.sheet_idx = 0;
            assert_eq!(a.wb.pivots.len(), usize::from(!imported));
            assert_eq!(a.wb.external_pivots.len(), usize::from(imported));
            let direct = r#"=GETPIVOTDATA("Sales",$B$5)"#;
            a.wb.names
                .push(("PTTotal".into(), None, direct[1..].to_string()));
            a.wb.names
                .push(("AliasTotal".into(), None, "PTTotal".into()));
            let formulas = [direct, "=PTTotal", "=AliasTotal", "=F9", "=3+4"];
            for (i, expr) in formulas.iter().enumerate() {
                a.wb.fixture_sheet_mut(0).set(
                    1,
                    11 + i as u32,
                    Cell {
                        value: Value::Empty,
                        formula: Some((*expr).into()),
                    },
                );
            }
            formula::recalc_all_force(&mut a.wb);
            let displayed = |w: &Workbook| [11, 12, 13, 14, 15].map(|c| w.display_cell(0, 1, c));
            let expected = ["140", "140", "140", "140", "7"];
            assert_eq!(displayed(&a.wb), expected);
            let before = (a.doc_gen, a.undo.depth(), a.wb.dirty);
            for (expr, amount) in formulas.into_iter().zip(expected) {
                let request = json!({"formula":expr});
                let normal = formula::eval_formula(&a.wb, 0, expr).display();
                assert_eq!(normal, amount);
                let direct = WorkbookToolView {
                    wb: &a.wb,
                    sheet_idx: 0,
                }
                .tool_eval_preview(&request)
                .1;
                let pending = a.start_ai_eval_preview(&ctx, &request);
                let async_result = match pending {
                    AiToolOutput::Ready(_, v) => v,
                    pending => calculated(&mut a, &ctx, pending),
                };
                for result in [direct, async_result] {
                    assert_eq!(result["ok"], true, "{imported}/{expr}: {result}");
                    assert_eq!(result["result"], amount);
                }
            }
            a.wb.calc_manual = true;
            a.wb.calc_pending = true;
            a.doc.calc.manual_calc = true;
            let output = a.with_calculated_ai_view(
                &ctx,
                Box::new(move |v| ("check".into(), json!(displayed(v.wb)))),
            );
            assert_eq!(calculated(&mut a, &ctx, output), json!(expected));
            assert_eq!(displayed(&a.wb), expected);
            assert!(a.wb.calc_manual && a.wb.calc_pending && a.doc.calc.manual_calc);
            assert_eq!((a.doc_gen, a.undo.depth(), a.wb.dirty), before);
        }
    }

    #[test]
    fn inspect_sheet_reports_bounds_types_styles_rich_and_meta_while_keeping_default_compat() {
        let _env = crate::test_env::TestEnv::new("ai-inspect-sheet-enhanced");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let styled_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
            font: "微软雅黑".into(),
            size: 14.0,
            bold: true,
            italic: true,
            underline: true,
            strikethrough: true,
            vert_align: 1,
            color: [0x11, 0x22, 0x33],
            fill: Some([0xEE, 0xFF, 0xCC]),
            halign: 2,
            valign: 2,
            wrap: true,
            shrink_to_fit: true,
            indent: 2,
            rotation: 45,
            border: [
                sheetcore::style::Border { style: 1, color: [0, 0, 0] },
                sheetcore::style::Border::default(),
                sheetcore::style::Border::default(),
                sheetcore::style::Border { style: 4, color: [0xAA, 0, 0] },
            ],
            locked: false,
            ..Default::default()
        });
        let date_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
            format: "yyyy-mm-dd".into(),
            ..Default::default()
        });
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Number(45123.0), formula: None });
            sh.set_style(0, 0, date_sid);
            sh.set(0, 1, Cell { value: Value::Text("重点备注".into()), formula: None });
            sh.set_style(0, 1, styled_sid);
            sh.rich.insert(
                (0, 1),
                vec![
                    sheetcore::richtext::RichRun {
                        text: "重点".into(),
                        bold: true,
                        italic: false,
                        underline: false,
                        strikethrough: false,
                        vert_align: 0,
                        color: Some([0xFF, 0x00, 0x00]),
                        size: Some(14.0),
                        font: Some("黑体".into()),
                    },
                    sheetcore::richtext::RichRun::plain("备注"),
                ],
            );
            sh.set(1, 0, Cell { value: Value::Bool(true), formula: Some("=1=1".into()) });
            sh.set(
                1,
                1,
                Cell {
                    value: Value::Error(sheetcore::formula::ErrKind::Div0),
                    formula: Some("=1/0".into()),
                },
            );
            sh.set(
                2,
                0,
                Cell {
                    value: Value::Number(45124.0),
                    formula: Some("=A1+1".into()),
                },
            );
            sh.set_style(2, 0, date_sid);
            sh.merges.merge_range(0, 2, 1, 3);
            sh.hyperlinks.insert(
                (0, 1),
                sheetcore::hyperlinks::Hyperlink {
                    target: "https://example.com".into(),
                    location: String::new(),
                    tooltip: "打开链接".into(),
                    external: true,
                    span: (0, 0),
                    attributes: Vec::new(),
                },
            );
            sh.hidden_rows = sheetcore::layout::HiddenIndices::from_intervals([(2, 2)]);
            sh.hidden_cols = sheetcore::layout::HiddenIndices::from_intervals([(3, 3)]);
        }

        let view = WorkbookToolView { wb: &app.wb, sheet_idx: 0 };
        let (_, default_res) = view.tool_inspect_sheet(&json!({"range": "A1:D4"}));
        assert_eq!(default_res["ok"], true);
        assert!(default_res["used_bounds"].is_null());
        assert_eq!(view.tool_inspect_sheet(&json!({})).1["used_bounds"], "A1:B3");
        assert_eq!(default_res["truncated"], false);
        assert_eq!(default_res["total_non_blank_in_window"], 5);
        assert!(default_res.get("merges").is_none());
        let cells = default_res["cells"].as_array().unwrap();
        assert_eq!(cells[0]["value"], "2023-07-16");
        assert_eq!(cells[0]["value_type"], "date");
        assert!(cells[0].get("style").is_none());
        assert!(cells[1].get("rich_runs").is_none());
        assert_eq!(cells[1]["value_type"], "text");
        assert_eq!(cells[2]["value_type"], "formula_bool");
        assert_eq!(cells[3]["value_type"], "formula_error");
        assert_eq!(cells[4]["value_type"], "formula_date");

        let (_, full_res) = view.tool_inspect_sheet(&json!({
            "range": "A1:D4",
            "include_styles": true,
            "include_rich": true,
            "include_meta": true,
        }));
        let b1 = &full_res["cells"][1];
        assert_eq!(b1["style"]["font"], "微软雅黑");
        assert_eq!(b1["style"]["size"], 14.0);
        assert_eq!(b1["style"]["bold"], true);
        assert_eq!(b1["style"]["vert_align"], "superscript");
        assert_eq!(b1["style"]["color_hex"], "#112233");
        assert_eq!(b1["style"]["fill_hex"], "#EEFFCC");
        assert_eq!(b1["style"]["halign"], "center");
        assert_eq!(b1["style"]["valign"], "middle");
        assert_eq!(b1["style"]["rotation"], 45);
        assert_eq!(b1["style"]["locked"], false);
        assert_eq!(b1["style"]["borders"]["left"], "thin");
        assert_eq!(b1["style"]["borders"]["bottom"]["style"], "double");
        assert_eq!(b1["style"]["borders"]["bottom"]["color_hex"], "#AA0000");
        assert_eq!(b1["rich_runs"].as_array().unwrap().len(), 2);
        assert_eq!(b1["rich_runs"][0]["color_hex"], "#FF0000");
        assert_eq!(full_res["merges"], json!(["C1:D2"]));
        assert_eq!(full_res["hyperlinks"][0]["cell"], "B1");
        assert_eq!(full_res["hidden_rows"]["count"], 1);
        assert_eq!(full_res["hidden_rows"]["sample_rows"], json!([3]));
        assert_eq!(full_res["hidden_cols"]["count"], 1);
        assert_eq!(full_res["hidden_cols"]["sample_cols"], json!(["D"]));
    }

    #[test]
    fn search_cells_supports_formatted_display_case_whole_hidden_and_offset_pagination() {
        let _env = crate::test_env::TestEnv::new("ai-search-enhanced");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let date_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
            format: "yyyy-mm-dd".into(),
            ..Default::default()
        });
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Number(46037.0), formula: None }); // 2026-01-15
            sh.set_style(0, 0, date_sid);
            sh.set(1, 0, Cell { value: Value::Text("Alpha".into()), formula: None });
            sh.set(2, 0, Cell { value: Value::Text("alpha".into()), formula: None });
            sh.set(3, 0, Cell { value: Value::Text("AlphaBeta".into()), formula: None });
            sh.set(4, 0, Cell { value: Value::Text("HiddenAlpha".into()), formula: None });
            sh.hidden_rows = sheetcore::layout::HiddenIndices::from_intervals([(4, 4)]);
            for r in 10..45u32 {
                sh.set(r, 1, Cell { value: Value::Text(format!("PageItem-{r}").into()), formula: None });
            }
        }

        let view = WorkbookToolView { wb: &app.wb, sheet_idx: 0 };
        // Formatted date search matches display string and returns both value & display.
        let (_, date_res) = view.tool_search_cells(&json!({"query": "2026-01-15"}));
        let date_hits = date_res["hits"].as_array().unwrap();
        assert_eq!(date_hits.len(), 1);
        assert_eq!(date_hits[0]["cell"], "A1");
        assert_eq!(date_hits[0]["display"], "2026-01-15");
        assert_eq!(date_hits[0]["value"], "2026-01-15");

        // match_case + whole_cell
        let (_, exact_case) = view.tool_search_cells(&json!({
            "query": "Alpha",
            "match_case": true,
            "whole_cell": true,
        }));
        assert_eq!(exact_case["hits"].as_array().unwrap().len(), 1);
        assert_eq!(exact_case["hits"][0]["cell"], "A2");

        // skip_hidden skips row 4 ("HiddenAlpha")
        let (_, visible_only) = view.tool_search_cells(&json!({
            "query": "alpha",
            "skip_hidden": true,
        }));
        assert_eq!(visible_only["hits"].as_array().unwrap().len(), 3);

        // offset pagination beyond 30 hits (35 PageItem rows -> page 1 = 30, page 2 = 5)
        let out1 = app.start_ai_search_cells(&ctx, &json!({"query": "PageItem"}));
        let page1 = calculated(&mut app, &ctx, out1);
        assert_eq!(page1["hits"].as_array().unwrap().len(), 30);
        assert_eq!(page1["has_more"], true);
        assert_eq!(page1["next_offset"], 30);

        let out2 = app.start_ai_search_cells(&ctx, &json!({"query": "PageItem", "offset": 30}));
        let page2 = calculated(&mut app, &ctx, out2);
        assert_eq!(page2["hits"].as_array().unwrap().len(), 5);
        assert_eq!(page2["has_more"], false);
        assert_eq!(page2["offset"], 30);
        assert!(page2["next_offset"].is_null());
    }

    #[test]
    fn eval_preview_supports_at_cell_and_array_preview_with_value_type() {
        let _env = crate::test_env::TestEnv::new("ai-eval-preview-at-cell-array");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);

        let (_, rc_sync) = WorkbookToolView { wb: &app.wb, sheet_idx: 0 }.tool_eval_preview(&json!({
            "formula": "=ROW()*100+COLUMN()",
            "at_cell": "C5",
        }));
        assert_eq!(rc_sync["ok"], true);
        assert_eq!(rc_sync["result"], "503");
        assert_eq!(rc_sync["value_type"], "number");
        assert_eq!(rc_sync["at_cell"], "C5");

        let out_rc = app.start_ai_eval_preview(&ctx, &json!({
            "formula": "=ROW()*100+COLUMN()",
            "at_cell": "C5",
        }));
        let rc_async = calculated(&mut app, &ctx, out_rc);
        assert_eq!(rc_async, rc_sync);

        let a1_sync = {
            let view = WorkbookToolView { wb: &app.wb, sheet_idx: 0 };
            let (_, arr_res) = view.tool_eval_preview(&json!({"formula": "=SEQUENCE(12, 2)"}));
            assert_eq!(arr_res["ok"], true);
            assert_eq!(arr_res["value_type"], "array");
            assert_eq!(arr_res["array_shape"], json!([12, 2]));
            assert_eq!(arr_res["array_truncated"], true);
            let preview = arr_res["array_preview"].as_array().unwrap();
            assert_eq!(preview.len(), 10);
            assert_eq!(preview[0], json!(["1", "2"]));
            assert_eq!(preview[9], json!(["19", "20"]));

            let (_, bad_at) = view.tool_eval_preview(&json!({
                "formula": "=1+1",
                "at_cell": "NOT_A_CELL",
            }));
            assert_eq!(bad_at["ok"], false);

            view.tool_eval_preview(&json!({"formula": "=ROW()*10+COLUMN()", "at_cell": "A1"}))
                .1
        };

        // at_cell must honor cancel/deadline via eval_formula_at_cancelable (including A1).
        let timed_out_at = app.start_ai_eval_preview_with_timeout(
            &ctx,
            &json!({"formula": "=ROW()+COLUMN()", "at_cell": "C5"}),
            Duration::ZERO,
        );
        let timeout_res = calculated(&mut app, &ctx, timed_out_at);
        assert_eq!(timeout_res["ok"], false, "{timeout_res}");
        assert!(
            timeout_res["error"]
                .as_str()
                .is_some_and(|e| e.contains("超时")),
            "{timeout_res}"
        );

        let out_a1 = app.start_ai_eval_preview(
            &ctx,
            &json!({"formula": "=ROW()*10+COLUMN()", "at_cell": "A1"}),
        );
        let a1_async = calculated(&mut app, &ctx, out_a1);
        assert_eq!(a1_async, a1_sync);
        assert_eq!(a1_sync["result"], "11");
    }

    #[test]
    fn start_ai_profile_skip_hidden_omits_precomputed_range_hash() {
        let _env = crate::test_env::TestEnv::new("ai-profile-skip-hidden-drift");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Number(10.0), formula: None });
            sh.set(1, 0, Cell { value: Value::Number(20.0), formula: None });
            sh.hidden_rows = sheetcore::layout::HiddenIndices::from_intervals([(1, 1)]);
        }
        let AiToolOutput::Calculating(mut job) = app.start_ai_profile(
            &ctx,
            json!({"range": "A1:A2", "mode": "exact", "skip_hidden": true}),
        ) else {
            panic!("expected async profile job");
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match app.poll_ai_calculation(&mut job, &ctx) {
                CalcPoll::Ready(_, result) => {
                    assert_eq!(result["ok"], true);
                    assert_eq!(result["columns"][0]["sum"], 10.0);
                    assert!(
                        job.take_precomputed_read().is_none(),
                        "skip_hidden profile must not emit PrecomputedRead::Range"
                    );
                    break;
                }
                CalcPoll::Failed(err) => panic!("{err}"),
                CalcPoll::Pending(_) => {
                    assert!(Instant::now() < deadline, "profile did not finish");
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        }
    }
}
