//! Framed JSON-lines IPC protocol between the parent CELLAN process and the
//! `--sandbox-worker` subprocess.

use std::collections::BTreeMap;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use monty_types::{
    ExcType, ExtFunctionResult, IMPORT_CALL, MontyException, MontyObject, OsFunctionCall,
    ResourceLimits,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

/// CLI flag passed to `CELLAN.exe` to enter headless sandbox worker mode.
pub const SANDBOX_WORKER_FLAG: &str = "--sandbox-worker";

/// Unique frame prefix written before each JSON-lines IPC message.
///
/// Using an explicit record-separator prefix lets the parent cleanly skip any
/// non-protocol preamble lines (such as `libtest` header lines in test mode)
/// before the worker sends `WorkerMsg::Ready`.
pub const FRAME_PREFIX: &str = "\x1eCELLAN_SBX1 ";

/// Hard upper bound for a single IPC JSON line (32 MiB).
pub const MAX_IPC_LINE_BYTES: usize = 32 * 1024 * 1024;
/// Raw checkpoint byte chunk size streamed over framed IPC between worker and parent (2 MiB -> 4 MiB hex) (F42).
pub const CHECKPOINT_IPC_RAW_CHUNK_BYTES: usize = 2 * 1024 * 1024;

/// Maximum non-framed preamble bytes skipped before the initial `Ready` frame.
pub const MAX_PREAMBLE_SKIP_BYTES: usize = 8 * 1024;

/// Default host functions exposed into the Python sandbox global namespace.
pub const DEFAULT_HOST_FUNCTIONS: &[&str] = &[
    "list_files",
    "list_files_page",
    "verify_files",
    "match_keys",
    "analyze_tables",
    "reconcile_ledgers",
    "combine_tables",
    "plan_image_batches",
    "read_text",
    "read_table",
    "image_info",
    "wb_sheets",
    "wb_read_range",
    "wb_set_cell",
    "wb_set_cells",
    "wb_set_row_height",
    "wb_set_col_width",
    "wb_manage_sheet",
    "wb_insert_image",
    "wb_insert_images",
    "export_new_xlsx",
    "export_filtered_xlsx",
    "export_sheet_image",
];

/// Default idle timeout in milliseconds when no worker IPC or host progress occurs.
pub const DEFAULT_IDLE_TIMEOUT_MS: u64 = 45_000;

/// Default single-turn Python compute timeout in milliseconds (between two host/OS calls).
pub const DEFAULT_TURN_TIMEOUT_MS: u64 = 30_000;

fn default_idle_timeout_ms() -> u64 {
    DEFAULT_IDLE_TIMEOUT_MS
}

fn default_turn_timeout_ms() -> u64 {
    DEFAULT_TURN_TIMEOUT_MS
}

fn default_true() -> bool {
    true
}

/// Lock-free point-in-time snapshot of live sandbox execution progress.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxProgressSnapshot {
    pub elapsed_ms: u64,
    pub cells_written: usize,
    pub images_inserted: usize,
    pub files_exported: usize,
    pub host_calls: usize,
}

/// Thread-safe live progress tracker and activity heartbeat shared between
/// the sandbox runner/watchdog, host bridge, and UI thread.
#[derive(Debug)]
pub struct SandboxProgress {
    started_at: Instant,
    cells_written: AtomicUsize,
    images_inserted: AtomicUsize,
    files_exported: AtomicUsize,
    host_calls: AtomicUsize,
    host_elapsed_ms: AtomicU64,
    last_activity_ms: AtomicU64,
}

impl Default for SandboxProgress {
    fn default() -> Self {
        Self::new()
    }
}

#[allow(dead_code)]
impl SandboxProgress {
    #[must_use]
    pub fn new() -> Self {
        Self {
            started_at: Instant::now(),
            cells_written: AtomicUsize::new(0),
            images_inserted: AtomicUsize::new(0),
            files_exported: AtomicUsize::new(0),
            host_calls: AtomicUsize::new(0),
            host_elapsed_ms: AtomicU64::new(0),
            last_activity_ms: AtomicU64::new(0),
        }
    }

