//! Built-in `MontyBackend` (wrapping CELLAN's subprocess-isolated `ai_sandbox`),
//! `InternalizedSliceRunner` (adaptive multi-slice execution without LLM-side
//! `batch_id`/`batch_index` boilerplate), and `CompositeCodeBackend` router.
//!
//! Owned by Wave-2 worker `sandbox-mcp`.
//!
//! Design invariants:
//! - Reuses `crate::ai_sandbox::{SandboxSession, preflight, WorkbookBridge,
//!   StagedWorkbookPatch, fs_guard}` directly without duplicating sandbox internals.
//! - Zero `SheetApp`, `&mut Workbook`, `&mut Sheet`, `&mut UndoStack`, or `&mut Net`
//!   coupling; all workbook reads use immutable snapshots and all writes return
//!   atomic [`StagedSandboxPatchBox`] values committed via [`WorkbookHostPort`].

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ruff_python_ast::Stmt;
use serde_json::{Value as JsonValue, json};
use sheetcore::model::Workbook;

use super::sheet_ref;
use crate::ai_sandbox::fs_guard::{
    CreatedOutputFile, OutputDirSpec, ReadOnlyMounts, mount_specs_from_paths, path_is_within,
};
use crate::ai_sandbox::host_ops::{HostBridgeStats, StagedWorkbookPatch, WorkbookBridge};
use crate::ai_sandbox::protocol::{
    DEFAULT_HOST_FUNCTIONS, HostRequest, HostResponse, MountSpec, SandboxLimits, SandboxProgress,
};
use crate::ai_sandbox::{
    SandboxCancel, SandboxConfig, SandboxError, SandboxHost, SandboxResult, SandboxSession,
    TimeoutKind, preflight as sandbox_preflight, run_sandbox_subprocess,
    runtime as sandbox_runtime,
};

use super::os_python::OsPythonBackend;
use super::patch::CollabDeliveryStatus;
use super::protocol::{AttachmentRef, ExportedFileRecord, WorkbookRevision};
use super::traits::{
    CancelToken, CodeExecOutcome, CodeExecRequest, CodeExecutionBackend, SandboxBackendKind,
    SandboxProgressEvent, SandboxSnapshot, SliceMode, SliceSpec, StagedSandboxPatchBox,
    WorkbookHostPort,
};

const MAX_STANDALONE_CODE_BYTES: usize = 256 * 1024;
const MAX_SLICE_CODE_BYTES: usize = 255 * 1024;
const MAX_SLICE_TOTAL_ITEMS: usize = 1_000_000;
const MAX_SLICE_BATCH_SIZE: usize = 10_000;
const MAX_SLICE_IMAGE_BATCH_SIZE: usize = 500;
const MAX_SLICE_BATCHES_LIMIT: usize = 5_000;
const MAX_SLICE_BYTES_PER_ITEM: usize = 128 * 1024 * 1024;
const SLICE_IMAGE_BUDGET_CAP_BYTES: usize = 112 * 1024 * 1024;
const SLICE_ADAPTIVE_IMAGE_SOFT_BYTES: usize = 100 * 1024 * 1024;
const SLICE_ADAPTIVE_IMAGE_TARGET_BYTES: usize = 96 * 1024 * 1024;
const MAX_SLICE_CONSECUTIVE_RETRIES: usize = 4;
const MAX_SLICE_FAILURE_SAMPLES: usize = 6;

const MUTATING_WORKBOOK_HOST_FNS: &[&str] = &[
    "wb_set_cell",
    "wb_set_cells",
    "wb_set_row_height",
    "wb_set_col_width",
    "wb_manage_sheet",
    "wb_insert_image",
    "wb_insert_images",
];

const DISK_EXPORT_HOST_FNS: &[&str] = &[
    "export_new_xlsx",
    "export_filtered_xlsx",
    "export_sheet_image",
];

// ============================================================================
// Shared Sandbox Bridge Helpers (reused by MontyBackend & OsPythonBackend)
// ============================================================================

/// Extracts an immutable `&Workbook` from a type-erased [`SandboxSnapshot`].
///
/// Accepts direct `Workbook`, `Arc<Workbook>`, or `Box<Workbook>` payloads so
/// host implementations have flexibility while keeping `ai_runtime` strictly
/// read-only with respect to live workbooks.
pub(super) fn workbook_from_snapshot(snap: &SandboxSnapshot) -> Result<&Workbook, String> {
    if let Some(wb) = snap.downcast_ref::<Workbook>() {
        return Ok(wb);
    }
    if let Some(wb) = snap.downcast_ref::<Arc<Workbook>>() {
        return Ok(wb.as_ref());
    }
    if let Some(wb) = snap.downcast_ref::<Box<Workbook>>() {
        return Ok(wb.as_ref());
    }
    Err("沙箱工作簿快照载荷类型不匹配（预期 sheetcore::model::Workbook）".to_owned())
}

/// Build a [`WorkbookBridge`] from a [`SandboxSnapshot`], taking the zero-recapture
/// `from_captured_snapshot` path whenever the payload already carries an `Arc<Workbook>`
/// produced by `WorkbookBridge::capture_workbook`.
pub(super) fn bridge_from_snapshot(
    snap: &SandboxSnapshot,
    mount_specs: &[MountSpec],
    output_spec: Option<OutputDirSpec>,
) -> Result<WorkbookBridge, String> {
    if let Some(wb_arc) = snap.downcast_ref::<Arc<Workbook>>() {
        return WorkbookBridge::from_captured_snapshot(
            Arc::clone(wb_arc),
            snap.active_sheet_idx,
            mount_specs,
            output_spec,
        )
        .map_err(|e| format!("初始化沙箱挂载失败：{e}"));
    }
    let wb = workbook_from_snapshot(snap)?;
    WorkbookBridge::from_workbook(wb, snap.active_sheet_idx, mount_specs, output_spec)
        .map_err(|e| format!("初始化沙箱挂载失败：{e}"))
}

/// Converts [`AttachmentRef`] mounts into [`MountSpec`] entries for `ai_sandbox`.
pub(super) fn mount_specs_from_attachments(attachments: &[AttachmentRef]) -> Vec<MountSpec> {
    if attachments.is_empty() {
        return Vec::new();
    }
    let all_named = attachments
        .iter()
        .all(|a| !a.virtual_path.trim().is_empty());
    if all_named {
        return attachments
            .iter()
            .map(|a| MountSpec {
                virtual_path: a.virtual_path.trim().to_owned(),
                host_path: a.host_path.clone(),
            })
            .collect();
    }
    let host_paths: Vec<PathBuf> = attachments.iter().map(|a| a.host_path.clone()).collect();
    let generated = mount_specs_from_paths(&host_paths);
    attachments
        .iter()
        .zip(generated)
        .map(|(att, fallback)| MountSpec {
            virtual_path: if att.virtual_path.trim().is_empty() {
                fallback.virtual_path
            } else {
                att.virtual_path.trim().to_owned()
            },
            host_path: att.host_path.clone(),
        })
        .collect()
}

/// Converts [`CreatedOutputFile`] records from `fs_guard` into [`ExportedFileRecord`]s.
pub(super) fn exported_records_from_created(
    output_root: Option<&Path>,
    created: &[CreatedOutputFile],
) -> Vec<ExportedFileRecord> {
    created
        .iter()
        .map(|item| {
            let mut host_path = output_root.map(Path::to_path_buf).unwrap_or_default();
            for segment in item.relative_path.split('/') {
                if !segment.is_empty() {
                    host_path.push(segment);
                }
            }
            let display_name = item
                .relative_path
                .rsplit('/')
                .next()
                .unwrap_or(&item.relative_path)
                .to_owned();
            ExportedFileRecord {
                host_path,
                display_name,
                virtual_path: item.virtual_path.clone(),
                bytes_written: item.bytes_written,
            }
        })
        .collect()
}

/// Wraps a non-empty [`StagedWorkbookPatch`] inside [`StagedSandboxPatchBox`].
pub(super) fn box_staged_patch(
    patch: StagedWorkbookPatch,
    snapshot: &Workbook,
    cleared_non_blank_cells: usize,
) -> Option<StagedSandboxPatchBox> {
    if patch.is_empty() {
        return None;
    }
    let summary_lines = patch.summary_lines();
    let requires_room_receipt = patch.requires_room_receipt();
    Some(
        StagedSandboxPatchBox::new(
            summary_lines,
            requires_room_receipt,
            patch.overwritten_non_blank_cells(snapshot),
            patch,
        )
        .with_cleared_non_blank_cells(cleared_non_blank_cells),
    )
}

/// Bridges `ai_runtime::CancelToken` to `ai_sandbox::SandboxCancel` without
/// clearing unrelated interrupts on a shared turn token.
pub(super) fn link_sandbox_cancel(cancel: &CancelToken) -> SandboxCancel {
    let sbx_cancel = SandboxCancel::new();
    if cancel.is_cancelled() {
        sbx_cancel.cancel();
    } else {
        let forwarded = sbx_cancel.clone();
        cancel.register_interrupt(move || forwarded.cancel());
    }
    sbx_cancel
}

/// Builds a [`SandboxLimits`] honoring optional per-request timeout & memory overrides.
pub(super) fn build_sandbox_limits(req: &CodeExecRequest) -> SandboxLimits {
    let mut limits = SandboxLimits::default();
    if let Some(timeout_ms) = req.timeout_ms
        && timeout_ms > 0
    {
        let clamped = timeout_ms.max(100);
        limits.wall_timeout_ms = clamped;
        limits.max_feed_duration_ms = limits.max_feed_duration_ms.min(clamped);
        if limits.idle_timeout_ms > clamped {
            limits.idle_timeout_ms = clamped;
        }
        if limits.max_turn_duration_ms > clamped {
            limits.max_turn_duration_ms = clamped;
        }
    }
    if let Some(max_mem) = req.max_memory_bytes
        && max_mem > 0
    {
        limits.max_process_memory_bytes = max_mem;
        if limits.max_memory_bytes > max_mem {
            limits.max_memory_bytes = max_mem;
        }
    }
    limits
}

/// Classifies whether a script error string came from CELLAN's image count/bytes budget.
pub(super) fn is_image_limit_error(message: &str) -> bool {
    message.contains("IMAGE_COUNT_LIMIT") || message.contains("IMAGE_BYTES_LIMIT")
}

/// Scrubs all mounted host paths recursively inside a JSON value.
pub(super) fn sanitize_json_with_mounts(val: &mut JsonValue, mounts: &ReadOnlyMounts) {
    if !mounts.has_scrub_prefixes() {
        return;
    }
    match val {
        JsonValue::String(s) => {
            mounts.sanitize_str_in_place(s);
        }
        JsonValue::Array(items) => {
            for item in items.iter_mut() {
                sanitize_json_with_mounts(item, mounts);
            }
        }
        JsonValue::Object(map) => {
            if map.keys().any(|k| mounts.needs_sanitize(k)) {
                let old_map = std::mem::take(map);
                for (mut k, mut v) in old_map {
                    mounts.sanitize_str_in_place(&mut k);
                    sanitize_json_with_mounts(&mut v, mounts);
                    map.insert(k, v);
                }
            } else {
                for v in map.values_mut() {
                    sanitize_json_with_mounts(v, mounts);
                }
            }
        }
        JsonValue::Null | JsonValue::Bool(_) | JsonValue::Number(_) => {}
    }
}

/// Wraps [`WorkbookBridge`] to enforce per-request `allow_workbook_writes` and
const SANDBOX_PROGRESS_EMIT_INTERVAL: Duration = Duration::from_millis(80);

/// `allow_disk_exports` policies and emit live [`SandboxProgressEvent`] updates.
pub(super) struct GuardedSandboxHost<'a> {
    bridge: WorkbookBridge,
    allow_workbook_writes: bool,
    allow_disk_exports: bool,
    progress: Arc<SandboxProgress>,
    label: String,
    slice_completed: Option<usize>,
    slice_total: Option<usize>,
    last_progress_emit: Option<Instant>,
    on_progress: &'a mut dyn FnMut(SandboxProgressEvent),
    /// Tracks sheet names & active sheet mirroring `WorkbookBridge` so we can
    /// accurately count non-blank cells cleared via `wb_set_cell(..., None)` / `wb_set_cells`.
    sheet_names: Vec<String>,
    active_sheet_idx: usize,
    /// Latest content write per `(sheet_idx, row, col)`: `true` if cleared to empty, `false` otherwise.
    cell_clear_state: BTreeMap<(usize, u32, u32), bool>,
}

impl<'a> GuardedSandboxHost<'a> {
    pub(super) fn new(
        bridge: WorkbookBridge,
        snapshot: &Workbook,
        active_sheet_idx: usize,
        allow_workbook_writes: bool,
        allow_disk_exports: bool,
        progress: Arc<SandboxProgress>,
        label: impl Into<String>,
        slice_completed: Option<usize>,
        slice_total: Option<usize>,
        on_progress: &'a mut dyn FnMut(SandboxProgressEvent),
    ) -> Self {
        let sheet_names = snapshot.sheets.iter().map(|s| s.name.clone()).collect();
        Self {
            bridge,
            allow_workbook_writes,
            allow_disk_exports,
            progress,
            label: label.into(),
            slice_completed,
            slice_total,
            last_progress_emit: None,
            on_progress,
            sheet_names,
            active_sheet_idx,
            cell_clear_state: BTreeMap::new(),
        }
    }

    pub(super) fn cleared_non_blank_cells(&self, snapshot: &Workbook) -> usize {
        self.cell_clear_state
            .iter()
            .filter(|&(&(si, r, c), &is_clear)| {
                is_clear
                    && snapshot
                        .sheets
                        .get(si)
                        .and_then(|sh| sh.get(r, c))
                        .is_some_and(|cell| !cell.is_blank())
            })
            .count()
    }

    fn resolve_sheet_idx_local(&self, sheet: Option<&str>) -> Option<usize> {
        match sheet_ref::given(sheet) {
            None => (self.active_sheet_idx < self.sheet_names.len()).then_some(self.active_sheet_idx),
            Some(name) => sheet_ref::find(self.sheet_names.iter().map(String::as_str), name),
        }
    }

    fn parse_row_0based(v: &JsonValue) -> Option<u32> {
        let n = v.as_i64()?;
        (n >= 1).then(|| (n - 1) as u32)
    }

    fn parse_col_0based(v: &JsonValue) -> Option<u32> {
        if let Some(n) = v.as_i64() {
            return (n >= 1).then(|| (n - 1) as u32);
        }
        let s = v.as_str()?.trim();
        if s.is_empty() || !s.bytes().all(|b| b.is_ascii_alphabetic()) {
            return None;
        }
        let mut col: u32 = 0;
        for b in s.bytes() {
            let d = u32::from(b.to_ascii_uppercase() - b'A') + 1;
            col = col.checked_mul(26)?.checked_add(d)?;
        }
        col.checked_sub(1)
    }

    fn parse_a1_cell(addr: &str) -> Option<(u32, u32)> {
        let s = addr.trim().replace('$', "");
        let split = s.bytes().position(|b| b.is_ascii_digit())?;
        if split == 0 {
            return None;
        }
        let col = Self::parse_col_0based(&JsonValue::String(s[..split].to_owned()))?;
        let row_1: u32 = s[split..].parse().ok()?;
        (row_1 >= 1).then(|| (row_1 - 1, col))
    }