    /// Milliseconds elapsed since this progress tracker was created.
    #[must_use]
    pub fn elapsed_ms(&self) -> u64 {
        u64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// Time in completed host callbacks for this execution, including errors.
    /// Available even when cancellation or timeout yields no `SandboxStats`.
    #[must_use]
    pub fn host_elapsed_ms(&self) -> u64 {
        self.host_elapsed_ms.load(Ordering::Acquire)
    }

    pub(super) fn set_host_elapsed_ms(&self, elapsed_ms: u64) {
        self.host_elapsed_ms.store(elapsed_ms, Ordering::Release);
    }

    /// Milliseconds elapsed since `started_at` at the most recent activity heartbeat.
    #[must_use]
    pub fn last_activity_ms(&self) -> u64 {
        self.last_activity_ms.load(Ordering::Acquire)
    }

    /// Milliseconds elapsed since the most recent activity heartbeat.
    #[must_use]
    pub fn idle_elapsed_ms(&self) -> u64 {
        self.elapsed_ms().saturating_sub(self.last_activity_ms())
    }

    /// Refreshes the activity heartbeat monotonically to the current elapsed timestamp.
    pub fn touch_activity(&self) {
        let now_ms = self.elapsed_ms();
        self.last_activity_ms.fetch_max(now_ms, Ordering::AcqRel);
    }

    /// Adds `n` to the live `cells_written` counter and refreshes activity.
    pub fn add_cells(&self, n: usize) {
        if n > 0 {
            self.cells_written.fetch_add(n, Ordering::Relaxed);
        }
        self.touch_activity();
    }

    /// Increments the live `images_inserted` counter by 1 and refreshes activity.
    pub fn inc_images(&self) {
        self.images_inserted.fetch_add(1, Ordering::Relaxed);
        self.touch_activity();
    }

    /// Increments the live `files_exported` counter by 1 and refreshes activity.
    pub fn inc_exported(&self) {
        self.files_exported.fetch_add(1, Ordering::Relaxed);
        self.touch_activity();
    }

    /// Increments the live `host_calls` counter by 1 and refreshes activity.
    pub fn inc_host_calls(&self) {
        self.host_calls.fetch_add(1, Ordering::Relaxed);
        self.touch_activity();
    }

    /// Captures a lock-free snapshot suitable for polling from the UI thread.
    #[must_use]
    pub fn snapshot(&self) -> SandboxProgressSnapshot {
        SandboxProgressSnapshot {
            elapsed_ms: self.elapsed_ms(),
            cells_written: self.cells_written.load(Ordering::Relaxed),
            images_inserted: self.images_inserted.load(Ordering::Relaxed),
            files_exported: self.files_exported.load(Ordering::Relaxed),
            host_calls: self.host_calls.load(Ordering::Relaxed),
        }
    }
}

/// Mapping from a clean virtual path (e.g. `/input`) to a read-only host folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MountSpec {
    pub virtual_path: String,
    pub host_path: PathBuf,
}

/// Resource ceilings enforced by both the Monty interpreter and the parent OS
/// process guard (Windows Job Object + wall-clock/idle watchdog).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxLimits {
    /// Maximum Python execution duration per host turn (between two host/OS calls), in ms.
    /// `0` disables the per-turn cap (feed and wall timeouts still apply).
    #[serde(default = "default_turn_timeout_ms")]
    pub max_turn_duration_ms: u64,
    /// Maximum Python execution duration per feed (excluding host wait), in ms.
    pub max_feed_duration_ms: u64,
    /// Maximum end-to-end wall-clock duration for the worker run, in ms.
    pub wall_timeout_ms: u64,
    /// Maximum duration without worker IPC or host-op progress before aborting, in ms.
    /// `0` disables the idle check (wall-clock timeout still applies).
    #[serde(default = "default_idle_timeout_ms")]
    pub idle_timeout_ms: u64,
    /// Soft Monty interpreter memory hint (bytes).
    pub max_memory_bytes: usize,
    /// Hard OS per-process commit memory limit enforced by Windows Job Object (bytes).
    pub max_process_memory_bytes: usize,
    /// Maximum Python call stack depth.
    pub max_recursion_depth: usize,
    /// Maximum total host + OS call suspensions per script run.
    pub max_suspensions: usize,
    /// Maximum bytes captured from Python `print()` output.
    pub max_stdout_bytes: usize,
}

impl Default for SandboxLimits {
    fn default() -> Self {
        Self {
            max_turn_duration_ms: DEFAULT_TURN_TIMEOUT_MS,
            max_feed_duration_ms: 90_000,
            wall_timeout_ms: 300_000,
            idle_timeout_ms: DEFAULT_IDLE_TIMEOUT_MS,
            max_memory_bytes: 64 * 1024 * 1024,
            max_process_memory_bytes: 192 * 1024 * 1024,
            max_recursion_depth: 256,
            max_suspensions: 50_000,
            max_stdout_bytes: 64 * 1024,
        }
    }
}

impl SandboxLimits {
    /// Converts these sandbox limits into `monty_types::ResourceLimits`.
    #[must_use]
    pub fn to_monty_resource_limits(&self) -> ResourceLimits {
        let mut limits = ResourceLimits::default()
            .max_recursion_depth(self.max_recursion_depth.max(8))
            .max_suspensions(self.max_suspensions.max(1));
        if self.max_feed_duration_ms > 0 {
            limits = limits.max_feed_duration(Duration::from_millis(self.max_feed_duration_ms));
        }
        if self.max_turn_duration_ms > 0 {
            limits = limits.max_turn_duration(Duration::from_millis(self.max_turn_duration_ms));
        }
        if self.max_memory_bytes > 0 {
            limits = limits.max_memory(self.max_memory_bytes);
        }
        limits
    }
}

/// Request to execute one Python snippet inside a persistent warm `MontyRepl` worker session.
///
/// Intentionally carries NO host filesystem paths; all `OsCall` filesystem operations
/// are serviced on the parent host.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecRequest {
    pub code: String,
    pub limits: SandboxLimits,
    #[serde(default)]
    pub host_functions: Vec<String>,
    /// Whether the worker should retain a pre-exec checkpoint for rollback on
    /// `ScriptError` or `SandboxSession::reject_last_exec`. Single-shot executions
    /// whose worker is immediately torn down set this to `false` to avoid any
    /// `monty::dump` allocation.
    #[serde(default = "default_true")]
    pub capture_checkpoint: bool,
}

/// Single-shot execution request sent from parent CELLAN process to `--sandbox-worker`.
///
/// Intentionally carries NO host filesystem paths; all `OsCall` filesystem operations
/// are serviced on the parent host.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StartRequest {
    pub code: String,
    pub limits: SandboxLimits,
    #[serde(default)]
    pub host_functions: Vec<String>,
}

/// Python exception types that host operations can raise back into Monty.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HostExcType {
    ValueError,
    TypeError,
    PermissionError,
    FileNotFoundError,
    FileExistsError,
    RuntimeError,
    IndexError,
    KeyError,
    OSError,
    NameError,
}

impl HostExcType {
    /// Maps this wire exception tag to a `monty_types::ExcType`.
    #[must_use]
    pub fn into_exc_type(self) -> ExcType {
        match self {
            Self::ValueError => ExcType::ValueError,
            Self::TypeError => ExcType::TypeError,
            Self::PermissionError => ExcType::PermissionError,
            Self::FileNotFoundError => ExcType::FileNotFoundError,
            Self::FileExistsError => ExcType::FileExistsError,
            Self::RuntimeError => ExcType::RuntimeError,
            Self::IndexError => ExcType::IndexError,
            Self::KeyError => ExcType::KeyError,
            Self::OSError => ExcType::OSError,
            Self::NameError => ExcType::NameError,
        }
    }
}

/// Serialized host function invocation sent from worker to parent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostRequest {
    pub name: String,
    #[serde(default)]
    pub args: Vec<JsonValue>,
    #[serde(default)]
    pub kwargs: BTreeMap<String, JsonValue>,
}