    fn track_successful_mutation(&mut self, req: &HostRequest) {
        match req.name.as_str() {
            "wb_manage_sheet" => {
                let Some(op) = req.arg_str(0, "op").map(str::trim) else {
                    return;
                };
                let Some(name) = req.arg_str(1, "name") else {
                    return;
                };
                match op.to_ascii_lowercase().as_str() {
                    "create" => {
                        self.sheet_names.push(name.trim().to_owned());
                        // The bridge activates the new sheet, so later calls without a
                        // `sheet` argument target it.
                        self.active_sheet_idx = self.sheet_names.len() - 1;
                    }
                    "switch" => {
                        if let Some(si) = self.resolve_sheet_idx_local(Some(name)) {
                            self.active_sheet_idx = si;
                        }
                    }
                    "rename" => {
                        if let Some(new_name) = req.arg_str(2, "new_name").map(str::trim)
                            && let Some(si) = self.resolve_sheet_idx_local(Some(name))
                        {
                            self.sheet_names[si] = new_name.to_owned();
                        }
                    }
                    _ => {}
                }
            }
            "wb_set_cell" => {
                let Some(r) = req.param(0, "row").and_then(Self::parse_row_0based) else {
                    return;
                };
                let Some(c) = req.param(1, "col").and_then(Self::parse_col_0based) else {
                    return;
                };
                let sheet = req.arg_str(3, "sheet");
                let Some(si) = self.resolve_sheet_idx_local(sheet) else {
                    return;
                };
                let formula = req
                    .arg_str(4, "formula")
                    .map(|f| f.trim().strip_prefix('=').unwrap_or(f.trim()))
                    .filter(|f| !f.is_empty());
                let has_style = [(5, "format"), (6, "bold"), (7, "fill_hex"), (8, "font_hex")]
                    .iter()
                    .any(|&(i, key)| req.param(i, key).is_some_and(|v| !v.is_null()))
                    || WorkbookBridge::parse_host_extended_style(req.kwargs.iter())
                        .is_ok_and(|style| !style.is_empty());
                let has_runs = ["rich_runs", "runs"]
                    .iter()
                    .any(|k| req.kwargs.get(*k).is_some_and(|v| !v.is_null()));
                if formula.is_some() || has_runs {
                    self.cell_clear_state.insert((si, r, c), false);
                } else if let Some(val) = req.param(2, "value") {
                    if val.is_null() {
                        if !has_style {
                            self.cell_clear_state.insert((si, r, c), true);
                        }
                    } else if val.as_str().is_some_and(str::is_empty) {
                        // `json_to_cell_value("")` always writes `Value::Empty`, even when
                        // style kwargs are supplied on `wb_set_cell`.
                        self.cell_clear_state.insert((si, r, c), true);
                    } else {
                        self.cell_clear_state.insert((si, r, c), false);
                    }
                }
            }
            "wb_set_cells" => {
                let Some(items) = req.param(0, "edits").and_then(JsonValue::as_array) else {
                    return;
                };
                let default_si = self.resolve_sheet_idx_local(req.arg_str(1, "sheet"));
                for item in items {
                    let Some(obj) = item.as_object() else {
                        continue;
                    };
                    let si = match obj.get("sheet").and_then(JsonValue::as_str) {
                        Some(s) => self.resolve_sheet_idx_local(Some(s)),
                        None => default_si,
                    };
                    let Some(si) = si else {
                        continue;
                    };
                    let rc = if let Some(addr) = obj.get("cell").and_then(JsonValue::as_str) {
                        Self::parse_a1_cell(addr)
                    } else {
                        obj.get("row")
                            .and_then(Self::parse_row_0based)
                            .zip(obj.get("col").and_then(Self::parse_col_0based))
                    };
                    let Some((r, c)) = rc else {
                        continue;
                    };
                    let formula = obj
                        .get("formula")
                        .and_then(JsonValue::as_str)
                        .map(|f| f.trim().strip_prefix('=').unwrap_or(f.trim()))
                        .filter(|f| !f.is_empty());
                    let has_runs = ["rich_runs", "runs"]
                        .iter()
                        .any(|k| obj.get(*k).is_some_and(|v| !v.is_null()));
                    if formula.is_some() || has_runs {
                        self.cell_clear_state.insert((si, r, c), false);
                    } else if let Some(val) = obj.get("value") {
                        self.cell_clear_state.insert(
                            (si, r, c),
                            val.is_null() || val.as_str().is_some_and(str::is_empty),
                        );
                    }
                }
            }
            _ => {}
        }
    }

    pub(super) fn bridge(&self) -> &WorkbookBridge {
        &self.bridge
    }

    pub(super) fn record_reads(
        &self,
        host: &dyn WorkbookHostPort,
        revision: WorkbookRevision,
        cancel: &CancelToken,
    ) -> Result<(), String> {
        // The UI retains 64 observations. A 65th makes it fence the whole revision.
        let reads: Vec<_> = self.bridge.range_reads().take(65).collect();
        if reads.is_empty() || cancel.is_cancelled() {
            return Ok(());
        }
        host.record_sandbox_reads(revision, reads, cancel)
    }

    /// A failed observation invalidates both the response and staged edits.
    /// Create-only files have already reached disk and must remain in the receipt.
    pub(super) fn rejected_reads(
        self,
        revision: WorkbookRevision,
        error: String,
        session_reset: bool,
    ) -> Result<SliceAttemptOutcome, String> {
        let exported_files = exported_records_from_created(
            self.bridge.output_root(),
            self.bridge.exported_files(),
        );
        let unverified_exported_files = self.bridge.unverified_exported_files().to_vec();
        if exported_files.is_empty() && unverified_exported_files.is_empty() {
            return Err(error);
        }
        Ok(SliceAttemptOutcome {
            exec: CodeExecOutcome {
                ok: false,
                value: JsonValue::Null,
                stdout: String::new(),
                error: Some(error),
                error_code: Some("read_validation_failed".to_owned()),
                steering_hint: Some("已生成导出文件，暂存修改未提交。请先核对文件，不要重复导出。".to_owned()),
                elapsed_ms: self.progress.snapshot().elapsed_ms,
                host_elapsed_ms: 0,
                session_reset,
                staged_patch: None,
                exported_files,
                slice_report: None,
                extra_metadata: json!({
                    "check_partial_effects": true,
                    "unverified_exported_files": unverified_exported_files,
                }),
            },
            snapshot_revision: Some(revision),
            peak_memory_bytes: 0,
            image_payload_bytes: self.bridge.image_payload_bytes(),
            cells_written: 0,
            images_inserted: 0,
            host_calls: self.bridge.stats().host_calls,
        })
    }

    pub(super) fn into_bridge(self) -> WorkbookBridge {
        self.bridge
    }

    fn emit_progress(&mut self, force: bool) {
        if !force
            && self
                .last_progress_emit
                .is_some_and(|last| last.elapsed() < SANDBOX_PROGRESS_EMIT_INTERVAL)
        {
            return;
        }
        self.last_progress_emit = Some(Instant::now());
        let snap = self.progress.snapshot();
        (self.on_progress)(SandboxProgressEvent {
            elapsed_ms: snap.elapsed_ms,
            cells_written: snap.cells_written,
            images_inserted: snap.images_inserted,
            files_exported: snap.files_exported,
            host_calls: snap.host_calls,
            slice_completed: self.slice_completed,
            slice_total: self.slice_total,
            label: self.label.clone(),
        });
    }

    /// Emit a final progress update when a script completes after throttled host calls.
    pub(super) fn flush_progress(&mut self) {
        if self.bridge.stats().host_calls > 0 {
            self.emit_progress(true);
        }
    }
}

impl SandboxHost for GuardedSandboxHost<'_> {
    fn exported_functions(&self) -> Vec<String> {
        DEFAULT_HOST_FUNCTIONS
            .iter()
            .map(|&name| name.to_owned())
            .collect()
    }

    fn handle_call(&mut self, req: HostRequest) -> HostResponse {
        if !self.allow_workbook_writes && MUTATING_WORKBOOK_HOST_FNS.contains(&req.name.as_str()) {
            return HostResponse::permission_error(format!(
                "当前执行处于只读模式，禁止调用工作簿写入函数 '{}'",
                req.name
            ));
        }
        if !self.allow_disk_exports && DISK_EXPORT_HOST_FNS.contains(&req.name.as_str()) {
            return HostResponse::permission_error(format!(
                "当前执行未授权磁盘导出，禁止调用导出函数 '{}'",
                req.name
            ));
        }
        let track_req = matches!(
            req.name.as_str(),
            "wb_set_cell" | "wb_set_cells" | "wb_manage_sheet"
        )
        .then(|| req.clone());
        let resp = self.bridge.handle_call(req);
        if matches!(&resp, HostResponse::Ok { .. })
            && let Some(tracked) = track_req
        {
            self.track_successful_mutation(&tracked);
        }
        self.emit_progress(false);
        resp
    }
}