#[allow(dead_code)]
impl HostRequest {
    /// Returns the positional argument at `pos`, or falls back to keyword `kw`.
    #[must_use]
    pub fn param(&self, pos: usize, kw: &str) -> Option<&JsonValue> {
        self.args.get(pos).or_else(|| self.kwargs.get(kw))
    }

    /// Returns a string argument at positional index `pos` or keyword `kw`.
    #[must_use]
    pub fn arg_str(&self, pos: usize, kw: &str) -> Option<&str> {
        self.param(pos, kw).and_then(JsonValue::as_str)
    }

    /// Returns an `i64` argument at positional index `pos` or keyword `kw`.
    #[must_use]
    pub fn arg_i64(&self, pos: usize, kw: &str) -> Option<i64> {
        self.param(pos, kw).and_then(JsonValue::as_i64)
    }

    /// Returns an `f64` argument at positional index `pos` or keyword `kw`.
    #[must_use]
    pub fn arg_f64(&self, pos: usize, kw: &str) -> Option<f64> {
        self.param(pos, kw).and_then(JsonValue::as_f64)
    }

    /// Returns a `bool` argument at positional index `pos` or keyword `kw`.
    #[must_use]
    pub fn arg_bool(&self, pos: usize, kw: &str) -> Option<bool> {
        self.param(pos, kw).and_then(JsonValue::as_bool)
    }
}

/// Compact typed cell value for `wb_read_range` IPC frames.
///
/// Serializes as native JSON primitives (`null`, `bool`, `i64`, `f64`, `string`)
/// and uses a direct serde `Visitor` on deserialize so 50,000-cell ranges avoid
/// intermediate `serde_json::Value` or `serde::Content` trees.
#[derive(Debug, Clone, PartialEq)]
pub enum RangeCellValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
}

impl RangeCellValue {
    /// Converts a spreadsheet cell `Value` with exact parity to `io_helpers::cell_value_to_json`.
    #[must_use]
    pub fn from_sheet_value(val: &sheetcore::model::Value) -> Self {
        match val {
            sheetcore::model::Value::Empty => Self::Null,
            sheetcore::model::Value::Bool(b) => Self::Bool(*b),
            sheetcore::model::Value::Number(n) => {
                if !n.is_finite() {
                    Self::Str("#NUM!".into())
                } else if n.fract() == 0.0
                    && *n >= -(1i64 << 53) as f64
                    && *n <= (1i64 << 53) as f64
                {
                    Self::Int(*n as i64)
                } else {
                    Self::Float(*n)
                }
            }
            sheetcore::model::Value::Text(s) => Self::Str(s.to_string()),
            sheetcore::model::Value::Error(e) => Self::Str(e.text().to_owned()),
        }
    }

    #[must_use]
    pub fn into_json(self) -> JsonValue {
        match self {
            Self::Null => JsonValue::Null,
            Self::Bool(b) => JsonValue::Bool(b),
            Self::Int(i) => JsonValue::Number(serde_json::Number::from(i)),
            Self::Float(f) => serde_json::Number::from_f64(f)
                .map_or(JsonValue::Null, JsonValue::Number),
            Self::Str(s) => JsonValue::String(s),
        }
    }
}

impl Serialize for RangeCellValue {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Null => serializer.serialize_unit(),
            Self::Bool(b) => serializer.serialize_bool(*b),
            Self::Int(i) => serializer.serialize_i64(*i),
            Self::Float(f) => {
                if f.is_finite() {
                    serializer.serialize_f64(*f)
                } else {
                    serializer.serialize_str("#NUM!")
                }
            }
            Self::Str(s) => serializer.serialize_str(s),
        }
    }
}

impl<'de> Deserialize<'de> for RangeCellValue {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct RangeCellVisitor;

        impl serde::de::Visitor<'_> for RangeCellVisitor {
            type Value = RangeCellValue;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a JSON null, bool, number, or string cell value")
            }

            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(RangeCellValue::Null)
            }

            fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(RangeCellValue::Null)
            }

            fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<Self::Value, E> {
                Ok(RangeCellValue::Bool(v))
            }

            fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
                Ok(RangeCellValue::Int(v))
            }

            fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
                if let Ok(i) = i64::try_from(v) {
                    Ok(RangeCellValue::Int(i))
                } else {
                    Ok(RangeCellValue::Float(v as f64))
                }
            }

            fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Self::Value, E> {
                Ok(RangeCellValue::Float(v))
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(RangeCellValue::Str(v.to_owned()))
            }

            fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(RangeCellValue::Str(v))
            }
        }

        deserializer.deserialize_any(RangeCellVisitor)
    }
}

/// Compact wire representation for `wb_read_range` replies.
///
/// Non-formula cells are NEVER serialized as dense `null` formula entries on the
/// wire: `sparse_formulas` carries only `(row_offset, col_offset, "=...")` tuples,
/// which is empty for pure-data ranges (0 formula `null`s serialized or parsed).
/// On the worker side, `runtime::values` decodes this directly into a single
/// `MontyGraph` without intermediate `serde_json::Value` trees.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RangeData {
    pub sheet: String,
    pub range: String,
    pub start_row: u32,
    pub start_col: u32,
    pub rows: usize,
    pub cols: usize,
    pub values: Vec<Vec<RangeCellValue>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sparse_formulas: Vec<(usize, usize, String)>,
    #[serde(default = "default_true")]
    pub include_formulas: bool,
}

impl RangeData {
    /// Expands this compact wire payload into the legacy JSON dict representation
    /// for in-process Rust callers (such as `business_source` and unit tests).
    #[must_use]
    pub fn into_json(self) -> JsonValue {
        let mut map = serde_json::Map::with_capacity(if self.include_formulas { 8 } else { 7 });
        map.insert("sheet".into(), JsonValue::String(self.sheet));
        map.insert("range".into(), JsonValue::String(self.range));
        map.insert("start_row".into(), JsonValue::from(self.start_row));
        map.insert("start_col".into(), JsonValue::from(self.start_col));
        map.insert("rows".into(), JsonValue::from(self.rows));
        map.insert("cols".into(), JsonValue::from(self.cols));
        let values = self
            .values
            .into_iter()
            .map(|row| JsonValue::Array(row.into_iter().map(RangeCellValue::into_json).collect()))
            .collect();
        map.insert("values".into(), JsonValue::Array(values));
        if self.include_formulas {
            let mut formula_rows: Vec<Vec<JsonValue>> = (0..self.rows)
                .map(|_| vec![JsonValue::Null; self.cols])
                .collect();
            for (r, c, formula) in self.sparse_formulas {
                if let Some(slot) = formula_rows.get_mut(r).and_then(|row| row.get_mut(c)) {
                    *slot = JsonValue::String(formula);
                }
            }
            map.insert(
                "formulas".into(),
                JsonValue::Array(formula_rows.into_iter().map(JsonValue::Array).collect()),
            );
        }
        JsonValue::Object(map)
    }

    /// Compact JSON representation for IPC transports (such as the OS-Python
    /// JSON-lines bridge) that avoids serializing dense `rows × cols` `null`
    /// formula grids. When `include_formulas` is true, sends sparse triples
    /// under `"__cellan_sparse_formulas__"` so the Python shim expands
    /// `"formulas"` lazily only if accessed.
    #[must_use]
    pub fn into_compact_wire_json(self) -> JsonValue {
        let mut map = serde_json::Map::with_capacity(if self.include_formulas { 8 } else { 7 });
        map.insert("sheet".into(), JsonValue::String(self.sheet));
        map.insert("range".into(), JsonValue::String(self.range));
        map.insert("start_row".into(), JsonValue::from(self.start_row));
        map.insert("start_col".into(), JsonValue::from(self.start_col));
        map.insert("rows".into(), JsonValue::from(self.rows));
        map.insert("cols".into(), JsonValue::from(self.cols));
        let values = self
            .values
            .into_iter()
            .map(|row| JsonValue::Array(row.into_iter().map(RangeCellValue::into_json).collect()))
            .collect();
        map.insert("values".into(), JsonValue::Array(values));
        if self.include_formulas {
            let sparse = self
                .sparse_formulas
                .into_iter()
                .map(|(r, c, formula)| {
                    JsonValue::Array(vec![
                        JsonValue::from(r),
                        JsonValue::from(c),
                        JsonValue::String(formula),
                    ])
                })
                .collect();
            map.insert("__cellan_sparse_formulas__".into(), JsonValue::Array(sparse));
        }
        JsonValue::Object(map)
    }
}