/// Fast in-process syntax & import preflight without spawning a subprocess.
fn standalone_monty_preflight(code: &str) -> Result<(), String> {
    if code.trim().is_empty() || code.len() > MAX_STANDALONE_CODE_BYTES {
        return Err("请提供非空且不超过 256 KiB 的脚本".to_owned());
    }
    sandbox_runtime::compile_check(code)?;
    let parsed = ruff_python_parser::parse_module(code).map_err(|e| e.to_string())?;
    for stmt in &parsed.syntax().body {
        match stmt {
            Stmt::Import(imp) => {
                for alias in &imp.names {
                    let mod_name = alias.name.as_str();
                    if sandbox_runtime::module_supported(mod_name) == Some(false) {
                        return Err(format!("ModuleNotFoundError: No module named '{mod_name}'"));
                    }
                }
            }
            Stmt::ImportFrom(imp) => {
                if imp.level == 0
                    && let Some(module) = &imp.module
                {
                    let mod_name = module.as_str();
                    if sandbox_runtime::module_supported(mod_name) == Some(false) {
                        return Err(format!("ModuleNotFoundError: No module named '{mod_name}'"));
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

// ============================================================================
// Internalized Batch/Slice Runner
// ============================================================================

/// Validated view of a [`SliceSpec`] with normalized unit label and cap.
#[derive(Clone, Debug)]
pub struct ValidatedSliceSpec {
    pub spec: SliceSpec,
    pub cap: usize,
    pub unit_label: &'static str,
}

impl ValidatedSliceSpec {
    /// Validates a [`SliceSpec`] against code references, bounds, and mount/output rules.
    pub fn validate(
        spec: &SliceSpec,
        code: &str,
        mounts: &[AttachmentRef],
        output_dir: Option<&Path>,
        allow_disk_exports: bool,
    ) -> Result<Self, String> {
        if !(1..=MAX_SLICE_TOTAL_ITEMS).contains(&spec.total)
            || !(1..=MAX_SLICE_BATCH_SIZE).contains(&spec.batch_size)
            || spec.bytes_per_item > MAX_SLICE_BYTES_PER_ITEM
            || !matches!(
                spec.unit.as_deref(),
                None | Some("items" | "files" | "images" | "rows")
            )
        {
            return Err(
                "分批参数无效：总数须在 1..=1,000,000，每批 1..=10,000，单位仅支持 items/files/images/rows"
                    .to_owned(),
            );
        }
        let base_cap = if spec.unit.as_deref() == Some("images") {
            spec.batch_size.min(MAX_SLICE_IMAGE_BATCH_SIZE)
        } else {
            spec.batch_size
        };
        let cap = base_cap.min(
            (SLICE_IMAGE_BUDGET_CAP_BYTES / spec.bytes_per_item.max(1)).max(1),
        );
        if spec.total.div_ceil(cap) > MAX_SLICE_BATCHES_LIMIT {
            return Err(format!(
                "预计批次数超过上限（最多 {MAX_SLICE_BATCHES_LIMIT} 批），请增大 batch_size 或拆分任务"
            ));
        }
        if code.trim().is_empty() || code.len() > MAX_SLICE_CODE_BYTES {
            return Err("分批脚本须非空且不超过 255 KiB".to_owned());
        }
        if !references_slice_bounds(code)
        {
            return Err("分批脚本须使用内置变量 batch_start 和 batch_end 指定当前切片区间".to_owned());
        }
        if spec.mode == SliceMode::Export {
            if !allow_disk_exports {
                return Err("导出模式的分批任务需要授权磁盘导出".to_owned());
            }
            let Some(out) = output_dir else {
                return Err("导出模式的分批任务必须指定输出目录".to_owned());
            };
            if mounts
                .iter()
                .any(|m| m.is_dir && path_is_within(out, &m.host_path))
            {
                return Err("分批导出目录不能位于只读输入目录内部，请选择独立输出目录".to_owned());
            }
        }
        let unit_label = match spec.unit.as_deref() {
            Some("files") => "个文件",
            Some("rows") => "行",
            Some("images") => "张图片",
            _ => "项",
        };
        Ok(Self {
            spec: spec.clone(),
            cap,
            unit_label,
        })
    }
}

fn references_slice_bounds(code: &str) -> bool {
    use ruff_python_ast::{Expr, ExprContext, visitor::{Visitor, walk_expr}};
    #[derive(Default)]
    struct Reads { start: bool, end: bool }
    impl<'a> Visitor<'a> for Reads {
        fn visit_expr(&mut self, expr: &'a Expr) {
            if let Expr::Name(name) = expr {
                if name.ctx == ExprContext::Load {
                    self.start |= name.id.as_str() == "batch_start";
                    self.end |= name.id.as_str() == "batch_end";
                }
            } else {
                walk_expr(self, expr);
            }
        }
    }
    let Ok(parsed) = ruff_python_parser::parse_module(code) else { return false };
    let mut reads = Reads::default();
    reads.visit_body(&parsed.syntax().body);
    reads.start && reads.end
}

/// Adaptive batch sizing rule mirroring CELLAN's proven memory/latency/image budget guards.
#[must_use]
pub fn compute_next_slice_size(
    cap: usize,
    current_chunk: usize,
    elapsed_ms: u64,
    peak_memory_bytes: usize,
    image_payload_bytes: usize,
    memory_limit_bytes: usize,
) -> usize {
    let mut next = if elapsed_ms > 4_000
        || (memory_limit_bytes > 0 && peak_memory_bytes > memory_limit_bytes / 4 * 3)
        || image_payload_bytes > SLICE_ADAPTIVE_IMAGE_SOFT_BYTES
    {
        current_chunk / 2
    } else if elapsed_ms < 1_500
        && (peak_memory_bytes == 0
            || memory_limit_bytes == 0
            || peak_memory_bytes < memory_limit_bytes / 2)
    {
        current_chunk.saturating_add(current_chunk.div_ceil(4))
    } else {
        current_chunk
    };
    if image_payload_bytes > 0 {
        let by_image = SLICE_ADAPTIVE_IMAGE_TARGET_BYTES
            .saturating_mul(current_chunk)
            / image_payload_bytes;
        next = next.min(by_image);
    }
    next.clamp(1, cap.max(1))
}

/// Result returned by a single slice invocation before per-slice commit.
#[derive(Debug)]
pub struct SliceAttemptOutcome {
    pub exec: CodeExecOutcome,
    pub snapshot_revision: Option<WorkbookRevision>,
    pub peak_memory_bytes: usize,
    pub image_payload_bytes: usize,
    pub cells_written: usize,
    pub images_inserted: usize,
    pub host_calls: usize,
}

/// Internalized multi-slice runner that handles `[batch_start, batch_end)` injection,
/// adaptive batch sizing, zero-side-effect retry on pressure (OOM/timeout/image budget),
/// per-slice transactional workbook commit via [`WorkbookHostPort`], cooperative
/// cancellation, progress reporting, and partial-effect tracking.
pub struct InternalizedSliceRunner;

impl InternalizedSliceRunner {
    /// Executes all slices of `req` sequentially using `run_slice` for each concrete
    /// `[batch_start, batch_end)` attempt.
    pub fn execute<F>(
        req: &CodeExecRequest,
        spec: &SliceSpec,
        host: &dyn WorkbookHostPort,
        cancel: &CancelToken,
        on_progress: &mut dyn FnMut(SandboxProgressEvent),
        mut run_slice: F,
    ) -> Result<CodeExecOutcome, String>
    where
        F: FnMut(
            CodeExecRequest,
            usize,
            usize,
            &mut dyn FnMut(SandboxProgressEvent),
        ) -> Result<SliceAttemptOutcome, String>,
    {
        let validated = ValidatedSliceSpec::validate(
            spec,
            &req.code,
            &req.mounts,
            req.output_dir.as_deref(),
            req.allow_disk_exports,
        )?;
        let started = Instant::now();
        let memory_limit = req
            .max_memory_bytes
            .unwrap_or_else(|| SandboxLimits::default().max_process_memory_bytes);

        let mut expected_revision = match req.expected_revision {
            Some(rev) => rev,
            None => host.current_revision()?,
        };
        let mut cursor = 0usize;
        let mut next_batch_size = validated.cap;
        let mut batches_completed = 0usize;
        let mut failed_attempts = 0usize;
        let mut consecutive_retries = 0usize;
        let mut adaptive_shrinks = 0usize;
        let mut peak_seen = 0usize;
        let mut total_cells = 0usize;
        let mut total_images = 0usize;
        let mut total_row_heights = 0usize;
        let mut total_col_widths = 0usize;
        let mut total_sheets_created = 0usize;
        let mut total_sheets_renamed = 0usize;
        let mut total_files_read = 0usize;
        let mut total_host_calls = 0usize;
        let mut total_host_elapsed_ms = 0u64;
        let mut committed_undo_ids: Vec<u64> = Vec::new();
        let mut any_mutation = false;
        let mut all_exports: Vec<ExportedFileRecord> = Vec::new();
        let mut failures: Vec<String> = Vec::new();
        let mut last_value = JsonValue::Null;
        let mut combined_stdout = String::new();
        let mut last_error: Option<String> = None;
        let mut last_error_code: Option<String> = None;
        let mut last_steering: Option<String> = None;
        let mut last_business_check: Option<JsonValue> = None;
        let mut last_ledger_check: Option<JsonValue> = None;
        let mut last_combine_check: Option<JsonValue> = None;
        let mut last_file_check: Option<JsonValue> = None;
        let mut last_list_files_warning: Option<String> = None;
        let mut check_partial_effects = false;
        let mut uncertain_export = false;

        let mut push_failure = |msg: String| {
            failed_attempts += 1;
            if failures.len() >= MAX_SLICE_FAILURE_SAMPLES {
                failures.remove(0);
            }
            failures.push(truncate_chars(&msg, 320));
        };

        while cursor < validated.spec.total {
            if cancel.is_cancelled() {
                last_error_code = Some("cancelled".to_owned());
                last_error = Some("分批执行已取消".to_owned());
                last_steering = Some("任务已按请求停止，请核对已完成区间后再决定是否继续。".to_owned());
                check_partial_effects = cursor > 0 || !all_exports.is_empty();
                break;
            }
            if batches_completed >= MAX_SLICE_BATCHES_LIMIT {
                last_error_code = Some("batch_limit".to_owned());
                last_error = Some(format!(
                    "实际执行已达到 {MAX_SLICE_BATCHES_LIMIT} 批上限，请核对已完成区间并拆分任务"
                ));
                check_partial_effects = true;
                break;
            }

            let end = (cursor.saturating_add(next_batch_size)).min(validated.spec.total);
            let chunk = end - cursor;
            let batch_num = batches_completed + 1;
            let slice_label = format!(
                "分批执行第 {} 批 ({}–{} / {}{})",
                batch_num,
                cursor + 1,
                end,
                validated.spec.total,
                validated.unit_label
            );

            on_progress(SandboxProgressEvent {
                elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                cells_written: total_cells,
                images_inserted: total_images,
                files_exported: all_exports.len(),
                host_calls: total_host_calls,
                slice_completed: Some(cursor),
                slice_total: Some(validated.spec.total),
                label: slice_label.clone(),
            });

            let injected_code = format!(
                "batch_start = {cursor}\nbatch_end = {end}\n{}",
                req.code
            );
            let slice_req = CodeExecRequest {
                expected_revision: Some(expected_revision),
                code: injected_code,
                summary: format!("{} · {}", slice_label, req.summary),
                backend: req.backend,
                mounts: req.mounts.clone(),
                output_dir: if validated.spec.mode == SliceMode::Export {
                    req.output_dir.clone()
                } else {
                    None
                },
                slice: None,
                warm_session: false,
                allow_workbook_writes: validated.spec.mode == SliceMode::Workbook
                    && req.allow_workbook_writes,
                allow_disk_exports: validated.spec.mode == SliceMode::Export
                    && req.allow_disk_exports,
                timeout_ms: req.timeout_ms,
                max_memory_bytes: req.max_memory_bytes,
            };

            let mut slice_progress = |ev: SandboxProgressEvent| {
                on_progress(SandboxProgressEvent {
                    elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    cells_written: total_cells.saturating_add(ev.cells_written),
                    images_inserted: total_images.saturating_add(ev.images_inserted),
                    files_exported: all_exports.len().saturating_add(ev.files_exported),
                    host_calls: total_host_calls.saturating_add(ev.host_calls),
                    slice_completed: Some(cursor),
                    slice_total: Some(validated.spec.total),
                    label: slice_label.clone(),
                });
            };

            let mut attempt = match run_slice(slice_req, cursor, end, &mut slice_progress) {
                Ok(a) => a,
                Err(infra_err) => {
                    push_failure(format!("第 {batch_num} 批（{}–{}）{infra_err}", cursor + 1, end));
                    last_error = Some(infra_err);
                    last_error_code = Some("worker_failed".to_owned());
                    check_partial_effects = cursor > 0 || !all_exports.is_empty();
                    break;
                }
            };

            total_host_calls = total_host_calls.saturating_add(attempt.host_calls);
            total_host_elapsed_ms =
                total_host_elapsed_ms.saturating_add(attempt.exec.host_elapsed_ms);
            peak_seen = peak_seen.max(attempt.peak_memory_bytes);
            if !attempt.exec.stdout.is_empty() {
                append_bounded_stdout(&mut combined_stdout, &attempt.exec.stdout, 32 * 1024);
            }

            let file_check_mismatch = attempt
                .exec
                .extra_metadata
                .get("file_verification")
                .or_else(|| attempt.exec.extra_metadata.get("file_check"))
                .and_then(|v| v.get("matched"))
                .and_then(JsonValue::as_bool)
                == Some(false);

            if let Some(v) = attempt
                .exec
                .extra_metadata
                .get("file_check")
                .or_else(|| attempt.exec.extra_metadata.get("file_verification"))
                && !v.is_null()
            {
                last_file_check = Some(v.clone());
            }
            if let Some(warn) = attempt
                .exec
                .extra_metadata
                .get("list_files_warning")
                .and_then(JsonValue::as_str)
                && !warn.is_empty()
            {
                last_list_files_warning = Some(warn.to_owned());
            }

            let slice_exports_count = attempt.exec.exported_files.len();
            let slice_ok = attempt.exec.ok && !file_check_mismatch;

            if slice_ok {
                // Commit staged workbook patch transactionally before advancing cursor.
                let mut slice_mutated = false;
                if let Some(patch_box) = attempt.exec.staged_patch.take() {
                    if !req.allow_workbook_writes || validated.spec.mode != SliceMode::Workbook
                        || attempt.snapshot_revision != Some(expected_revision)
                    {
                        let err = format!("第 {batch_num} 批未获写入授权或工作簿已变更，已停止提交");
                        push_failure(err.clone());
                        last_error = Some(err);
                        last_error_code = Some("commit_rejected".to_owned());
                        check_partial_effects = cursor > 0 || !all_exports.is_empty();
                        break;
                    }
                    match host.commit_staged_sandbox_patch(
                        patch_box,
                        Some(expected_revision),
                        cancel,
                    ) {
                        Ok(mut receipt) => {
                            if let CollabDeliveryStatus::PendingRoomEcho { room_tx_id, kind } =
                                receipt.collab
                            {
                                match host.await_room_receipt(room_tx_id, kind, cancel) {
                                    Ok(confirmed) => receipt = confirmed,
                                    Err(err) => {
                                        push_failure(format!(
                                            "第 {batch_num} 批协作回执失败：{err}"
                                        ));
                                        last_error = Some(err);
                                        last_error_code = Some("commit_failed".to_owned());
                                        check_partial_effects = true;
                                        break;
                                    }
                                }
                            }
                            if let CollabDeliveryStatus::RejectedByRoom { reason } = &receipt.collab
                            {
                                push_failure(format!(
                                    "第 {batch_num} 批被协作房间拒绝：{reason}"
                                ));
                                last_error = Some(reason.clone());
                                last_error_code = Some("commit_rejected".to_owned());
                                check_partial_effects = cursor > 0;
                                break;
                            }
                            // Only our own confirmed transaction can move the approval fence.
                            expected_revision = receipt.revision_after;
                            slice_mutated = receipt.mutated_workbook;
                            committed_undo_ids.extend(receipt.undo_ids);
                        }
                        Err(err) => {
                            push_failure(format!("第 {batch_num} 批提交工作簿失败：{err}"));
                            last_error = Some(err);
                            last_error_code = Some("commit_failed".to_owned());
                            check_partial_effects = cursor > 0 || !all_exports.is_empty();
                            break;
                        }
                    }
                }
                any_mutation |= slice_mutated;
                // Retire prior results only after the current batch was acknowledged.
                // Same-batch checks already reflect their read/write order in WorkbookBridge.
                if slice_mutated {
                    for check in [
                        &mut last_business_check,
                        &mut last_ledger_check,
                        &mut last_combine_check,
                    ]
                    .into_iter()
                    .flatten()
                    {
                        if check["workbook"] == true && check["stale"] != true {
                            check["stale"] = json!(true);
                            if let Some(review) = check["needs_review"].as_u64() {
                                check["needs_review"] = json!(review.saturating_add(1));
                            }
                        }
                    }
                }
                if let Some(v) = attempt.exec.extra_metadata.get("business_check")
                    && !v.is_null()
                {
                    last_business_check = Some(v.clone());
                }
                if let Some(v) = attempt.exec.extra_metadata.get("ledger_check")
                    && !v.is_null()
                {
                    last_ledger_check = Some(v.clone());
                }
                if let Some(v) = attempt.exec.extra_metadata.get("combine_check")
                    && !v.is_null()
                {
                    last_combine_check = Some(v.clone());
                }
                all_exports.extend(attempt.exec.exported_files);
                total_cells = total_cells.saturating_add(attempt.cells_written);
                total_images = total_images.saturating_add(attempt.images_inserted);
                if let Some(s) = attempt.exec.extra_metadata.get("stats") {
                    let stat_usize = |k: &str| {
                        s.get(k)
                            .and_then(JsonValue::as_u64)
                            .and_then(|n| usize::try_from(n).ok())
                            .unwrap_or(0)
                    };
                    total_row_heights = total_row_heights.saturating_add(stat_usize("row_heights_set"));
                    total_col_widths = total_col_widths.saturating_add(stat_usize("col_widths_set"));
                    total_sheets_created = total_sheets_created.saturating_add(stat_usize("sheets_created"));
                    total_sheets_renamed = total_sheets_renamed.saturating_add(stat_usize("sheets_renamed"));
                    total_files_read = total_files_read.saturating_add(stat_usize("files_read"));
                }
                last_value = attempt.exec.value;
                cursor = end;
                batches_completed += 1;
                consecutive_retries = 0;
                next_batch_size = compute_next_slice_size(
                    validated.cap,
                    chunk,
                    attempt.exec.elapsed_ms,
                    attempt.peak_memory_bytes,
                    attempt.image_payload_bytes,
                    memory_limit,
                );
                continue;
            }

            // Slice failed: check if safe, zero-side-effect adaptive downsizing retry applies.
            let err_code = if file_check_mismatch {
                "file_mismatch"
            } else {
                attempt
                    .exec
                    .error_code
                    .as_deref()
                    .unwrap_or("script_error")
            };
            let is_pressure = matches!(err_code, "memory_limit" | "timeout" | "image_limit");
            let can_retry_smaller = is_pressure
                && chunk > 1
                && slice_exports_count == 0
                && consecutive_retries < MAX_SLICE_CONSECUTIVE_RETRIES
                && !cancel.is_cancelled();

            let err_msg = if file_check_mismatch {
                "分批文件核对存在差异，已停止后续批次，请核查已提交内容".to_owned()
            } else {
                attempt
                    .exec
                    .error
                    .clone()
                    .unwrap_or_else(|| "分批脚本执行失败".to_owned())
            };
            push_failure(format!(
                "第 {batch_num} 批（{}–{}）{}",
                cursor + 1,
                end,
                err_msg
            ));

            if can_retry_smaller {
                next_batch_size = (chunk / 2).max(1);
                consecutive_retries += 1;
                adaptive_shrinks += 1;
                continue;
            }

            // Non-retryable failure or side effects may have already landed.
            all_exports.extend(attempt.exec.exported_files);
            uncertain_export = slice_exports_count > 0
                || (validated.spec.mode == SliceMode::Export
                    && matches!(err_code, "worker_failed" | "cancelled" | "timeout"));
            check_partial_effects = cursor > 0 || !all_exports.is_empty() || uncertain_export;
            last_error = Some(err_msg);
            last_error_code = Some(err_code.to_owned());
            last_steering = attempt.exec.steering_hint.or_else(|| {
                Some(if uncertain_export {
                    "导出批次中断且可能已有文件落盘，请先核对 /output 目录，切勿整批重放。"
                        .to_owned()
                } else {
                    format!(
                        "已完成 {}/{} {}，请检查报错原因后再从第 {} 项继续。",
                        cursor,
                        validated.spec.total,
                        validated.unit_label,
                        cursor + 1
                    )
                })
            });
            break;
        }

        let completed_all = cursor >= validated.spec.total && last_error.is_none();
        if !completed_all && (any_mutation || !committed_undo_ids.is_empty()) {
            check_partial_effects = true;
            let mut hint = format!(
                "分批执行已停止，已完成 {cursor}/{} {}，已有批次写入工作簿，撤销记录 {} 条。请先核对先前结果，勿从头重试。",
                validated.spec.total,
                validated.unit_label,
                committed_undo_ids.len()
            );
            if uncertain_export || !all_exports.is_empty() {
                hint.push_str("另请核对已有导出文件。");
            }
            last_steering = Some(hint);
        }
        let total_elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

        on_progress(SandboxProgressEvent {
            elapsed_ms: total_elapsed_ms,
            cells_written: total_cells,
            images_inserted: total_images,
            files_exported: all_exports.len(),
            host_calls: total_host_calls,
            slice_completed: Some(cursor),
            slice_total: Some(validated.spec.total),
            label: if completed_all {
                format!(
                    "分批执行完成（{}/{}{}，共 {} 批）",
                    cursor, validated.spec.total, validated.unit_label, batches_completed
                )
            } else {
                format!(
                    "分批执行已停止（已完成 {}/{}{}）",
                    cursor, validated.spec.total, validated.unit_label
                )
            },
        });

        let slice_report = json!({
            "mode": validated.spec.mode,
            "unit": validated.spec.unit,
            "completed": cursor,
            "total": validated.spec.total,
            "next_start": cursor,
            "batches_completed": batches_completed,
            "failed_attempts": failed_attempts,
            "adaptive_shrinks": adaptive_shrinks,
            "cells_written": total_cells,
            "images_inserted": total_images,
            "files_exported": all_exports.len(),
            "elapsed_ms": total_elapsed_ms,
            "peak_memory_bytes": peak_seen,
            "committed_undo_ids": committed_undo_ids,
            "mutated_workbook": any_mutation,
            "already_committed": true,
            "check_partial_effects": check_partial_effects,
            "uncertain_export": uncertain_export,
            "failures": failures,
        });

        let agg_stats = HostBridgeStats {
            cells_written: total_cells,
            images_inserted: total_images,
            row_heights_set: total_row_heights,
            col_widths_set: total_col_widths,
            sheets_created: total_sheets_created,
            sheets_renamed: total_sheets_renamed,
            files_exported: all_exports.len(),
            host_calls: total_host_calls,
        };
        let stats_json = build_bridge_stats_json(&agg_stats, total_files_read);

        Ok(CodeExecOutcome {
            ok: completed_all,
            value: if completed_all {
                last_value
            } else {
                json!({
                    "completed": cursor,
                    "total": validated.spec.total,
                    "next_start": cursor,
                    "batches_completed": batches_completed,
                })
            },
            stdout: combined_stdout,
            error: last_error,
            error_code: last_error_code,
            steering_hint: last_steering,
            elapsed_ms: total_elapsed_ms,
            host_elapsed_ms: total_host_elapsed_ms,
            session_reset: true,
            staged_patch: None,
            exported_files: all_exports,
            slice_report: Some(slice_report.clone()),
            extra_metadata: json!({
                "already_committed": true,
                "committed_undo_ids": committed_undo_ids,
                "mutated_workbook": any_mutation,
                "slice_report": slice_report,
                "stats": stats_json,
                "business_check": last_business_check,
                "ledger_check": last_ledger_check,
                "combine_check": last_combine_check,
                "file_check": &last_file_check,
                "file_verification": &last_file_check,
                "list_files_warning": last_list_files_warning,
            }),
        })
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_owned()
    } else {
        let mut out: String = s.chars().take(max_chars).collect();
        out.push('…');
        out
    }
}

fn append_bounded_stdout(dst: &mut String, chunk: &str, max_bytes: usize) {
    if dst.len() >= max_bytes {
        return;
    }
    if !dst.is_empty() && !dst.ends_with('\n') {
        dst.push('\n');
    }
    let rem = max_bytes.saturating_sub(dst.len());
    if chunk.len() <= rem {
        dst.push_str(chunk);
    } else {
        let cut = chunk.floor_char_boundary(rem);
        dst.push_str(&chunk[..cut]);
    }
}

// ============================================================================
// MontyBackend
// ============================================================================

#[derive(Clone, Debug, PartialEq, Eq)]
struct CachedPreflight {
    code: String,
    sheet_names: Vec<String>,
    mount_paths: Vec<PathBuf>,
    prior_shadowed: Option<BTreeSet<String>>,
    next_shadowed: BTreeSet<String>,
}

#[derive(Default)]
struct MontySessionState {
    session: Option<SandboxSession>,
    session_epoch: u64,
    mounts: Vec<MountSpec>,
    max_process_memory_bytes: usize,
    warm_has_committed_exec: bool,
    shadowed_builtins: BTreeSet<String>,
    last_exec_rollback_state: Option<(bool, BTreeSet<String>)>,
    cached_preflight: Option<CachedPreflight>,
}

/// Default built-in Python execution backend powered by CELLAN's `monty` worker.
pub struct MontyBackend {
    state: Mutex<MontySessionState>,
    // One warm owner, separate from the short lock used by reset and status.
    warm_owner: Mutex<()>,
    worker_exe: Option<PathBuf>,
    worker_args: Vec<String>,
}

impl Default for MontyBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl MontyBackend {
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: Mutex::new(MontySessionState::default()),
            warm_owner: Mutex::new(()),
            worker_exe: None,
            worker_args: Vec::new(),
        }
    }

    /// Creates a backend with an explicit worker executable / CLI argument override.
    #[must_use]
    pub fn with_worker_override(worker_exe: Option<PathBuf>, worker_args: Vec<String>) -> Self {
        Self {
            state: Mutex::new(MontySessionState::default()),
            warm_owner: Mutex::new(()),
            worker_exe,
            worker_args,
        }
    }

    /// Marks the active warm `MontyRepl` session to roll back its uncommitted
    /// bindings before the next snippet executes (e.g., if host commit failed).
    pub fn reject_last_exec(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(session) = state.session.as_mut() {
            session.reject_last_exec();
            if let Some((prev_committed, prev_shadowed)) = state.last_exec_rollback_state.take() {
                state.warm_has_committed_exec = prev_committed;
                state.shadowed_builtins = prev_shadowed;
            }
        } else {
            state.session_epoch = state.session_epoch.wrapping_add(1);
            state.warm_has_committed_exec = false;
            state.shadowed_builtins.clear();
            state.last_exec_rollback_state = None;
        }
        state.cached_preflight = None;
    }

    /// Returns `true` when a warm persistent worker process is currently alive.
    #[must_use]
    pub fn has_warm_session(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.session.as_ref().is_some_and(SandboxSession::is_alive)
    }

    fn execute_single_attempt(
        &self,
        req: &CodeExecRequest,
        host: &dyn WorkbookHostPort,
        cancel: &CancelToken,
        on_progress: &mut dyn FnMut(SandboxProgressEvent),
        run_full_preflight: bool,
        shared_snapshot: Option<&SandboxSnapshot>,
        slice_session: Option<&mut Option<(SandboxSession, usize)>>,
    ) -> Result<SliceAttemptOutcome, String> {
        let started = Instant::now();
        let _owner = if req.warm_session && slice_session.is_none() {
            Some(
                self.warm_owner
                    .try_lock()
                    .map_err(|_| "内置脚本会话正在使用，请稍后再试")?,
            )
        } else {
            None
        };
        let requested_epoch = _owner.as_ref().map(|_| {
            self.state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .session_epoch
        });
        if cancel.is_cancelled() {
            return Ok(SliceAttemptOutcome {
                exec: cancelled_outcome(0),
                snapshot_revision: None,
                peak_memory_bytes: 0,
                image_payload_bytes: 0,
                cells_written: 0,
                images_inserted: 0,
                host_calls: 0,
            });
        }

        let mount_specs = mount_specs_from_attachments(&req.mounts);
        let mount_paths: Vec<PathBuf> = mount_specs.iter().map(|m| m.host_path.clone()).collect();
        let output_spec = if req.allow_disk_exports {
            req.output_dir.clone().map(OutputDirSpec::new_lazy)
        } else {
            None
        };

        let owned_snapshot;
        let snapshot: &SandboxSnapshot = match shared_snapshot {
            Some(s) => s,
            None => {
                owned_snapshot = req.capture_snapshot(host, cancel)?;
                &owned_snapshot
            }
        };
        let snapshot_revision = snapshot.revision;
        let wb = workbook_from_snapshot(snapshot)?;
        let sheet_names: Vec<String> = wb.sheets.iter().map(|s| s.name.clone()).collect();

        let sbx_cancel = link_sandbox_cancel(cancel);
        let limits = build_sandbox_limits(req);

        // Determine warm-session prior shadowed identifiers for preflight, and consume any
        // matching preflight result already verified by `preflight_with_context`.
        let (prior_shadowed, cached_shadowed) = if run_full_preflight {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let prior = if req.warm_session {
                if state.warm_has_committed_exec
                    && state
                        .session
                        .as_ref()
                        .is_some_and(|s| s.is_alive() && s.mounts_match(&mount_specs))
                    && state.max_process_memory_bytes == limits.max_process_memory_bytes
                {
                    Some(state.shadowed_builtins.clone())
                } else {
                    None
                }
            } else {
                None
            };
            let hit = state
                .cached_preflight
                .take()
                .filter(|c| {
                    c.code == req.code
                        && c.sheet_names == sheet_names
                        && c.mount_paths == mount_paths
                        && c.prior_shadowed == prior
                })
                .map(|c| c.next_shadowed);
            (prior, hit)
        } else {
            (None, None)
        };

        let next_shadowed = if !run_full_preflight {
            None
        } else if let Some(shadowed) = cached_shadowed {
            Some(shadowed)
        } else {
            // Direct `execute` without prior `preflight_with_context`: reuse any live warm
            // session for read-only AST preflight without holding the mutex across IPC.
            let (mut warm_for_preflight, taken_epoch, taken_mounts, taken_mem) = {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let sess = state
                    .session
                    .as_mut()
                    .is_some_and(SandboxSession::ready_for_retry)
                    .then(|| state.session.take())
                    .flatten();
                (
                    sess,
                    state.session_epoch,
                    state.mounts.clone(),
                    state.max_process_memory_bytes,
                )
            };
            let preflight_res = sandbox_preflight::check_with_session(
                warm_for_preflight.as_mut(),
                &req.code,
                &sheet_names,
                &mount_paths,
                prior_shadowed,
                &sbx_cancel,
            );
            if let Some(sess) = warm_for_preflight
                && sess.is_alive()
            {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if state.session_epoch == taken_epoch && state.session.is_none() {
                    state.session = Some(sess);
                    state.mounts = taken_mounts;
                    state.max_process_memory_bytes = taken_mem;
                }
            }
            match preflight_res {
                Ok(shadowed) => Some(shadowed),
                Err(err) => {
                    let elapsed_ms =
                        u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                    let steering_hint = crate::ai_agent::sandbox_error_steering_hint(&err)
                        .unwrap_or("脚本预检未通过（尚未执行任何写入），请先修正语法、参数或工作表/文件路径。")
                        .to_owned();
                    return Ok(SliceAttemptOutcome {
                        exec: CodeExecOutcome {
                            ok: false,
                            value: JsonValue::Null,
                            stdout: String::new(),
                            error: Some(err),
                            error_code: Some("preflight_error".to_owned()),
                            steering_hint: Some(steering_hint),
                            elapsed_ms,
                            host_elapsed_ms: 0,
                            session_reset: false,
                            staged_patch: None,
                            exported_files: Vec::new(),
                            slice_report: None,
                            extra_metadata: json!({"backend": "monty", "phase": "preflight"}),
                        },
                        snapshot_revision: Some(snapshot_revision),
                        peak_memory_bytes: 0,
                        image_payload_bytes: 0,
                        cells_written: 0,
                        images_inserted: 0,
                        host_calls: 0,
                    });
                }
            }
        };

        let progress = Arc::new(SandboxProgress::new());
        let bridge = bridge_from_snapshot(snapshot, &mount_specs, output_spec.clone())?
            .with_report_history(cancel.report_history())
            .with_progress(Arc::clone(&progress))
            .with_cancel(sbx_cancel.clone());

        let mut cfg = SandboxConfig::new(req.code.clone());
        cfg.input_mounts = mount_specs.clone();
        cfg.output_dir = output_spec;
        cfg.limits = limits.clone();
        cfg.progress = Some(Arc::clone(&progress));
        cfg.worker_exe = self.worker_exe.clone();
        cfg.worker_args = self.worker_args.clone();

        let mut guarded_host = GuardedSandboxHost::new(
            bridge,
            wb,
            snapshot.active_sheet_idx,
            req.allow_workbook_writes,
            req.allow_disk_exports,
            Arc::clone(&progress),
            if req.summary.trim().is_empty() {
                "执行 Python 沙箱脚本"
            } else {
                req.summary.as_str()
            },
            None,
            None,
            on_progress,
        );

        let is_slice_session = slice_session.is_some();
        let mut session_reset = false;
        let run_res = if let Some(slot) = slice_session {
            // Persistent slice worker: reuse one SandboxSession across slices and reset REPL
            // cleanly to `Pristine` (`new_repl()`) between slices via `reject_last_exec()`.
            let reusable = slot.as_mut().is_some_and(|(s, mem)| {
                *mem == limits.max_process_memory_bytes
                    && s.ready_for_retry()
                    && s.mounts_match(&mount_specs)
            });
            if !reusable {
                if slot.take().is_some() {
                    session_reset = true;
                }
                match SandboxSession::spawn_with_worker(
                    mount_specs.clone(),
                    limits.max_process_memory_bytes,
                    self.worker_exe.clone(),
                    self.worker_args.clone(),
                ) {
                    Ok(mut session) => {
                        session.enable_background_cleanup();
                        *slot = Some((session, limits.max_process_memory_bytes));
                    }
                    Err(err) => {
                        return Ok(classify_monty_error(
                            err,
                            guarded_host.into_bridge(),
                            snapshot_revision,
                            true,
                            started,
                        ));
                    }
                }
            }
            let exec_res = slot
                .as_mut()
                .expect("slice session initialized")
                .0
                .exec(&cfg, &mut guarded_host, &sbx_cancel);
            let slice_alive = slot.as_ref().is_some_and(|(sess, _)| sess.is_alive());
            match &exec_res {
                Ok(_) | Err(SandboxError::ScriptError { .. }) if slice_alive => {
                    // Roll back REPL to its initial Pristine state before the next slice runs.
                    if let Some((sess, _)) = slot.as_mut() {
                        sess.reject_last_exec();
                    }
                }
                _ => {
                    *slot = None;
                    session_reset = true;
                }
            }
            exec_res
        } else if req.warm_session {
            // Spawn, worker IPC, and host callbacks may block. Reset only needs
            // the epoch and the parked state, never the running worker.
            let (epoch, prior, mem_matches) = {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if requested_epoch != Some(state.session_epoch) {
                    return Err("内置脚本会话已重置".into());
                }
                (
                    state.session_epoch,
                    state.session.take(),
                    state.max_process_memory_bytes == limits.max_process_memory_bytes,
                )
            };
            let had_prior = prior.is_some();
            let mut prior = prior;
            let reused = mem_matches
                && prior
                    .as_mut()
                    .is_some_and(|s| s.ready_for_retry() && s.mounts_match(&mount_specs));
            let mut session = if reused {
                prior.take().expect("checked live session")
            } else {
                drop(prior);
                session_reset |= had_prior;
                match SandboxSession::spawn_with_worker(
                    mount_specs.clone(),
                    limits.max_process_memory_bytes,
                    self.worker_exe.clone(),
                    self.worker_args.clone(),
                ) {
                    Ok(mut session) => {
                        session.enable_background_cleanup();
                        session
                    }
                    Err(err) => {
                        return Ok(classify_monty_error(
                            err,
                            guarded_host.into_bridge(),
                            snapshot_revision,
                            true,
                            started,
                        ));
                    }
                }
            };
            if self
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .session_epoch
                != epoch
            {
                return Err("内置脚本会话已重置".into());
            }
            let exec_res = session.exec(&cfg, &mut guarded_host, &sbx_cancel);
            let session_alive = session.is_alive();
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.session_epoch != epoch || state.session.is_some() {
                Err(SandboxError::Cancelled)
            } else {
                if !reused {
                    state.warm_has_committed_exec = false;
                    state.shadowed_builtins.clear();
                    state.last_exec_rollback_state = None;
                }
                if session_alive
                    && matches!(exec_res, Ok(_) | Err(SandboxError::ScriptError { .. }))
                {
                    state.session = Some(session);
                    state.mounts = mount_specs.clone();
                    state.max_process_memory_bytes = limits.max_process_memory_bytes;
                    if exec_res.is_ok() {
                        let prev_committed = state.warm_has_committed_exec;
                        let prev_shadowed = state.shadowed_builtins.clone();
                        state.last_exec_rollback_state = Some((prev_committed, prev_shadowed));
                        state.warm_has_committed_exec = true;
                        if let Some(shadowed) = next_shadowed {
                            state.shadowed_builtins = shadowed;
                        }
                    } else {
                        state.last_exec_rollback_state = None;
                    }
                } else {
                    state.warm_has_committed_exec = false;
                    state.shadowed_builtins.clear();
                    state.last_exec_rollback_state = None;
                    session_reset = true;
                }
                exec_res
            }
        } else {
            run_sandbox_subprocess(&cfg, &mut guarded_host, &sbx_cancel)
        };

        guarded_host.flush_progress();
        if let Err(err) = guarded_host.record_reads(host, snapshot_revision, cancel) {
            if req.warm_session && !is_slice_session && run_res.is_ok() {
                self.reject_last_exec();
            }
            return guarded_host.rejected_reads(snapshot_revision, err, session_reset);
        }
        // The final progress notification and read receipt can both call
        // back into reset. Never turn a retired execution into a fresh patch.
        if requested_epoch.is_some_and(|epoch| {
            self.state.lock().unwrap_or_else(|e| e.into_inner()).session_epoch != epoch
        }) {
            return Ok(classify_monty_error(
                SandboxError::Cancelled,
                guarded_host.into_bridge(),
                snapshot_revision,
                true,
                started,
            ));
        }
        let cleared_non_blank = guarded_host.cleared_non_blank_cells(wb);
        let bridge = guarded_host.into_bridge();
        match run_res {
            Ok(SandboxResult {
                value,
                stdout,
                stats,
            }) => {
                let host_stats = bridge.stats().clone();
                let files_read = bridge.successful_file_reads();
                let stats_json = build_bridge_stats_json(&host_stats, files_read);
                let image_payload_bytes = bridge.image_payload_bytes();
                let business_check = bridge.business_receipt();
                let [ledger_check, combine_check] = bridge.job_receipts();
                let file_verification = bridge.file_verification();
                let list_files_warning = bridge.list_files_warning();
                let output_root = bridge.output_root().map(Path::to_path_buf);
                let created_files = bridge.exported_files().to_vec();
                let unverified_exported_files = bridge.unverified_exported_files().to_vec();
                let exported_files =
                    exported_records_from_created(output_root.as_deref(), &created_files);
                let patch = bridge.into_patch();
                let staged_patch = box_staged_patch(patch, wb, cleared_non_blank);
                let session_reset = session_reset || stats.session_reset;

                let extra_metadata = json!({
                    "backend": "monty",
                    "stats": stats_json,
                    "suspensions": stats.suspensions,
                    "host_calls": stats.host_calls,
                    "os_calls": stats.os_calls,
                    "peak_process_memory_bytes": stats.peak_process_memory_bytes,
                    "checkpoint_dumps": stats.checkpoint_dumps,
                    "business_check": business_check,
                    "ledger_check": ledger_check,
                    "combine_check": combine_check,
                    "file_check": &file_verification,
                    "file_verification": &file_verification,
                    "list_files_warning": list_files_warning,
                    "unverified_exported_files": unverified_exported_files,
                });

                Ok(SliceAttemptOutcome {
                    exec: CodeExecOutcome {
                        ok: true,
                        value,
                        stdout,
                        error: None,
                        error_code: None,
                        steering_hint: None,
                        elapsed_ms: stats.elapsed_ms,
                        host_elapsed_ms: stats.host_elapsed_ms,
                        session_reset,
                        staged_patch,
                        exported_files,
                        slice_report: None,
                        extra_metadata,
                    },
                    snapshot_revision: Some(snapshot_revision),
                    peak_memory_bytes: stats.peak_process_memory_bytes.unwrap_or(0),
                    image_payload_bytes,
                    cells_written: host_stats.cells_written,
                    images_inserted: host_stats.images_inserted,
                    host_calls: host_stats.host_calls,
                })
            }
            Err(err) => Ok(classify_monty_error(
                err,
                bridge,
                snapshot_revision,
                session_reset,
                started,
            )),
        }
    }
}

fn cancelled_outcome(elapsed_ms: u64) -> CodeExecOutcome {
    CodeExecOutcome {
        ok: false,
        value: JsonValue::Null,
        stdout: String::new(),
        error: Some("Python 沙箱执行已取消。".to_owned()),
        error_code: Some("cancelled".to_owned()),
        steering_hint: Some("执行已被用户取消，无未提交的工作簿修改。".to_owned()),
        elapsed_ms,
        host_elapsed_ms: 0,
        session_reset: true,
        staged_patch: None,
        exported_files: Vec::new(),
        slice_report: None,
        extra_metadata: json!({"backend": "monty"}),
    }
}

fn build_bridge_stats_json(host_stats: &HostBridgeStats, files_read: usize) -> JsonValue {
    let mut stats_json = serde_json::to_value(host_stats).unwrap_or_else(|_| json!({}));
    if let Some(obj) = stats_json.as_object_mut() {
        obj.insert("files_read".to_owned(), json!(files_read));
    }
    stats_json
}

fn classify_monty_error(
    err: SandboxError,
    bridge: WorkbookBridge,
    snapshot_revision: WorkbookRevision,
    session_reset: bool,
    started: Instant,
) -> SliceAttemptOutcome {
    let host_stats = bridge.stats().clone();
    let files_read = bridge.successful_file_reads();
    let stats_json = build_bridge_stats_json(&host_stats, files_read);
    let image_payload_bytes = bridge.image_payload_bytes();
    let business_check = bridge.business_receipt();
    let [ledger_check, combine_check] = bridge.job_receipts();
    let file_verification = bridge.file_verification();
    let list_files_warning = bridge.list_files_warning();
    let output_root = bridge.output_root().map(Path::to_path_buf);
    let exported_files =
        exported_records_from_created(output_root.as_deref(), bridge.exported_files());
    let unverified_exported_files = bridge.unverified_exported_files().to_vec();
    let fallback_elapsed = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

    let (error_code, message, stdout, elapsed_ms, host_elapsed_ms, peak_mem, steering) = match err {
        SandboxError::Cancelled => (
            "cancelled",
            "Python 沙箱执行已取消。".to_owned(),
            String::new(),
            fallback_elapsed,
            0,
            0,
            "执行已被取消，工作簿未被修改。".to_owned(),
        ),
        SandboxError::Timeout {
            elapsed_ms,
            stdout,
            kind,
        } => {
            let msg = SandboxError::Timeout {
                elapsed_ms,
                stdout: String::new(),
                kind,
            }
            .user_message();
            let hint = crate::ai_agent::sandbox_error_steering_hint(&msg)
                .unwrap_or(match kind {
                    TimeoutKind::Idle => "脚本长时间无宿主进展，请缩小批大小或避免阻塞循环。",
                    TimeoutKind::Turn | TimeoutKind::Feed | TimeoutKind::Wall => {
                        "脚本执行超时，请缩小处理区间（使用 slice 参数）或减少每批计算量。"
                    }
                });
            ("timeout", msg, stdout, elapsed_ms, 0, 0, hint.to_owned())
        }
        SandboxError::MemoryLimitExceeded {
            message,
            stdout,
            stats,
        } => (
            "memory_limit",
            message,
            stdout,
            stats.elapsed_ms,
            stats.host_elapsed_ms,
            stats.peak_process_memory_bytes.unwrap_or(0),
            "超出沙箱内存上限，请缩小 batch_size 或分批读取单元格/图片。".to_owned(),
        ),
        SandboxError::ScriptError {
            message,
            stdout,
            stats,
        } => {
            let code = if is_image_limit_error(&message) {
                "image_limit"
            } else {
                "script_error"
            };
            let hint = if code == "image_limit" {
                "超出单次插图数量或总字节上限，请使用 slice 分批或降低 max_dim_px。".to_owned()
            } else if let Some(specific) = crate::ai_agent::sandbox_error_steering_hint(&message) {
                specific.to_owned()
            } else {
                "脚本运行报错，已自动回滚未提交变量和工作簿修改，请根据错误修正脚本。".to_owned()
            };
            (
                code,
                message,
                stdout,
                stats.elapsed_ms,
                stats.host_elapsed_ms,
                stats.peak_process_memory_bytes.unwrap_or(0),
                hint,
            )
        }
        SandboxError::InvalidConfig(message) => (
            "invalid_config",
            message,
            String::new(),
            fallback_elapsed,
            0,
            0,
            "沙箱配置无效，请检查脚本长度与挂载路径。".to_owned(),
        ),
        SandboxError::WorkerFailed {
            message,
            stdout,
            stats,
        } => (
            "worker_failed",
            message,
            stdout,
            stats.elapsed_ms.max(fallback_elapsed),
            stats.host_elapsed_ms,
            stats.peak_process_memory_bytes.unwrap_or(0),
            "沙箱子进程异常退出，工作簿未受影响，请重试或缩小数据规模。".to_owned(),
        ),
    };

    SliceAttemptOutcome {
        exec: CodeExecOutcome {
            ok: false,
            value: JsonValue::Null,
            stdout,
            error: Some(message),
            error_code: Some(error_code.to_owned()),
            steering_hint: Some(steering),
            elapsed_ms,
            host_elapsed_ms,
            session_reset,
            staged_patch: None,
            exported_files,
            slice_report: None,
            extra_metadata: json!({
                "backend": "monty",
                "stats": stats_json,
                "peak_process_memory_bytes": peak_mem,
                "business_check": business_check,
                "ledger_check": ledger_check,
                "combine_check": combine_check,
                "file_check": &file_verification,
                "file_verification": &file_verification,
                "list_files_warning": list_files_warning,
                "unverified_exported_files": unverified_exported_files,
            }),
        },
        snapshot_revision: Some(snapshot_revision),
        peak_memory_bytes: peak_mem,
        image_payload_bytes,
        cells_written: host_stats.cells_written,
        images_inserted: host_stats.images_inserted,
        host_calls: host_stats.host_calls,
    }
}

impl CodeExecutionBackend for MontyBackend {
    fn kind(&self) -> SandboxBackendKind {
        SandboxBackendKind::Monty
    }

    fn is_available(&self) -> bool {
        true
    }

    fn capabilities_summary(&self) -> String {
        format!(
            "Monty {} subprocess-isolated Python sandbox ({})",
            sandbox_runtime::VERSION,
            sandbox_runtime::prompt_hint()
        )
    }

    fn preflight(&self, code: &str) -> Result<(), String> {
        standalone_monty_preflight(code)
    }

    fn preflight_with_context(
        &self,
        req: &CodeExecRequest,
        sheet_names: &[String],
        cancel: &CancelToken,
    ) -> Result<(), String> {
        let _owner = if req.warm_session && req.slice.is_none() {
            Some(
                self.warm_owner
                    .try_lock()
                    .map_err(|_| "内置脚本会话正在使用，请稍后再试")?,
            )
        } else {
            None
        };
        if let Some(ref spec) = req.slice {
            ValidatedSliceSpec::validate(
                spec,
                &req.code,
                &req.mounts,
                req.output_dir.as_deref(),
                req.allow_disk_exports,
            )?;
        }
        let mount_specs = mount_specs_from_attachments(&req.mounts);
        let mount_paths: Vec<PathBuf> = mount_specs.iter().map(|m| m.host_path.clone()).collect();
        let limits = build_sandbox_limits(req);
        let (prior_shadowed, mut warm_session, taken_epoch, taken_mounts, taken_mem) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let matches_existing = state.warm_has_committed_exec
                && state
                    .session
                    .as_mut()
                    .is_some_and(|s| s.ready_for_retry() && s.mounts_match(&mount_specs))
                && state.max_process_memory_bytes == limits.max_process_memory_bytes;
            let prior = if req.warm_session && req.slice.is_none() && matches_existing {
                Some(state.shadowed_builtins.clone())
            } else {
                None
            };
            let sess = if state
                .session
                .as_mut()
                .is_some_and(SandboxSession::ready_for_retry)
            {
                state.session.take()
            } else {
                None
            };
            (
                prior,
                sess,
                state.session_epoch,
                state.mounts.clone(),
                state.max_process_memory_bytes,
            )
        };

        // If this is a warm single-shot request and no warm worker exists yet, spawn it ONCE
        // here so both `ParentMsg::Preflight` and the subsequent `ParentMsg::Exec` share it.
        let mut spawned_for_req = false;
        if warm_session.is_none() && req.warm_session && req.slice.is_none() {
            if let Ok(mut sess) = SandboxSession::spawn_with_worker(
                mount_specs.clone(),
                limits.max_process_memory_bytes,
                self.worker_exe.clone(),
                self.worker_args.clone(),
            ) {
                sess.enable_background_cleanup();
                warm_session = Some(sess);
                spawned_for_req = true;
            }
        }

        let sbx_cancel = link_sandbox_cancel(cancel);
        let res = sandbox_preflight::check_with_session(
            warm_session.as_mut(),
            &req.code,
            sheet_names,
            &mount_paths,
            prior_shadowed.clone(),
            &sbx_cancel,
        );

        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(sess) = warm_session
            && sess.is_alive()
            && state.session_epoch == taken_epoch
            && state.session.is_none()
        {
            state.session = Some(sess);
            if spawned_for_req {
                state.mounts = mount_specs;
                state.max_process_memory_bytes = limits.max_process_memory_bytes;
                state.warm_has_committed_exec = false;
                state.shadowed_builtins.clear();
                state.last_exec_rollback_state = None;
            } else {
                state.mounts = taken_mounts;
                state.max_process_memory_bytes = taken_mem;
            }
        }

        match res {
            Ok(next_shadowed) => {
                if state.session_epoch == taken_epoch {
                    state.cached_preflight = Some(CachedPreflight {
                        code: req.code.clone(),
                        sheet_names: sheet_names.to_vec(),
                        mount_paths,
                        prior_shadowed,
                        next_shadowed,
                    });
                }
                Ok(())
            }
            Err(err) => {
                state.cached_preflight = None;
                Err(err)
            }
        }
    }

    fn execute(
        &self,
        req: CodeExecRequest,
        host: &dyn WorkbookHostPort,
        cancel: &CancelToken,
        on_progress: &mut dyn FnMut(SandboxProgressEvent),
    ) -> Result<CodeExecOutcome, String> {
        if let Some(spec) = req.slice.clone() {
            // Preflight base script syntax once before running slices.
            if let Err(err) = standalone_monty_preflight(&req.code) {
                let steering_hint = crate::ai_agent::sandbox_error_steering_hint(&err)
                    .unwrap_or("分批脚本预检失败，尚未启动任何批次。")
                    .to_owned();
                return Ok(CodeExecOutcome {
                    ok: false,
                    value: JsonValue::Null,
                    stdout: String::new(),
                    error: Some(err),
                    error_code: Some("preflight_error".to_owned()),
                    steering_hint: Some(steering_hint),
                    elapsed_ms: 0,
                    host_elapsed_ms: 0,
                    session_reset: false,
                    staged_patch: None,
                    exported_files: Vec::new(),
                    slice_report: None,
                    extra_metadata: json!({"backend": "monty", "phase": "preflight"}),
                });
            }
            // Reuse ONE persistent SandboxSession (resetting REPL to Pristine between slices)
            // and ONE SandboxSnapshot across read-only Export slices.
            let mut slice_session: Option<(SandboxSession, usize)> = None;
            let shared_export_snapshot = if spec.mode == SliceMode::Export {
                Some(req.capture_snapshot(host, cancel)?)
            } else {
                None
            };
            return InternalizedSliceRunner::execute(
                &req,
                &spec,
                host,
                cancel,
                on_progress,
                |slice_req, _start, _end, progress_cb| {
                    self.execute_single_attempt(
                        &slice_req,
                        host,
                        cancel,
                        progress_cb,
                        false,
                        shared_export_snapshot.as_ref(),
                        Some(&mut slice_session),
                    )
                },
            );
        }

        let attempt =
            self.execute_single_attempt(&req, host, cancel, on_progress, true, None, None)?;
        Ok(attempt.exec)
    }

    fn reset_session(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.session_epoch = state.session_epoch.wrapping_add(1);
        state.session = None;
        state.mounts.clear();
        state.warm_has_committed_exec = false;
        state.shadowed_builtins.clear();
        state.last_exec_rollback_state = None;
        state.max_process_memory_bytes = 0;
        state.cached_preflight = None;
    }
}

// ============================================================================
// CompositeCodeBackend
// ============================================================================

/// Composite backend dispatching between built-in [`MontyBackend`] (default,
/// single-binary zero-dependency) and optional Windows OS-sandboxed
/// [`OsPythonBackend`], with automatic fallback to `MontyBackend` when external
/// Python is unavailable.
pub struct CompositeCodeBackend {
    monty: Arc<MontyBackend>,
    os_python: Option<Arc<OsPythonBackend>>,
    fallback_to_monty: bool,
}

impl CompositeCodeBackend {
    /// Creates a composite backend that automatically falls back to `MontyBackend`
    /// if `SandboxBackendKind::OsPython` is requested while unavailable.
    #[must_use]
    pub fn new(monty: Arc<MontyBackend>, os_python: Option<Arc<OsPythonBackend>>) -> Self {
        Self {
            monty,
            os_python,
            fallback_to_monty: true,
        }
    }

    /// Configures whether unavailable `OsPython` requests fall back to `Monty`
    /// (`true`) or return an explicit error (`false`).
    #[must_use]
    pub fn with_fallback_to_monty(mut self, fallback: bool) -> Self {
        self.fallback_to_monty = fallback;
        self
    }

    #[must_use]
    pub fn monty(&self) -> &Arc<MontyBackend> {
        &self.monty
    }

    #[must_use]
    pub fn os_python(&self) -> Option<&Arc<OsPythonBackend>> {
        self.os_python.as_ref()
    }

    /// Returns `true` when an external OS-sandboxed Python runtime is attached and ready.
    #[must_use]
    pub fn os_python_available(&self) -> bool {
        self.os_python
            .as_ref()
            .is_some_and(|backend| backend.is_available())
    }

    /// Non-blocking check for UI labels: returns `Some(available)` if already probed,
    /// `None` if an attached lazy OS Python backend has not been probed yet.
    #[must_use]
    pub fn os_python_cached_available(&self) -> Option<bool> {
        let Some(backend) = self.os_python.as_ref() else {
            return Some(false);
        };
        backend
            .detected_cached()
            .map(|opt| opt.is_some_and(|rt| rt.executable.is_file()))
    }
}

impl CodeExecutionBackend for CompositeCodeBackend {
    fn kind(&self) -> SandboxBackendKind {
        SandboxBackendKind::Monty
    }

    fn is_available(&self) -> bool {
        self.monty.is_available()
    }

    fn capabilities_summary(&self) -> String {
        let mut summary = self.monty.capabilities_summary();
        if let Some(os_py) = &self.os_python
            && os_py.is_available()
        {
            summary.push_str("; ");
            summary.push_str(&os_py.capabilities_summary());
        }
        summary
    }

    fn preflight(&self, code: &str) -> Result<(), String> {
        self.monty.preflight(code)
    }

    fn preflight_with_context(
        &self,
        req: &CodeExecRequest,
        sheet_names: &[String],
        cancel: &CancelToken,
    ) -> Result<(), String> {
        match req.backend {
            SandboxBackendKind::Monty => {
                self.monty.preflight_with_context(req, sheet_names, cancel)
            }
            SandboxBackendKind::OsPython => match &self.os_python {
                Some(os_py) if os_py.is_available() => {
                    os_py.preflight_with_context(req, sheet_names, cancel)
                }
                _ if self.fallback_to_monty => {
                    self.monty.preflight_with_context(req, sheet_names, cancel)
                }
                _ => Err("未启用或未检测到可用的本机隔离 Python 运行时".to_owned()),
            },
        }
    }

    fn execute(
        &self,
        mut req: CodeExecRequest,
        host: &dyn WorkbookHostPort,
        cancel: &CancelToken,
        on_progress: &mut dyn FnMut(SandboxProgressEvent),
    ) -> Result<CodeExecOutcome, String> {
        match req.backend {
            SandboxBackendKind::Monty => self.monty.execute(req, host, cancel, on_progress),
            SandboxBackendKind::OsPython => match &self.os_python {
                Some(os_py) if os_py.is_available() => {
                    let fallback_req = self.fallback_to_monty.then(|| req.clone());
                    match os_py.execute(req, host, cancel, on_progress) {
                        Ok(outcome) => Ok(outcome),
                        Err(err)
                            if super::os_python::is_app_container_unavailable_error(&err)
                                && fallback_req.is_some() =>
                        {
                            let mut monty_req = fallback_req.expect("checked");
                            monty_req.backend = SandboxBackendKind::Monty;
                            let mut outcome =
                                self.monty.execute(monty_req, host, cancel, on_progress)?;
                            if let Some(obj) = outcome.extra_metadata.as_object_mut() {
                                obj.insert("requested_backend".to_owned(), json!("os_python"));
                                obj.insert("actual_backend".to_owned(), json!("monty"));
                                obj.insert("fallback_from_os_python".to_owned(), json!(true));
                                obj.insert("fallback_reason".to_owned(), json!(err));
                            } else {
                                outcome.extra_metadata = json!({
                                    "requested_backend": "os_python",
                                    "actual_backend": "monty",
                                    "fallback_from_os_python": true,
                                    "fallback_reason": err,
                                });
                            }
                            Ok(outcome)
                        }
                        Err(err) => Err(err),
                    }
                }
                _ if self.fallback_to_monty => {
                    req.backend = SandboxBackendKind::Monty;
                    let mut outcome = self.monty.execute(req, host, cancel, on_progress)?;
                    if let Some(obj) = outcome.extra_metadata.as_object_mut() {
                        obj.insert("requested_backend".to_owned(), json!("os_python"));
                        obj.insert("actual_backend".to_owned(), json!("monty"));
                        obj.insert("fallback_from_os_python".to_owned(), json!(true));
                    } else {
                        outcome.extra_metadata = json!({
                            "requested_backend": "os_python",
                            "actual_backend": "monty",
                            "fallback_from_os_python": true,
                        });
                    }
                    Ok(outcome)
                }
                _ => Err("未启用或未检测到可用的本机隔离 Python 运行时".to_owned()),
            },
        }
    }

    fn reset_session(&self) {
        self.monty.reset_session();
        if let Some(os_py) = &self.os_python {
            os_py.reset_session();
        }
    }
}

// ============================================================================
// Unit Tests
// ============================================================================

#[cfg(test)]
mod tests {
    mod m5p2b_jobs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use sheetcore::model::{Cell, Sheet, Value, Workbook};

    use super::*;
    use crate::ai_runtime::os_python::OsPythonConfig;
    use crate::ai_runtime::patch::{
        PatchCommitReceipt, PatchCommitStats, PatchPreview, PendingRoomTxKind, WorkbookPatch,
    };
    use crate::ai_runtime::traits::{ReadQuery, StaleCheckResult, WorkbookEnvSnapshot};
    use crate::test_env::TestEnv;

    struct MockWorkbookHost {
        wb: Mutex<Workbook>,
        rev_gen: AtomicUsize,
        commit_count: AtomicUsize,
        next_undo_id: AtomicUsize,
        reads: Mutex<Vec<(usize, crate::ai_runtime::patch::CellRect, u64)>>,
        reject_reads: bool,
    }

    impl MockWorkbookHost {
        fn new_with_sample() -> Self {
            let mut wb = Workbook::new_blank();
            let mut sh = Sheet::new("Sales");
            sh.set(0, 0, Cell { value: Value::Text("Item".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("Amount".into()), formula: None });
            sh.set(1, 0, Cell { value: Value::Text("Alpha".into()), formula: None });
            sh.set(1, 1, Cell { value: Value::Number(120.0_f64), formula: None });
            sh.set(2, 0, Cell { value: Value::Text("Beta".into()), formula: None });
            sh.set(2, 1, Cell { value: Value::Number(80.0_f64), formula: None });
            wb.sheets = vec![sh];
            Self {
                wb: Mutex::new(wb),
                rev_gen: AtomicUsize::new(1),
                commit_count: AtomicUsize::new(0),
                next_undo_id: AtomicUsize::new(100),
                reads: Mutex::new(Vec::new()),
                reject_reads: false,
            }
        }

        fn commits(&self) -> usize {
            self.commit_count.load(Ordering::SeqCst)
        }
    }

    impl WorkbookHostPort for MockWorkbookHost {
        fn current_revision(&self) -> Result<WorkbookRevision, String> {
            Ok(WorkbookRevision::new(
                1,
                self.rev_gen.load(Ordering::SeqCst) as u64,
                1,
            ))
        }

        fn environment_snapshot(&self) -> Result<WorkbookEnvSnapshot, String> {
            Ok(WorkbookEnvSnapshot::default())
        }

        fn check_staleness(&self, expected: WorkbookRevision) -> Result<StaleCheckResult, String> {
            let cur = self.current_revision()?;
            Ok(StaleCheckResult {
                is_stale: cur != expected,
                current_revision: cur,
                reason: None,
            })
        }

        fn execute_read(
            &self,
            _query: ReadQuery,
            _cancel: &CancelToken,
        ) -> Result<JsonValue, String> {
            Ok(json!({}))
        }

        fn preview_patch(
            &self,
            _patch: &WorkbookPatch,
            _cancel: &CancelToken,
        ) -> Result<PatchPreview, String> {
            Err("unused in sandbox backend test".to_owned())
        }

        fn commit_patch(
            &self,
            _patch: WorkbookPatch,
            _cancel: &CancelToken,
        ) -> Result<PatchCommitReceipt, String> {
            Err("unused in sandbox backend test".to_owned())
        }

        fn capture_sandbox_snapshot(
            &self,
            _require_calculated: bool,
            _cancel: &CancelToken,
        ) -> Result<SandboxSnapshot, String> {
            let wb = self.wb.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let rev = self.current_revision()?;
            Ok(SandboxSnapshot::new(rev, true, 0, wb))
        }

        fn record_sandbox_reads(
            &self,
            revision: WorkbookRevision,
            reads: Vec<(usize, crate::ai_runtime::patch::CellRect, u64)>,
            _cancel: &CancelToken,
        ) -> Result<(), String> {
            assert_eq!(revision, self.current_revision()?);
            if self.reject_reads {
                return Err("工作簿已变更".to_owned());
            }
            self.reads.lock().unwrap().extend(reads);
            Ok(())
        }

        fn commit_staged_sandbox_patch(
            &self,
            patch: StagedSandboxPatchBox,
            _expected_revision: Option<WorkbookRevision>,
            _cancel: &CancelToken,
        ) -> Result<PatchCommitReceipt, String> {
            let boxed = patch
                .downcast::<StagedWorkbookPatch>()
                .map_err(|_| "expected StagedWorkbookPatch".to_owned())?;
            let stats = boxed.stats().clone();
            self.commit_count.fetch_add(1, Ordering::SeqCst);
            let undo_id = self.next_undo_id.fetch_add(1, Ordering::SeqCst) as u64;
            let new_gen = self.rev_gen.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(PatchCommitReceipt {
                summary: boxed.summary_lines().join("；"),
                mutated_workbook: !boxed.is_empty(),
                undo_ids: vec![undo_id],
                collab: CollabDeliveryStatus::LocalCommitted,
                revision_after: WorkbookRevision::new(1, new_gen as u64, 1),
                active_sheet: "Sales".to_owned(),
                stats: PatchCommitStats {
                    cells_written: stats.cells_written,
                    images_inserted: stats.images_inserted,
                    sheets_created: stats.sheets_created,
                    sheets_renamed: stats.sheets_renamed,
                    ..PatchCommitStats::default()
                },
                details: json!({"cells_written": stats.cells_written}),
            })
        }

        fn await_room_receipt(
            &self,
            _room_tx_id: u64,
            _kind: PendingRoomTxKind,
            _cancel: &CancelToken,
        ) -> Result<PatchCommitReceipt, String> {
            Err("unused".to_owned())
        }
    }

    fn base_req(code: &str) -> CodeExecRequest {
        CodeExecRequest {
            expected_revision: None,
            code: code.to_owned(),
            summary: "unit test".to_owned(),
            backend: SandboxBackendKind::Monty,
            mounts: Vec::new(),
            output_dir: None,
            slice: None,
            warm_session: true,
            allow_workbook_writes: true,
            allow_disk_exports: false,
            timeout_ms: Some(15_000),
            max_memory_bytes: None,
        }
    }

    #[test]
    fn monty_backend_real_execution_warm_session_and_staged_patch() {
        let _env = TestEnv::new("monty-backend-exec");
        let host = MockWorkbookHost::new_with_sample();
        let backend = MontyBackend::new();
        let cancel = CancelToken::new();

        // Preflight rejects syntax errors & unsupported third-party imports.
        assert!(backend.preflight("x = (").is_err());
        assert!(backend.preflight("import pandas as pd\n1").is_err());
        assert!(backend.preflight("x = 1 + 2\nx").is_ok());

        // Step 1: read workbook range and store variable in warm session.
        let mut events = Vec::new();
        let res1 = backend
            .execute(
                base_req(
                    "data = wb_read_range('Sales', 'A1:B3')\n\
                     total = data['values'][1][1] + data['values'][2][1]\n\
                     print('sum=', total)\n\
                     total",
                ),
                &host,
                &cancel,
                &mut |ev| events.push(ev),
            )
            .expect("monty exec 1");
        assert!(res1.ok, "unexpected error: {:?}", res1.error);
        assert_eq!(res1.value, json!(200));
        assert!(res1.stdout.contains("sum= 200"));
        assert!(res1.staged_patch.is_none());
        let rect = (0, 0, 2, 1);
        let hash = crate::ai_agent::python_range_hash(&host.wb.lock().unwrap(), 0, rect);
        assert_eq!(*host.reads.lock().unwrap(), vec![(0, rect, hash)]);
        assert!(!events.is_empty());
        assert!(backend.has_warm_session());

        // Step 2: reuse warm variable `total` and write back to workbook -> StagedWorkbookPatch.
        let res2 = backend
            .execute(
                base_req("wb_set_cell(4, 2, total, sheet='Sales')\n{'written': total}"),
                &host,
                &cancel,
                &mut |_| {},
            )
            .expect("monty exec 2");
        assert!(res2.ok, "unexpected error: {:?}", res2.error);
        assert_eq!(res2.value, json!({"written": 200}));
        let patch_box = res2
            .staged_patch
            .expect("write should produce StagedSandboxPatchBox");
        let receipt = host
            .commit_staged_sandbox_patch(patch_box, None, &cancel)
            .expect("commit staged patch");
        assert!(receipt.mutated_workbook);
        assert_eq!(receipt.stats.cells_written, 1);

        // Step 3: read-only policy blocks wb_set_cell cleanly without mutating.
        let mut ro_req = base_req("wb_set_cell(5, 1, 'blocked', sheet='Sales')");
        ro_req.allow_workbook_writes = false;
        let res3 = backend
            .execute(ro_req, &host, &cancel, &mut |_| {})
            .expect("monty exec 3");
        assert!(!res3.ok);
        assert_eq!(res3.error_code.as_deref(), Some("script_error"));
        assert!(res3.staged_patch.is_none());

        // Step 4: literal preflight catches nonexistent sheet before running.
        let res4 = backend
            .execute(
                base_req("wb_read_range(sheet='DoesNotExist')"),
                &host,
                &cancel,
                &mut |_| {},
            )
            .expect("monty preflight");
        assert!(!res4.ok);
        assert_eq!(res4.error_code.as_deref(), Some("preflight_error"));

        backend.reset_session();
        assert!(!backend.has_warm_session());
    }

    #[test]
    fn monty_backend_internalized_slice_runner_commits_every_slice() {
        let _env = TestEnv::new("monty-backend-slice");
        let host = MockWorkbookHost::new_with_sample();
        let backend = MontyBackend::new();
        let cancel = CancelToken::new();

        let mut req = base_req(
            "edits = [{'row': i + 4, 'col': 1, 'value': f'row-{i}'} for i in range(batch_start, batch_end)]\n\
             wb_set_cells(edits, sheet='Sales')\n\
             {'from': batch_start, 'to': batch_end}",
        );
        req.slice = Some(SliceSpec {
            total: 5,
            batch_size: 2,
            mode: SliceMode::Workbook,
            unit: Some("rows".to_owned()),
            bytes_per_item: 0,
        });

        let mut progress_log = Vec::new();
        let outcome = backend
            .execute(req, &host, &cancel, &mut |ev| progress_log.push(ev))
            .expect("sliced execution");
        assert!(outcome.ok, "slice failed: {:?}", outcome.error);
        assert!(outcome.staged_patch.is_none(), "slices commit per-slice");
        let report = outcome.slice_report.expect("slice_report present");
        assert_eq!(report["completed"], json!(5));
        assert_eq!(report["total"], json!(5));
        assert_eq!(report["cells_written"], json!(5));
        assert!(host.commits() >= 2);
        assert!(!progress_log.is_empty());
        assert_eq!(progress_log.last().unwrap().slice_completed, Some(5));
        assert_eq!(progress_log.last().unwrap().slice_total, Some(5));
    }

    #[test]
    fn monty_slices_retry_pressure_at_committed_cursor_without_replay() {
        let _env = TestEnv::new("monty-slice-retry");
        let host = MockWorkbookHost::new_with_sample();
        let backend = MontyBackend::new();
        let cancel = CancelToken::new();
        let req = base_req(
            "for i in range(batch_start, batch_end):\n    wb_set_cell(i + 4, 1, i)\n[batch_start, batch_end]",
        );
        let spec = SliceSpec {
            total: 8,
            batch_size: 4,
            mode: SliceMode::Workbook,
            unit: Some("rows".to_owned()),
            bytes_per_item: 0,
        };
        let mut attempts = Vec::new();
        let mut session = None;
        let outcome = InternalizedSliceRunner::execute(
            &req,
            &spec,
            &host,
            &cancel,
            &mut |_| {},
            |slice, start, end, progress| {
                attempts.push((start, end, host.commits()));
                assert_eq!(slice.expected_revision, Some(host.current_revision()?));
                if (start, end) == (4, 8) {
                    // Inject pressure only after one commit. No large allocation or restart.
                    let snapshot = slice.capture_snapshot(&host, &cancel)?;
                    return Ok(classify_monty_error(
                        SandboxError::MemoryLimitExceeded {
                            message: "simulated second-batch pressure".to_owned(),
                            stdout: String::new(),
                            stats: Default::default(),
                        },
                        bridge_from_snapshot(&snapshot, &[], None)?,
                        snapshot.revision,
                        true,
                        Instant::now(),
                    ));
                }
                let mut attempt = backend.execute_single_attempt(
                    &slice, &host, &cancel, progress, false, None, Some(&mut session),
                )?;
                assert!(attempt.exec.ok, "{:?}", attempt.exec.error);
                assert_eq!(attempt.exec.value, json!([start, end]));
                assert!(attempt.exec.staged_patch.is_some());
                assert_eq!(attempt.cells_written, end - start);
                // Keep the adaptive policy neutral on successes, independent of machine load.
                attempt.exec.elapsed_ms = 2_000;
                attempt.peak_memory_bytes = 0;
                Ok(attempt)
            },
        )
        .unwrap();

        assert!(outcome.ok, "{:?}", outcome.error);
        assert_eq!(attempts, [(0, 4, 0), (4, 8, 1), (4, 6, 1), (6, 8, 2)]);
        assert_eq!(host.commits(), 3);
        let report = outcome.slice_report.unwrap();
        assert_eq!(report["committed_undo_ids"], json!([100, 101, 102]));
        assert_eq!(report["batches_completed"], 3);
        assert_eq!(report["failed_attempts"], 1);
        assert_eq!(report["adaptive_shrinks"], 1);
        assert_eq!(report["completed"], 8);
        assert_eq!(report["next_start"], 8);
        assert_eq!(report["cells_written"], 8);
    }

    #[test]
    fn monty_slices_keep_failed_export_receipts_and_stop_on_file_mismatch() {
        let env = TestEnv::new("monty-slice-exports");
        let input = env.path("input");
        std::fs::create_dir(&input).unwrap();
        std::fs::write(input.join("amount.txt"), "21").unwrap();
        std::fs::write(input.join("other.txt"), "30").unwrap();
        let host = MockWorkbookHost::new_with_sample();
        for (dir, second_batch, error) in [
            ("complete", "pass", None),
            ("failed", "1 / 0", Some("script_error")),
            (
                "mismatch",
                "verify_files([source, '/input/other.txt'], kind='reads')",
                Some("file_mismatch"),
            ),
        ] {
            let out = env.path(dir);
            std::fs::create_dir(&out).unwrap();
            // verify_files checks this script's input coverage. Reopen each output separately.
            let mut req = base_req(&format!(
                r#"source = '/input/amount.txt'
amount = int(read_text(source))
export_new_xlsx(str(batch_start) + '.xlsx', {{'Sales': [[amount, batch_end]]}})
verify_files([source], kind='reads')
if batch_start == 1:
    {second_batch}"#
            ));
            req.mounts = vec![AttachmentRef {
                host_path: input.clone(),
                virtual_path: "/input".to_owned(),
                is_dir: true,
            }];
            req.output_dir = Some(out.clone());
            req.allow_workbook_writes = false;
            req.allow_disk_exports = true;
            req.slice = Some(SliceSpec {
                total: 3,
                batch_size: 1,
                mode: SliceMode::Export,
                unit: Some("files".to_owned()),
                bytes_per_item: 0,
            });
            let outcome = MontyBackend::new()
                .execute(req, &host, &CancelToken::new(), &mut |_| {})
                .unwrap();
            assert_eq!(outcome.error_code.as_deref(), error, "{dir}: {:?}", outcome.error);
            assert_eq!(outcome.ok, error.is_none());
            let mismatch = error == Some("file_mismatch");
            let check = &outcome.extra_metadata["file_check"];
            assert_eq!(check["matched"], !mismatch);
            assert_eq!(check["reads"]["actual_count"], 1);
            assert_eq!(check["reads"]["missing_count"], usize::from(mismatch));

            let report = outcome.slice_report.unwrap();
            let completed = if error.is_some() { 1 } else { 3 };
            let files = if error.is_some() { 2 } else { 3 };
            assert_eq!(report["completed"], completed);
            assert_eq!(report["next_start"], completed);
            assert_eq!(report["batches_completed"], completed);
            assert_eq!(report["failed_attempts"], usize::from(error.is_some()));
            assert_eq!(report["adaptive_shrinks"], 0);
            assert_eq!(report["check_partial_effects"], error.is_some());
            assert_eq!(report["uncertain_export"], error.is_some());
            assert_eq!(report["files_exported"], files);
            assert_eq!(host.commits(), 0);
            assert_eq!(outcome.exported_files.len(), files);
            assert_eq!(std::fs::read_dir(&out).unwrap().count(), files);
            for (i, receipt) in outcome.exported_files.iter().enumerate() {
                assert_eq!(receipt.display_name, format!("{i}.xlsx"));
                let path = out.join(&receipt.display_name);
                assert_eq!(receipt.bytes_written as u64, std::fs::metadata(&path).unwrap().len());
                let wb = sheetcore::xlsx::load(&path).unwrap();
                assert_eq!(wb.sheet(0).value(0, 0), Value::Number(21.0));
                assert_eq!(wb.sheet(0).value(0, 1), Value::Number((i + 1) as f64));
            }
        }
    }

    #[test]
    fn sliced_workbook_execution_rejects_intervening_edits() {
        let _env = TestEnv::new("monty-slice-stale");
        let host = MockWorkbookHost::new_with_sample();
        let backend = MontyBackend::new();
        let cancel = CancelToken::new();
        let mut req = base_req(
            "edits = [{'row': i + 4, 'col': 1, 'value': i} for i in range(batch_start, batch_end)]\nwb_set_cells(edits, sheet='Sales')",
        );
        req.expected_revision = Some(host.current_revision().unwrap());
        req.slice = Some(SliceSpec {
            total: 5,
            batch_size: 2,
            mode: SliceMode::Workbook,
            unit: Some("rows".to_owned()),
            bytes_per_item: 0,
        });
        let mut changed = false;
        let outcome = backend.execute(req, &host, &cancel, &mut |_| {
            if host.commits() == 1 && !changed {
                host.rev_gen.fetch_add(1, Ordering::SeqCst);
                changed = true;
            }
        }).unwrap();
        assert!(changed && !outcome.ok);
        assert!(outcome.error.unwrap().contains("工作簿已变更"));
        assert_eq!(host.commits(), 1);
        let report = outcome.slice_report.unwrap();
        assert_eq!(report["completed"], json!(2));
        assert_eq!(report["committed_undo_ids"], json!([100]));
        assert_eq!(report["check_partial_effects"], json!(true));
    }

    #[test]
    fn internalized_slice_runner_adaptive_shrink_and_cancellation() {
        let host = MockWorkbookHost::new_with_sample();
        let cancel = CancelToken::new();

        let req = base_req("res = [batch_start, batch_end]");
        let spec = SliceSpec {
            total: 6,
            batch_size: 4,
            mode: SliceMode::Workbook,
            unit: Some("items".to_owned()),
            bytes_per_item: 0,
        };

        // Simulate memory_limit when chunk > 2, succeeding once shrunk to <= 2.
        let mut attempts = Vec::new();
        let outcome = InternalizedSliceRunner::execute(
            &req,
            &spec,
            &host,
            &cancel,
            &mut |_| {},
            |_slice_req, start, end, _cb| {
                let chunk = end - start;
                attempts.push((start, end));
                if chunk > 2 {
                    Ok(SliceAttemptOutcome {
                        exec: CodeExecOutcome {
                            ok: false,
                            value: JsonValue::Null,
                            stdout: String::new(),
                            error: Some("MemoryError: simulated OOM".to_owned()),
                            error_code: Some("memory_limit".to_owned()),
                            steering_hint: None,
                            elapsed_ms: 500,
                            host_elapsed_ms: 0,
                            session_reset: true,
                            staged_patch: None,
                            exported_files: Vec::new(),
                            slice_report: None,
                            extra_metadata: json!({}),
                        },
                        snapshot_revision: Some(WorkbookRevision::new(1, 1, 1)),
                        peak_memory_bytes: 200 * 1024 * 1024,
                        image_payload_bytes: 0,
                        cells_written: 0,
                        images_inserted: 0,
                        host_calls: 0,
                    })
                } else {
                    Ok(SliceAttemptOutcome {
                        exec: CodeExecOutcome {
                            ok: true,
                            value: json!([start, end]),
                            stdout: String::new(),
                            error: None,
                            error_code: None,
                            steering_hint: None,
                            elapsed_ms: 2_000,
                            host_elapsed_ms: 10,
                            session_reset: false,
                            staged_patch: None,
                            exported_files: Vec::new(),
                            slice_report: None,
                            extra_metadata: json!({}),
                        },
                        snapshot_revision: Some(WorkbookRevision::new(1, 1, 1)),
                        peak_memory_bytes: 16 * 1024 * 1024,
                        image_payload_bytes: 0,
                        cells_written: chunk,
                        images_inserted: 0,
                        host_calls: 1,
                    })
                }
            },
        )
        .expect("adaptive shrink should complete");

        assert!(outcome.ok);
        assert_eq!(attempts, vec![(0, 4), (0, 2), (2, 4), (4, 6)]);
        let report = outcome.slice_report.expect("slice report");
        assert_eq!(report["adaptive_shrinks"], json!(1));
        assert_eq!(report["failed_attempts"], json!(1));
        assert_eq!(report["completed"], json!(6));

        // Now verify cooperative cancellation halts cleanly with partial-effect tracking.
        let cancel2 = CancelToken::new();
        let cancel2_trigger = cancel2.clone();
        let outcome2 = InternalizedSliceRunner::execute(
            &req,
            &spec,
            &host,
            &cancel2,
            &mut |_| {},
            |_slice_req, start, end, _cb| {
                // Cancel after first slice completes.
                cancel2_trigger.cancel();
                Ok(SliceAttemptOutcome {
                    exec: CodeExecOutcome {
                        ok: true,
                        value: json!([start, end]),
                        stdout: String::new(),
                        error: None,
                        error_code: None,
                        steering_hint: None,
                        elapsed_ms: 100,
                        host_elapsed_ms: 5,
                        session_reset: false,
                        staged_patch: None,
                        exported_files: Vec::new(),
                        slice_report: None,
                        extra_metadata: json!({}),
                    },
                    snapshot_revision: Some(WorkbookRevision::new(1, 1, 1)),
                    peak_memory_bytes: 0,
                    image_payload_bytes: 0,
                    cells_written: end - start,
                    images_inserted: 0,
                    host_calls: 1,
                })
            },
        )
        .expect("cancelled slice returns outcome");

        assert!(!outcome2.ok);
        assert_eq!(outcome2.error_code.as_deref(), Some("cancelled"));
        let report2 = outcome2.slice_report.expect("cancel report");
        assert_eq!(report2["completed"], json!(4));
        assert_eq!(report2["next_start"], json!(4));
        assert_eq!(report2["check_partial_effects"], json!(true));
    }

    #[test]
    fn composite_backend_falls_back_to_monty_when_os_python_unavailable() {
        let _env = TestEnv::new("composite-fallback");
        let host = MockWorkbookHost::new_with_sample();
        let monty = Arc::new(MontyBackend::new());
        let missing_os_py = Arc::new(OsPythonBackend::new(OsPythonConfig {
            python_exe: Some(PathBuf::from("Z:\\nonexistent\\python.exe")),
            ..OsPythonConfig::default()
        }));
        assert!(!missing_os_py.is_available());

        let composite = CompositeCodeBackend::new(Arc::clone(&monty), Some(Arc::clone(&missing_os_py)));
        let cancel = CancelToken::new();
        let mut req = base_req("40 + 2");
        req.backend = SandboxBackendKind::OsPython;
        let out = composite
            .execute(req.clone(), &host, &cancel, &mut |_| {})
            .expect("fallback execution");
        assert!(out.ok);
        assert_eq!(out.value, json!(42));
        assert_eq!(out.extra_metadata["fallback_from_os_python"], json!(true));
        assert_eq!(out.extra_metadata["actual_backend"], json!("monty"));

        // Strict mode without fallback returns explicit error.
        let strict = CompositeCodeBackend::new(monty, Some(missing_os_py))
            .with_fallback_to_monty(false);
        assert!(strict.execute(req, &host, &cancel, &mut |_| {}).is_err());
    }

    #[test]
    fn monty_backend_records_stats_files_read_and_check_receipts() {
        let env = TestEnv::new("monty-receipts");
        let mount_dir = env.path("input_data");
        std::fs::create_dir_all(&mount_dir).expect("create mount dir");
        std::fs::write(mount_dir.join("notes.txt"), "hello world").expect("write sample file");

        let host = MockWorkbookHost::new_with_sample();
        let monty = MontyBackend::new();
        let cancel = CancelToken::new();

        // 1. Successful run reading mounted file & verifying files populates stats.files_read + file_check.
        let mut req_ok = base_req(
            "txt = read_text('/input/notes.txt')\nverify_files(['/input/notes.txt'], kind='reads')\nlen(txt)",
        );
        req_ok.mounts = vec![AttachmentRef {
            host_path: mount_dir.clone(),
            virtual_path: "/input".to_owned(),
            is_dir: true,
        }];
        let out_ok = monty
            .execute(req_ok, &host, &cancel, &mut |_| {})
            .expect("monty execution should succeed");
        assert!(out_ok.ok, "error={:?}", out_ok.error);
        assert_eq!(out_ok.value, json!(11));
        assert_eq!(out_ok.extra_metadata["stats"]["files_read"], json!(1));
        assert_eq!(out_ok.extra_metadata["file_check"]["matched"], json!(true));
        assert!(out_ok.extra_metadata.get("business_check").is_some());
        assert!(out_ok.extra_metadata.get("ledger_check").is_some());
        assert!(out_ok.extra_metadata.get("combine_check").is_some());

        // 2. Failing run after a read still records stats.files_read and check fields in extra_metadata.
        let mut req_err = base_req(
            "read_text('/input/notes.txt')\nverify_files(['/input/notes.txt'], kind='reads')\n1 / 0",
        );
        req_err.mounts = vec![AttachmentRef {
            host_path: mount_dir,
            virtual_path: "/input".to_owned(),
            is_dir: true,
        }];
        let out_err = monty
            .execute(req_err, &host, &cancel, &mut |_| {})
            .expect("error returns CodeExecOutcome");
        assert!(!out_err.ok);
        assert_eq!(out_err.extra_metadata["stats"]["files_read"], json!(1));
        assert_eq!(out_err.extra_metadata["file_check"]["matched"], json!(true));
        assert!(out_err.extra_metadata.get("business_check").is_some());
        assert!(out_err.extra_metadata.get("ledger_check").is_some());
        assert!(out_err.extra_metadata.get("combine_check").is_some());

        // 3. Contextual preflight rejects invalid 0-based coordinates and missing sheets before confirmation.
        let bad_coord = base_req("wb_set_cell(1, 1, 100)\nwb_set_cell(row=0, col=2, value=1)");
        let coord_err = monty
            .preflight_with_context(&bad_coord, &["Sales".to_owned()], &cancel)
            .expect_err("0-based row must fail contextual preflight");
        assert!(coord_err.contains("行号"), "unexpected err: {coord_err}");

        let bad_sheet = base_req("wb_read_range(sheet='MissingSheet')");
        let sheet_err = monty
            .preflight_with_context(&bad_sheet, &["Sales".to_owned()], &cancel)
            .expect_err("missing sheet must fail contextual preflight");
        assert!(sheet_err.contains("wb_sheets"), "unexpected err: {sheet_err}");

        // A concurrent edit after dispatch invalidates the script result, not its export receipt.
        let mut host = host;
        host.reject_reads = true;
        let mut req = base_req(
            "wb_read_range('Sales', 'A1:B3')\nwb_set_cell(4, 1, 'stale')\nexport_new_xlsx('audit.xlsx', {'S': [['x']]})",
        );
        req.allow_disk_exports = true;
        req.output_dir = Some(env.path("output"));
        let rejected = monty.execute(req, &host, &cancel, &mut |_| {}).unwrap();
        assert!(!rejected.ok && rejected.staged_patch.is_none());
        assert_eq!(rejected.error_code.as_deref(), Some("read_validation_failed"));
        assert_eq!(rejected.exported_files.len(), 1);
        assert!(rejected.exported_files[0].host_path.is_file());
    }

    #[test]
    fn guarded_sandbox_host_counts_cleared_non_blank_cells_without_style_only_false_positives() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(10.0), formula: None }); // A1 non-blank
        wb.sheets[0].set(0, 1, Cell { value: Value::Text("keep".into()), formula: None }); // B1 non-blank
        wb.sheets[0].set(0, 2, Cell { value: Value::Number(30.0), formula: None }); // C1 non-blank
        wb.sheets[0].set(0, 3, Cell { value: Value::Number(40.0), formula: None }); // D1 non-blank
        wb.sheets[0].set(0, 5, Cell { value: Value::Text("wipe-empty-str".into()), formula: None }); // F1 non-blank
        wb.sheets[0].set(0, 6, Cell { value: Value::Text("wipe-empty-str-styled".into()), formula: None }); // G1 non-blank
        wb.sheets[0].set(0, 7, Cell { value: Value::Text("wipe-batch-empty-str".into()), formula: None }); // H1 non-blank

        let bridge = WorkbookBridge::from_workbook(&wb, 0, &[], None).unwrap();
        let progress = Arc::new(SandboxProgress::new());
        let mut nop = |_ev: SandboxProgressEvent| {};
        let mut host = GuardedSandboxHost::new(
            bridge,
            &wb,
            0,
            true,
            false,
            progress,
            "clear-track",
            None,
            None,
            &mut nop,
        );

        // 1. Clear non-blank A1 via wb_set_cell(1, 1, None) -> counts as 1.
        let r1 = host.handle_call(HostRequest {
            name: "wb_set_cell".to_owned(),
            args: vec![json!(1), json!(1), JsonValue::Null],
            kwargs: BTreeMap::new(),
        });
        assert!(matches!(r1, HostResponse::Ok { .. }));

        // 2. Style-only wb_set_cell(1, 2, None, fill_hex="#FFF8E1") on non-blank B1 -> NOT a clear.
        let mut kw_style = BTreeMap::new();
        kw_style.insert("fill_hex".to_owned(), json!("#FFF8E1"));
        let r2 = host.handle_call(HostRequest {
            name: "wb_set_cell".to_owned(),
            args: vec![json!(1), json!(2), JsonValue::Null],
            kwargs: kw_style.clone(),
        });
        assert!(matches!(r2, HostResponse::Ok { .. }));

        // 3. Clear blank cell E1 -> NOT a non-blank clear.
        let r3 = host.handle_call(HostRequest {
            name: "wb_set_cell".to_owned(),
            args: vec![json!(1), json!(5), JsonValue::Null],
            kwargs: BTreeMap::new(),
        });
        assert!(matches!(r3, HostResponse::Ok { .. }));

        // 4. Clear C1 then rewrite C1 with a value -> final state is NOT cleared; clear D1 via wb_set_cells.
        let r4 = host.handle_call(HostRequest {
            name: "wb_set_cells".to_owned(),
            args: vec![json!([
                {"cell": "C1", "value": null},
                {"cell": "C1", "value": 99},
                {"cell": "D1", "value": null}
            ])],
            kwargs: BTreeMap::new(),
        });
        assert!(matches!(r4, HostResponse::Ok { .. }));

        // 5. Empty string `""` clears F1 (bare), G1 (even with fill_hex!), and H1 (via wb_set_cells).
        let r5 = host.handle_call(HostRequest {
            name: "wb_set_cell".to_owned(),
            args: vec![json!(1), json!(6), json!("")],
            kwargs: BTreeMap::new(),
        });
        assert!(matches!(r5, HostResponse::Ok { .. }));
        let r6 = host.handle_call(HostRequest {
            name: "wb_set_cell".to_owned(),
            args: vec![json!(1), json!(7), json!("")],
            kwargs: kw_style,
        });
        assert!(matches!(r6, HostResponse::Ok { .. }));
        let r7 = host.handle_call(HostRequest {
            name: "wb_set_cells".to_owned(),
            args: vec![json!([
                {"cell": "H1", "value": ""},
                {"cell": "I1", "value": ""}
            ])],
            kwargs: BTreeMap::new(),
        });
        assert!(matches!(r7, HostResponse::Ok { .. }));

        // Any other formatting leaves B1's content too, and rich text replaces it.
        for (key, value) in [("italic", json!(true)), ("style", json!({"halign": "center"}))] {
            let resp = host.handle_call(HostRequest {
                name: "wb_set_cell".to_owned(),
                args: vec![json!(1), json!(2), JsonValue::Null],
                kwargs: BTreeMap::from([(key.to_owned(), value)]),
            });
            assert!(matches!(resp, HostResponse::Ok { .. }));
        }
        let resp = host.handle_call(HostRequest {
            name: "wb_set_cells".to_owned(),
            args: vec![json!([{"cell": "B1", "value": null, "rich_runs": [{"text": "新", "bold": true}]}])],
            kwargs: BTreeMap::new(),
        });
        assert!(matches!(resp, HostResponse::Ok { .. }));

        // 6. Creating a sheet activates it: writing A1 there must not hide the earlier clear of A1.
        for (name, args) in [
            ("wb_manage_sheet", vec![json!("create"), json!("New")]),
            ("wb_set_cell", vec![json!(1), json!(1), json!("x")]),
            // Clearing a coordinate on the new blank sheet is not a clear of the old one (B1).
            ("wb_set_cell", vec![json!(1), json!(2), JsonValue::Null]),
        ] {
            let resp = host.handle_call(HostRequest {
                name: name.to_owned(),
                args,
                kwargs: BTreeMap::new(),
            });
            assert!(matches!(resp, HostResponse::Ok { .. }));
        }

        // A1, D1, F1, G1, and H1 remain cleared non-blank cells (B1 style-only, C1 rewritten, E1/I1 originally blank).
        assert_eq!(host.cleared_non_blank_cells(&wb), 5);
    }

    mod m5p3b_tests {
        use super::*;
        use crate::ai_sandbox::fs_guard::post_write_verify_test_hook;
        use crate::ai_sandbox::watchdog_test_hooks;

        #[test]
        fn m5p3b_854_warm_and_slice_backends_report_session_reset_and_drop_dead_session() {
            let _env = TestEnv::new("m5p3b-854-backend");
            let host = MockWorkbookHost::new_with_sample();
            let backend = MontyBackend::new();
            let cancel = CancelToken::new();

            // 1. Seed warm variable in persistent session.
            let r1 = backend
                .execute(base_req("warm_val = 123\nwarm_val"), &host, &cancel, &mut |_| {})
                .expect("warm seed exec");
            assert!(r1.ok);
            assert_eq!(r1.value, json!(123));
            assert!(!r1.session_reset);
            assert!(backend.has_warm_session());

            // 2. Finished races with watchdog wall timeout -> ok == true, MUST report session_reset
            //    AND drop the dead session (never park a dead worker in backend state).
            {
                let _race = watchdog_test_hooks::inject_finished_wall_timeout_race();
                let r2 = backend
                    .execute(base_req("warm_val + 7"), &host, &cancel, &mut |_| {})
                    .expect("raced warm exec");
                assert!(r2.ok, "unexpected error: {:?}", r2.error);
                assert_eq!(r2.value, json!(130));
                assert!(
                    r2.session_reset,
                    "warm backend must report session_reset when Finished races with timeout teardown"
                );
                assert!(
                    !backend.has_warm_session(),
                    "dead worker session must not be parked back into warm state"
                );
            }

            // 3. Subsequent warm call starts a clean replacement session (old `warm_val` is gone)
            //    and does NOT falsely report a second reset since state.session was already cleared.
            let r3 = backend
                .execute(
                    base_req(
                        "try:\n    _ = warm_val\n    found = True\nexcept NameError:\n    found = False\nfound",
                    ),
                    &host,
                    &cancel,
                    &mut |_| {},
                )
                .expect("post-reset exec");
            assert!(r3.ok, "unexpected error: {:?}", r3.error);
            assert_eq!(r3.value, json!(false));
            assert!(!r3.session_reset);
            assert!(backend.has_warm_session());

            // 4. ScriptError racing with watchdog idle timeout also drops the dead session and
            //    sets session_reset == true.
            {
                let _race = watchdog_test_hooks::inject_finished_idle_timeout_race();
                let r4 = backend
                    .execute(base_req("1 / 0"), &host, &cancel, &mut |_| {})
                    .expect("raced script error");
                assert!(!r4.ok);
                assert_eq!(r4.error_code.as_deref(), Some("script_error"));
                assert!(r4.session_reset);
                assert!(!backend.has_warm_session());
            }

            // 5. Slice session path also drops dead slot and marks session_reset == true.
            let mut slice_slot: Option<(SandboxSession, usize)> = None;
            let slice_req = base_req("10 + 5");
            {
                let _race = watchdog_test_hooks::inject_finished_wall_timeout_race();
                let attempt = backend
                    .execute_single_attempt(
                        &slice_req,
                        &host,
                        &cancel,
                        &mut |_| {},
                        false,
                        None,
                        Some(&mut slice_slot),
                    )
                    .expect("raced slice exec");
                assert!(attempt.exec.ok);
                assert_eq!(attempt.exec.value, json!(15));
                assert!(
                    attempt.exec.session_reset,
                    "slice backend must report session_reset when slice worker dies in timeout race"
                );
                assert!(
                    slice_slot.is_none(),
                    "dead slice worker must be cleared from slot"
                );
            }
        }

        #[test]
        fn m5p3b_892_post_write_unverified_receipt_propagates_to_backend_metadata() {
            let env = TestEnv::new("m5p3b-892-backend");
            let out_dir = env.path("out");
            std::fs::create_dir_all(&out_dir).unwrap();
            let host = MockWorkbookHost::new_with_sample();
            let backend = MontyBackend::new();
            let cancel = CancelToken::new();

            // 1. Unhandled PermissionError from post-write canonicalize failure surfaces in error outcome metadata.
            let mut req_err = base_req("export_new_xlsx('receipt_err.xlsx', [['a', 'b'], [1, 2]])");
            req_err.allow_disk_exports = true;
            req_err.output_dir = Some(out_dir.clone());
            let err_outcome = {
                let _hook = post_write_verify_test_hook::set_mode(
                    post_write_verify_test_hook::Mode::Unsupported,
                );
                backend
                    .execute(req_err, &host, &cancel, &mut |_| {})
                    .expect("backend executes export script")
            };
            assert!(
                !err_outcome.ok,
                "post-write verification failure must surface as script_error"
            );
            assert!(
                err_outcome.exported_files.is_empty(),
                "unverified file must not appear in verified exported_files"
            );
            assert!(
                out_dir.join("receipt_err.xlsx").is_file(),
                "file was already written on disk before canonicalize failed"
            );
            let unverified = err_outcome.extra_metadata["unverified_exported_files"]
                .as_array()
                .expect("extra_metadata must include unverified_exported_files array");
            assert_eq!(unverified.len(), 1);
            assert_eq!(unverified[0]["virtual_path"], json!("/output/receipt_err.xlsx"));
            assert!(unverified[0]["bytes_written"].as_u64().unwrap_or(0) > 0);
            assert!(
                unverified[0].get("host_path").is_none(),
                "model-facing unverified_exported_files must never leak host_path"
            );

            // 2. Caught PermissionError inside Python still preserves unverified receipt on ok outcome.
            let mut req_ok = base_req(
                "caught = False\ntry:\n    export_new_xlsx('receipt_caught.xlsx', [['x'], [9]])\nexcept PermissionError:\n    caught = True\ncaught",
            );
            req_ok.allow_disk_exports = true;
            req_ok.output_dir = Some(out_dir.clone());
            let ok_outcome = {
                let _hook = post_write_verify_test_hook::set_mode(
                    post_write_verify_test_hook::Mode::Unsupported,
                );
                backend
                    .execute(req_ok, &host, &cancel, &mut |_| {})
                    .expect("backend executes caught export script")
            };
            assert!(ok_outcome.ok, "unexpected error: {:?}", ok_outcome.error);
            assert_eq!(ok_outcome.value, json!(true));
            assert!(ok_outcome.exported_files.is_empty());
            assert!(out_dir.join("receipt_caught.xlsx").is_file());
            let unverified_ok = ok_outcome.extra_metadata["unverified_exported_files"]
                .as_array()
                .expect("ok outcome extra_metadata must also preserve unverified_exported_files");
            assert_eq!(unverified_ok.len(), 1);
            assert_eq!(
                unverified_ok[0]["virtual_path"],
                json!("/output/receipt_caught.xlsx")
            );
        }
    }
}

// Real runner, workbook bridge and host receipts. Local callback sets the cancellation
// boundary deterministically. No file mounts, provider, Python worker or Office.
#[cfg(test)]
pub(crate) fn m2x04_two_slices(
    host: &dyn WorkbookHostPort,
    case: &str,
) -> Result<CodeExecOutcome, String> {
    let cancel = CancelToken::new();
    let spec = SliceSpec {
        total: 2,
        batch_size: 1,
        mode: SliceMode::Workbook,
        unit: Some("rows".into()),
        bytes_per_item: 0,
    };
    let req = CodeExecRequest {
        expected_revision: Some(host.current_revision()?),
        code: "interval = [batch_start, batch_end]".into(),
        summary: "two local batches".into(),
        backend: SandboxBackendKind::Monty,
        mounts: vec![],
        output_dir: None,
        slice: Some(spec.clone()),
        warm_session: true,
        allow_workbook_writes: true,
        allow_disk_exports: false,
        timeout_ms: Some(8000),
        max_memory_bytes: None,
    };
    InternalizedSliceRunner::execute(
        &req,
        &spec,
        host,
        &cancel,
        &mut |_| {},
        |slice, start, _, cb| {
            let snap = slice.capture_snapshot(host, &cancel)?;
            let wb = workbook_from_snapshot(&snap)?;
            let b = bridge_from_snapshot(&snap, &[], None)?;
            if (case == "cancel" && start == 1) || (case == "early" && start == 0) {
                return Ok(classify_monty_error(
                    SandboxError::Cancelled,
                    b,
                    snap.revision,
                    false,
                    Instant::now(),
                ));
            }
            let mut guard = GuardedSandboxHost::new(
                b,
                wb,
                snap.active_sheet_idx,
                true,
                false,
                Arc::new(SandboxProgress::new()),
                "test",
                None,
                None,
                cb,
            );
            let mut call = |name: &str, args: Vec<JsonValue>| -> Result<JsonValue, String> {
                match guard.handle_call(HostRequest {
                    name: name.into(),
                    args,
                    kwargs: Default::default(),
                }) {
                    HostResponse::Ok { value } => Ok(value),
                    HostResponse::RangeData(v) => Ok(v.into_json()),
                    HostResponse::Err { message, .. } => Err(message),
                }
            };
            let mut result = JsonValue::Null;
            if (matches!(case, "normal" | "within" | "later") && start == 0) || case == "repeat" {
                let src = |sheet: &str| json!({"sheet":sheet,"range":"A1:B2","key_col":"A","amount_col":"B"});
                result = call(
                    "analyze_tables",
                    vec![src("Left"), src("Right"), json!(true)],
                )?;
                let ledger = call("reconcile_ledgers", vec![src("Left"), src("Right")])?;
                assert_eq!(result["matched"], json!(start == 0));
                assert_eq!(ledger["matched"], json!(start == 0));
            }
            if (case == "later" && start == 1)
                || (matches!(case, "within" | "cancel" | "repeat") && start == 0)
            {
                call("wb_set_cell", vec![json!(2), json!(2), json!(80)])?;
            }
            guard.record_reads(host, snap.revision, &cancel)?;
            let bridge = guard.into_bridge();
            let [ledger, combine] = bridge.job_receipts();
            let meta = json!({"backend":"monty","business_check":bridge.business_receipt(),"ledger_check":ledger,"combine_check":combine});
            let n = bridge.stats().cells_written;
            let stage = box_staged_patch(bridge.into_patch(), wb, 0);
            Ok(SliceAttemptOutcome {
                exec: CodeExecOutcome {
                    ok: true,
                    value: result,
                    stdout: String::new(),
                    error: None,
                    error_code: None,
                    steering_hint: None,
                    elapsed_ms: 0,
                    host_elapsed_ms: 0,
                    session_reset: false,
                    staged_patch: stage,
                    exported_files: Vec::new(),
                    slice_report: None,
                    extra_metadata: meta,
                },
                snapshot_revision: Some(snap.revision),
                peak_memory_bytes: 0,
                image_payload_bytes: 0,
                cells_written: n,
                images_inserted: 0,
                host_calls: 0,
            })
        },
    )
}

#[cfg(test)]
mod m5p2a_r;