/// Host reply returned by `SandboxHost::handle_call` and sent back to the worker.
///
/// Uses adjacent tagging (`tag` + `content`) so `serde_json` dispatches directly
/// to the variant's streaming deserializer without buffering large `RangeData`
/// payloads through `serde::Content`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", content = "payload", rename_all = "snake_case")]
pub enum HostResponse {
    Ok {
        value: JsonValue,
    },
    RangeData(Box<RangeData>),
    Err {
        exc_type: HostExcType,
        message: String,
    },
}

#[allow(dead_code)]
impl HostResponse {
    #[must_use]
    pub fn ok(value: JsonValue) -> Self {
        Self::Ok { value }
    }

    #[must_use]
    pub fn range_data(data: RangeData) -> Self {
        Self::RangeData(Box::new(data))
    }

    #[must_use]
    pub fn ok_none() -> Self {
        Self::Ok {
            value: JsonValue::Null,
        }
    }

    #[must_use]
    pub fn is_ok(&self) -> bool {
        matches!(self, Self::Ok { .. } | Self::RangeData(_))
    }

    #[must_use]
    pub fn err(exc_type: HostExcType, message: impl Into<String>) -> Self {
        Self::Err {
            exc_type,
            message: message.into(),
        }
    }

    #[must_use]
    pub fn value_error(message: impl Into<String>) -> Self {
        Self::err(HostExcType::ValueError, message)
    }

    #[must_use]
    pub fn type_error(message: impl Into<String>) -> Self {
        Self::err(HostExcType::TypeError, message)
    }

    #[must_use]
    pub fn permission_error(message: impl Into<String>) -> Self {
        Self::err(HostExcType::PermissionError, message)
    }

    #[must_use]
    pub fn file_not_found(message: impl Into<String>) -> Self {
        Self::err(HostExcType::FileNotFoundError, message)
    }

    #[must_use]
    pub fn file_exists(message: impl Into<String>) -> Self {
        Self::err(HostExcType::FileExistsError, message)
    }

    #[must_use]
    pub fn runtime_error(message: impl Into<String>) -> Self {
        Self::err(HostExcType::RuntimeError, message)
    }

    #[must_use]
    pub fn os_error(message: impl Into<String>) -> Self {
        Self::err(HostExcType::OSError, message)
    }
}

/// Execution telemetry collected from a sandbox run.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SandboxStats {
    /// Total wall time, including host callbacks, IPC and OS service.
    pub elapsed_ms: u64,
    /// Parent-measured subset of `elapsed_ms` spent in direct host callbacks.
    #[serde(default)]
    pub host_elapsed_ms: u64,
    pub suspensions: usize,
    pub host_calls: usize,
    pub os_calls: usize,
    pub worker_pid: Option<u32>,
    pub peak_process_memory_bytes: Option<usize>,
    /// Number of full CBOR `monty::dump` heap checkpoints captured during this exec.
    #[serde(default)]
    pub checkpoint_dumps: usize,
    /// Whether the warm worker session was torn down / reset during this execution
    /// (for example, when a watchdog timeout raced with `WorkerMsg::Finished`).
    #[serde(default)]
    pub session_reset: bool,
}

/// Serializable wire representation of `monty_types::ExtFunctionResult` for
/// parent-serviced `OsCall` replies.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload", rename_all = "snake_case")]
pub enum OsWireResult {
    Return(MontyObject),
    Error(MontyException),
    NotFound(String),
}

impl OsWireResult {
    #[must_use]
    pub fn from_ext_result(res: ExtFunctionResult) -> Self {
        match res {
            ExtFunctionResult::Return(obj) => Self::Return(obj),
            ExtFunctionResult::Error(exc) => Self::Error(exc),
            ExtFunctionResult::NotFound(name) => Self::NotFound(name),
            ExtFunctionResult::Future(_) => Self::Error(MontyException::new(
                ExcType::RuntimeError,
                Some("async futures are not enabled in CELLAN sandbox".into()),
            )),
            ExtFunctionResult::ModuleFile(_) => Self::NotFound(IMPORT_CALL.to_owned()),
        }
    }

    #[must_use]
    pub fn into_ext_result(self) -> ExtFunctionResult {
        match self {
            Self::Return(obj) => ExtFunctionResult::Return(obj),
            Self::Error(exc) => ExtFunctionResult::Error(exc),
            Self::NotFound(name) => ExtFunctionResult::NotFound(name),
        }
    }
}

/// Messages sent from parent CELLAN process to worker (`child.stdin`).
///
/// Adjacent tagging lets `serde_json` stream large `HostReply` payloads directly
/// into `RangeData` without buffering through `serde::Content`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload", rename_all = "snake_case")]
pub enum ParentMsg {
    /// Initializes a warm persistent `MontyRepl` worker session.
    StartSession,
    /// Parse and compile only. No feed, host callbacks or REPL state changes.
    Preflight { code: String, shadowed: std::collections::BTreeSet<String> },
    /// Executes one Python snippet inside the active `MontyRepl` session.
    Exec(ExecRequest),
    /// Discard the preceding snippet's uncommitted state before running this one.
    /// The checkpoint stays inside the same worker, never on the wire or disk.
    RollbackAndExec(ExecRequest),
    /// Cleanly terminates a warm `MontyRepl` worker session.
    Shutdown,
    /// Single-shot execution (starts, executes one snippet, and exits).
    Start(StartRequest),
    /// Reply to a `WorkerMsg::HostCall`.
    HostReply { id: u64, result: HostResponse },
    /// Reply to a `WorkerMsg::OsCall`.
    OsReply { id: u64, result: OsWireResult },
    /// Acknowledges an offloaded checkpoint upload from the worker (F42).
    /// When `accepted` is `true`, the parent owns the checkpoint bytes and the
    /// worker drops its local copy before running the next snippet; when `false`,
    /// the worker keeps its local copy as fallback.
    CheckpointStoreAck { accepted: bool },
    /// Streams one chunk of an offloaded checkpoint back to the worker on rollback (F42).
    CheckpointLoadChunk {
        seq: u32,
        total_bytes: usize,
        data_hex: String,
        is_last: bool,
    },
}

/// Messages sent from worker subprocess to parent (`child.stdout`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload", rename_all = "snake_case")]
pub enum WorkerMsg {
    Ready {
        pid: u32,
    },
    HostCall {
        id: u64,
        op: HostRequest,
    },
    OsCall {
        id: u64,
        call: OsFunctionCall,
    },
    /// Streams one chunk of a newly captured CBOR checkpoint out of the worker's
    /// 192 MiB Job Object into the parent's accounted checkpoint vault (F42).
    CheckpointStoreChunk {
        seq: u32,
        total_bytes: usize,
        data_hex: String,
        is_last: bool,
    },
    /// Requests the parent's offloaded checkpoint bytes during `RollbackAndExec`
    /// after dropping the rejected `MontyRepl` heap (F42).
    CheckpointLoadRequest,
    Finished {
        ok: bool,
        value_json: JsonValue,
        stdout: String,
        error: Option<String>,
        stats: SandboxStats,
    },
    Fatal {
        message: String,
    },
}

struct BoundedFrameBuf {
    buf: Vec<u8>,
    max_payload_end: usize,
    overflowed: bool,
}

impl Write for BoundedFrameBuf {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let next = self.buf.len().saturating_add(data.len());
        if next > self.max_payload_end {
            self.overflowed = true;
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "IPC frame too large: {} bytes > {MAX_IPC_LINE_BYTES} bytes",
                    next.saturating_add(1)
                ),
            ));
        }
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Writes a single bounded framed JSON-line message and flushes immediately.
pub fn write_frame<W: Write, T: Serialize>(writer: &mut W, msg: &T) -> io::Result<()> {
    let mut frame = BoundedFrameBuf {
        buf: Vec::with_capacity(FRAME_PREFIX.len() + 256),
        max_payload_end: MAX_IPC_LINE_BYTES.saturating_sub(1),
        overflowed: false,
    };
    frame.buf.extend_from_slice(FRAME_PREFIX.as_bytes());
    if let Err(e) = serde_json::to_writer(&mut frame, msg) {
        if frame.overflowed {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("IPC frame too large: > {MAX_IPC_LINE_BYTES} bytes"),
            ));
        }
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("IPC encode failed: {e}"),
        ));
    }
    frame.buf.push(b'\n');
    writer.write_all(&frame.buf)?;
    writer.flush()
}

/// Reads one newline-delimited UTF-8 line without ever buffering beyond `max_bytes`.
///
/// Returns `Ok(None)` on clean EOF before any bytes were read.
pub fn read_bounded_line<R: BufRead>(reader: &mut R, max_bytes: usize) -> io::Result<Option<String>> {
    let mut buf = Vec::new();
    loop {
        let available = match reader.fill_buf() {
            Ok(slice) => slice,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(nl_pos) = available.iter().position(|&b| b == b'\n') {
            let take = nl_pos + 1;
            if buf.len().saturating_add(take) > max_bytes {
                reader.consume(take);
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("IPC line exceeded limit ({max_bytes} bytes)"),
                ));
            }
            buf.extend_from_slice(&available[..take]);
            reader.consume(take);
            break;
        }
        let len = available.len();
        if buf.len().saturating_add(len) > max_bytes {
            reader.consume(len);
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("IPC line exceeded limit ({max_bytes} bytes)"),
            ));
        }
        buf.extend_from_slice(available);
        reader.consume(len);
    }

    if buf.ends_with(b"\n") {
        buf.pop();
    }
    if buf.ends_with(b"\r") {
        buf.pop();
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("IPC UTF-8 error: {e}")))
}

/// Reads and deserializes the next framed JSON-line message.
///
/// When `allow_preamble` is `true`, non-framed lines up to `MAX_PREAMBLE_SKIP_BYTES`
/// are skipped (used only before the worker's initial `Ready` frame).
pub fn read_frame<R: BufRead, T: DeserializeOwned>(
    reader: &mut R,
    allow_preamble: bool,
) -> io::Result<Option<T>> {
    let mut skipped_bytes = 0usize;
    loop {
        let Some(line) = read_bounded_line(reader, MAX_IPC_LINE_BYTES)? else {
            return Ok(None);
        };
        if let Some(json_str) = line.strip_prefix(FRAME_PREFIX) {
            let msg = serde_json::from_str::<T>(json_str).map_err(|e| {
                io::Error::new(io::ErrorKind::InvalidData, format!("IPC decode failed: {e}"))
            })?;
            return Ok(Some(msg));
        }
        if allow_preamble {
            if let Some(idx) = line.find(FRAME_PREFIX) {
                if skipped_bytes.saturating_add(idx) <= MAX_PREAMBLE_SKIP_BYTES {
                    let json_str = &line[idx + FRAME_PREFIX.len()..];
                    let msg = serde_json::from_str::<T>(json_str).map_err(|e| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("IPC decode failed: {e}"),
                        )
                    })?;
                    return Ok(Some(msg));
                }
            }
        }
        if !allow_preamble {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected unframed IPC line",
            ));
        }
        skipped_bytes = skipped_bytes.saturating_add(line.len() + 1);
        if skipped_bytes > MAX_PREAMBLE_SKIP_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "worker preamble exceeded maximum allowed bytes",
            ));
        }
    }
}
