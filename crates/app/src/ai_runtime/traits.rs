//! Narrow trait boundaries decoupling CELLAN's Codex-style AI runtime from
//! UI state, concrete network protocols, sandbox backends, and MCP servers.
//!
//! Architecture invariants enforced at this layer:
//! - ZERO `&mut SheetApp`, `&mut Workbook`, `&mut Sheet`, `&mut UndoStack`, or
//!   `&mut Net` references cross these traits.
//! - All workbook mutations flow through [`WorkbookHostPort`] as declarative
//!   [`WorkbookPatch`] values or staged sandbox patches, preserving CELLAN's
//!   `WorkbookTx`, sheet protection, collaboration lock, and undo invariants.
//! - Pure Rust `std` concurrency (`Send + Sync`, blocking threads, channels);
//!   no async runtime crate dependency is required.

use std::any::Any;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

use super::patch::{
    CellRect, PatchCommitReceipt, PatchPreview, PendingRoomTxKind, WorkbookPatch,
};
use super::protocol::{
    AgentItem, ApprovalDecision, ApprovalId, ApprovalPolicy, ApprovalRequest, ApprovalRule,
    AttachmentRef, CallId, CompactionMode,
    ExportedFileRecord, ModelProviderConfig, RiskLevel, TokenUsage, ToolSource, TurnId, WireApi,
    WorkbookRevision,
};

// ============================================================================
// Cancellation Token
// ============================================================================

// A retry can rebuild the sandbox even after a script has delivered a report.
// Retain only report fingerprints for this turn, never file handles or grants.
pub(crate) type ReportHistory = Arc<Mutex<std::collections::BTreeSet<u64>>>;

struct CancelInner {
    // The attempt is distinct even on RetryTurn, which keeps the model's turn id.
    attempt: u64,
    // Low two bits hold the current policy. Tightening increments the epoch so
    // switching back cannot revive work prepared under a more permissive grant.
    approval: std::sync::atomic::AtomicU64,
    refreshed_sources: AtomicBool,
    stopped: AtomicBool,
    external_stop: Option<Arc<AtomicBool>>,
    interrupts: Mutex<Vec<Box<dyn FnOnce() + Send>>>,
    /// Cumulative unconfirmed non-blank cell overwrites committed during this turn.
    /// A retried round belongs to the same turn and shares its count.
    turn_unconfirmed_overwrites: Arc<AtomicUsize>,
    report_history: ReportHistory,
}

/// Cooperative and preemptive cancellation token shared across model streams,
/// workbook queries, Python sandbox workers, and MCP calls.
#[derive(Clone)]
pub struct CancelToken {
    inner: Arc<CancelInner>,
    tool_grant: Option<u64>,
    /// Optional session-wide unconfirmed overwrite counter (shared with `SessionApprovalStore`)
    /// so `ApprovalRule::SheetOperation` auto-approvals cannot chunk across turns either.
    session_unconfirmed_overwrites: Option<Arc<AtomicUsize>>,
    /// Per-tool staged overwrite count recorded during `prepare`/`execute` and applied
    /// once the mutation commits cleanly.
    pending_tool_overwrites: Option<Arc<AtomicUsize>>,
    /// Set to `true` if a tool explicitly prompted and received user approval mid-execution
    /// (e.g. `RunPythonTool` post-execution bulk/clear confirmation).
    tool_explicitly_approved: Option<Arc<AtomicBool>>,
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for CancelToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CancelToken")
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}

impl CancelToken {
    #[must_use]
    pub fn new() -> Self {
        Self::new_inner(None, Arc::default(), ReportHistory::default())
    }

    /// A fresh attempt at the same turn. What the turn has already overwritten without asking
    /// still counts.
    #[must_use]
    pub(crate) fn next_attempt(&self) -> Self {
        Self::new_inner(
            None,
            self.inner.turn_unconfirmed_overwrites.clone(),
            self.report_history(),
        )
    }

    /// Creates a [`CancelToken`] linked to an external session teardown flag
    /// (such as `AiState.runtime_stopping`), so background discovery threads
    /// like `ai-mcp-connect` cancel immediately when the session stops (F55).
    #[must_use]
    pub fn with_stop_flag(stop: Arc<AtomicBool>) -> Self {
        Self::new_inner(Some(stop), Arc::default(), ReportHistory::default())
    }

    pub(crate) fn report_history(&self) -> ReportHistory {
        self.inner.report_history.clone()
    }

    fn new_inner(
        external_stop: Option<Arc<AtomicBool>>,
        overwrites: Arc<AtomicUsize>,
        report_history: ReportHistory,
    ) -> Self {
        Self {
            tool_grant: None,
            session_unconfirmed_overwrites: None,
            pending_tool_overwrites: None,
            tool_explicitly_approved: None,
            inner: Arc::new(CancelInner {
                attempt: {
                    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
                    NEXT.fetch_add(1, Ordering::Relaxed)
                },
                approval: std::sync::atomic::AtomicU64::new(0),
                refreshed_sources: AtomicBool::new(false),
                stopped: AtomicBool::new(false),
                external_stop,
                interrupts: Mutex::new(Vec::new()),
                turn_unconfirmed_overwrites: overwrites,
                report_history,
            }),
        }
    }

    pub(crate) fn attempt(&self) -> u64 {
        self.inner.attempt
    }

    pub(crate) fn update_policy(&self, policy: ApprovalPolicy) {
        let value = match policy {
            ApprovalPolicy::Never => 1,
            ApprovalPolicy::OnRequest => 2,
            ApprovalPolicy::AskEveryMutation => 3,
        };
        let _ = self.inner.approval.try_update(Ordering::AcqRel, Ordering::Acquire, |old| {
            let previous = old & 3;
            let bump = previous != 0 && value > previous;
            Some((old & !3).wrapping_add(if bump { 4 } else { 0 }) | value)
        });
    }

    // Calls in one model response were all planned before any of their
    // observations existed. A refreshed stale result must reach the model
    // before it can supply a new write, including on retry.
    pub(crate) fn begin_response(&self) {
        self.inner.refreshed_sources.store(false, Ordering::Release);
    }

    pub(crate) fn note_source_refresh(&self) {
        self.inner.refreshed_sources.store(true, Ordering::Release);
    }

    pub(crate) fn needs_new_response(&self) -> bool {
        self.inner.refreshed_sources.load(Ordering::Acquire)
    }

    pub(crate) fn for_tool(&self) -> Self {
        self.for_tool_with_session_overwrites(None)
    }

    pub(crate) fn for_tool_with_session_overwrites(
        &self,
        session_unconfirmed_overwrites: Option<Arc<AtomicUsize>>,
    ) -> Self {
        Self {
            inner: self.inner.clone(),
            tool_grant: Some(self.inner.approval.load(Ordering::Acquire)),
            session_unconfirmed_overwrites,
            pending_tool_overwrites: Some(Arc::new(AtomicUsize::new(0))),
            tool_explicitly_approved: Some(Arc::new(AtomicBool::new(false))),
        }
    }

    /// Returns the cumulative unconfirmed non-blank cells already overwritten
    /// in this turn (and, when attached to a `SessionApprovalStore`, across
    /// session-rule auto-approved calls).
    #[must_use]
    pub(crate) fn prior_unconfirmed_overwrites(&self) -> usize {
        let turn = self.inner.turn_unconfirmed_overwrites.load(Ordering::Acquire);
        let sess = self
            .session_unconfirmed_overwrites
            .as_ref()
            .map_or(0, |c| c.load(Ordering::Acquire));
        turn.max(sess)
    }

    /// Records the number of non-blank cells this tool call will overwrite so
    /// the orchestrator can credit the cumulative counter upon commit.
    pub(crate) fn note_pending_overwrites(&self, count: usize) {
        if let Some(slot) = &self.pending_tool_overwrites {
            slot.store(count, Ordering::Release);
        }
    }

    /// Marks that this tool call obtained explicit interactive user approval
    /// during execution (e.g. post-execution sandbox bulk confirmation).
    pub(crate) fn mark_tool_explicitly_approved(&self) {
        if let Some(flag) = &self.tool_explicitly_approved {
            flag.store(true, Ordering::Release);
        }
    }

    #[must_use]
    pub(crate) fn take_pending_overwrites(&self) -> usize {
        self.pending_tool_overwrites
            .as_ref()
            .map_or(0, |slot| slot.swap(0, Ordering::AcqRel))
    }

    #[must_use]
    pub(crate) fn was_tool_explicitly_approved(&self) -> bool {
        self.tool_explicitly_approved
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire))
    }

    /// Advances cumulative unconfirmed overwrite counters after a committed
    /// auto-approved write (`OnRequest` or session rule).
    pub(crate) fn record_unconfirmed_overwrites(&self, count: usize, via_session_rule: bool) {
        if count == 0 {
            return;
        }
        self.inner
            .turn_unconfirmed_overwrites
            .fetch_add(count, Ordering::AcqRel);
        if via_session_rule
            && let Some(sess) = &self.session_unconfirmed_overwrites
        {
            sess.fetch_add(count, Ordering::AcqRel);
        }
    }

    /// Resets unconfirmed overwrite counters after the user explicitly approved
    /// a write prompt.
    pub(crate) fn reset_unconfirmed_overwrites(&self) {
        self.inner
            .turn_unconfirmed_overwrites
            .store(0, Ordering::Release);
        if let Some(sess) = &self.session_unconfirmed_overwrites {
            sess.store(0, Ordering::Release);
        }
    }

    pub(crate) fn effective_policy(&self, fallback: ApprovalPolicy) -> ApprovalPolicy {
        match self.tool_grant.unwrap_or_else(|| self.inner.approval.load(Ordering::Acquire)) & 3 {
            1 => ApprovalPolicy::Never,
            2 => ApprovalPolicy::OnRequest,
            3 => ApprovalPolicy::AskEveryMutation,
            _ => fallback,
        }
    }

    // A receipt reports a transaction that has already left the UI thread.
    // Its outcome must survive a policy change while waiting for the host.
    pub(crate) fn for_receipt(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            tool_grant: None,
            session_unconfirmed_overwrites: None,
            pending_tool_overwrites: None,
            tool_explicitly_approved: None,
        }
    }

    // Set synchronously by the UI. Blocking interrupt hooks run on the dispatcher.
    pub(crate) fn request_stop(&self) {
        self.inner.stopped.store(true, Ordering::Release);
    }

    /// Signals cancellation and invokes all registered interrupt hooks immediately.
    pub fn cancel(&self) {
        self.inner.stopped.store(true, Ordering::Release);
        let callbacks = {
            let mut guard = self.inner.interrupts.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        for cb in callbacks {
            cb();
        }
    }

    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.inner.stopped.load(Ordering::Acquire)
            || self
                .inner
                .external_stop
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::Acquire))
            || self.tool_grant.is_some_and(|grant| {
                grant >> 2 != self.inner.approval.load(Ordering::Acquire) >> 2
            })
    }

    pub fn check(&self) -> Result<(), String> {
        if self.is_cancelled() {
            Err("已停止生成".to_owned())
        } else {
            Ok(())
        }
    }

    /// Registers a one-shot interrupt hook (e.g., closing a WinHTTP handle or
    /// terminating a subprocess). Runs immediately if already cancelled.
    pub fn register_interrupt(&self, cb: impl FnOnce() + Send + 'static) {
        let mut guard = self.inner.interrupts.lock().unwrap_or_else(|e| e.into_inner());
        if self.is_cancelled() {
            drop(guard);
            cb();
        } else {
            guard.push(Box::new(cb));
        }
    }

    /// Drops previously registered interrupt hooks once a blocking phase completes.
    pub fn clear_interrupts(&self) {
        let mut guard = self.inner.interrupts.lock().unwrap_or_else(|e| e.into_inner());
        guard.clear();
    }
}

// ============================================================================
// ModelProvider Trait (Responses API + Chat Completions + Compaction)
// ============================================================================

/// JSON-schema tool declaration sent to a model provider.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters: JsonValue,
    #[serde(default)]
    pub strict: bool,
}

/// Complete request for one streaming model round.
#[derive(Clone, Debug)]
pub struct ProviderRequest {
    pub config: ModelProviderConfig,
    pub wire_api: WireApi,
    /// Strictly immutable static system prompt prefix (for KV prompt caching).
    pub system_prompt: String,
    /// Append-only structured transcript items (environment deltas live here,
    /// never mutating `system_prompt`).
    pub items: Arc<Vec<AgentItem>>,
    pub tools: Arc<[ToolDefinition]>,
    pub parallel_tool_calls: bool,
    /// Optional OpenAI Responses API `previous_response_id` for stateful chaining.
    pub previous_response_id: Option<String>,
    /// Optional Codex-style prompt cache key to pin server-side KV prefixes.
    pub prompt_cache_key: Option<String>,
}

/// Parsed tool call emitted by a model round.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProviderToolCall {
    pub call_id: CallId,
    pub name: String,
    pub arguments: JsonValue,
}

/// Incremental streaming event emitted by [`ModelProvider::stream_round`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ProviderEvent {
    ResponseStarted {
        response_id: Option<String>,
    },
    ReasoningDelta(String),
    TextDelta(String),
    /// Ordered per-message snapshots, separate from the stream's finish reason.
    ResponseMessages(Vec<(String, Option<String>)>),
    ToolCallDelta {
        call_id: CallId,
        name: Option<String>,
        arguments_delta: String,
    },
    Completed {
        response_id: Option<String>,
        visible_text: String,
        reasoning: Option<String>,
        encrypted_reasoning: Option<String>,
        tool_calls: Vec<ProviderToolCall>,
        parse_errors: Vec<String>,
        finish_reason: Option<String>,
        usage: TokenUsage,
    },
    ContextOverflow(String),
    Failed(String),
}

/// Request to compact older transcript items via a provider endpoint or LLM call.
#[derive(Clone, Debug)]
pub struct CompactionRequest {
    pub config: ModelProviderConfig,
    pub system_prompt: String,
    pub items: Vec<AgentItem>,
    pub previous_response_id: Option<String>,
    pub custom_instructions: Option<String>,
}

/// Result of a compaction pass.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CompactionResponse {
    pub mode: CompactionMode,
    pub summary_text: String,
    pub replacement_items: Option<Vec<AgentItem>>,
    pub usage: TokenUsage,
}

/// Abstract model provider supporting dual wire protocols (`Responses` and
/// `ChatCompletions`) and context compaction.
pub trait ModelProvider: Send + Sync {
    /// Streams a single inference round, invoking `on_event` for each delta and
    /// terminal completion event.
    fn stream_round(
        &self,
        req: ProviderRequest,
        cancel: CancelToken,
        on_event: &mut dyn FnMut(ProviderEvent),
    ) -> Result<(), String>;

    /// Returns `true` when the configured provider/wire protocol exposes a native
    /// server-side compaction endpoint (e.g. OpenAI `/responses/compact`).
    fn supports_remote_compaction(&self, config: &ModelProviderConfig) -> bool {
        matches!(config.wire_api, WireApi::Responses)
    }

    /// Executes remote or LLM-assisted semantic compaction.
    fn compact(
        &self,
        req: CompactionRequest,
        cancel: CancelToken,
    ) -> Result<CompactionResponse, String>;
}

// ============================================================================
// WorkbookHostPort Trait (Narrow Spreadsheet Host Interface)
// ============================================================================

/// Read-only metadata snapshot for a single worksheet.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SheetMetaSnapshot {
    pub index: usize,
    pub identity: u64,
    pub name: String,
    pub hidden: bool,
    pub protected: bool,
    pub used_bounds: Option<CellRect>,
    pub cell_rev: u64,
    pub coord_rev: u64,
}

/// Lightweight workbook environment snapshot injected as a trailing
/// `AgentItem::EnvironmentContext` delta item.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkbookEnvSnapshot {
    pub revision: WorkbookRevision,
    pub workbook_name: Option<String>,
    pub active_sheet_idx: usize,
    pub active_sheet_name: String,
    pub active_sheet_identity: u64,
    pub selection_rect: CellRect,
    pub selection_a1: String,
    pub date_1904: bool,
    pub calc_pending: bool,
    pub in_collab_room: bool,
    pub collab_room_lost: bool,
    pub has_private_parts: bool,
    pub sheet_metas: Vec<SheetMetaSnapshot>,
}

/// Structured read-only workbook queries eligible for parallel execution.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReadQuery {
    InspectWorkbook,
    InspectSheet {
        sheet: Option<String>,
        range: Option<String>,
        #[serde(default)]
        include_styles: bool,
        #[serde(default)]
        include_rich: bool,
        #[serde(default)]
        include_meta: bool,
    },
    InspectSheetObjects {
        sheet: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kinds: Option<Vec<String>>,
    },
    ProfileColumns {
        sheet: Option<String>,
        range: String,
        exact: bool,
        header: bool,
        #[serde(default)]
        skip_hidden: bool,
    },
    SearchCells {
        query: String,
        sheet: Option<String>,
        #[serde(default)]
        skip_hidden: bool,
        #[serde(default)]
        match_case: bool,
        #[serde(default)]
        whole_cell: bool,
        #[serde(default)]
        offset: usize,
    },
    EvalPreview {
        formula: String,
        sheet: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at_cell: Option<String>,
    },
    InspectComments {
        sheet: Option<String>,
        status: Option<String>,
        author: Option<String>,
        query: Option<String>,
        limit: Option<usize>,
    },
    VerifyWorkbookResult {
        args: JsonValue,
    },
}

/// Revision / CoordGate staleness check outcome.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StaleCheckResult {
    pub is_stale: bool,
    pub current_revision: WorkbookRevision,
    pub reason: Option<String>,
}

/// Opaque type-erased immutable workbook snapshot captured for background
/// sandbox execution without exposing `SheetApp` or `&mut Workbook` to `ai_runtime`.
pub struct SandboxSnapshot {
    pub revision: WorkbookRevision,
    pub calculated: bool,
    pub active_sheet_idx: usize,
    payload: Box<dyn Any + Send + Sync>,
}

impl std::fmt::Debug for SandboxSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SandboxSnapshot")
            .field("revision", &self.revision)
            .field("calculated", &self.calculated)
            .field("active_sheet_idx", &self.active_sheet_idx)
            .finish_non_exhaustive()
    }
}

impl SandboxSnapshot {
    #[must_use]
    pub fn new<T: Any + Send + Sync + 'static>(
        revision: WorkbookRevision,
        calculated: bool,
        active_sheet_idx: usize,
        payload: T,
    ) -> Self {
        Self {
            revision,
            calculated,
            active_sheet_idx,
            payload: Box::new(payload),
        }
    }

    #[must_use]
    pub fn downcast_ref<T: Any + 'static>(&self) -> Option<&T> {
        self.payload.downcast_ref::<T>()
    }

    pub fn downcast<T: Any + 'static>(self) -> Result<Box<T>, Self> {
        let Self {
            revision,
            calculated,
            active_sheet_idx,
            payload,
        } = self;
        payload.downcast::<T>().map_err(|payload| Self {
            revision,
            calculated,
            active_sheet_idx,
            payload,
        })
    }
}

/// Opaque type-erased staged sandbox patch (wrapping `ai_sandbox::host_ops::StagedWorkbookPatch`
/// in production) passed back to [`WorkbookHostPort::commit_staged_sandbox_patch`].
pub struct StagedSandboxPatchBox {
    pub summary_lines: Vec<String>,
    pub overwritten_non_blank_cells: usize,
    pub cleared_non_blank_cells: usize,
    pub requires_room_receipt: bool,
    payload: Box<dyn Any + Send>,
}

impl std::fmt::Debug for StagedSandboxPatchBox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StagedSandboxPatchBox")
            .field("summary_lines", &self.summary_lines)
            .field("overwritten_non_blank_cells", &self.overwritten_non_blank_cells)
            .field("cleared_non_blank_cells", &self.cleared_non_blank_cells)
            .field("requires_room_receipt", &self.requires_room_receipt)
            .finish_non_exhaustive()
    }
}

impl StagedSandboxPatchBox {
    #[must_use]
    pub fn new<T: Any + Send + 'static>(
        summary_lines: Vec<String>,
        requires_room_receipt: bool,
        overwritten_non_blank_cells: usize,
        payload: T,
    ) -> Self {
        Self {
            summary_lines,
            overwritten_non_blank_cells,
            cleared_non_blank_cells: 0,
            requires_room_receipt,
            payload: Box::new(payload),
        }
    }

    #[must_use]
    pub fn with_cleared_non_blank_cells(mut self, cleared_non_blank_cells: usize) -> Self {
        self.cleared_non_blank_cells = cleared_non_blank_cells;
        self
    }

    pub fn downcast<T: Any + 'static>(self) -> Result<Box<T>, Self> {
        let Self {
            summary_lines,
            overwritten_non_blank_cells,
            cleared_non_blank_cells,
            requires_room_receipt,
            payload,
        } = self;
        payload.downcast::<T>().map_err(|payload| Self {
            summary_lines,
            overwritten_non_blank_cells,
            cleared_non_blank_cells,
            requires_room_receipt,
            payload,
        })
    }
}

/// Narrow host port bridging `ai_runtime` to CELLAN's live workbook, `WorkbookTx`,
/// protection checks, and collaboration receipt queues.
pub trait WorkbookHostPort: Send + Sync {
    /// Returns the active document's current revision triple.
    fn current_revision(&self) -> Result<WorkbookRevision, String>;

    /// Captures a lightweight read-only environment snapshot for prompt context.
    fn environment_snapshot(&self) -> Result<WorkbookEnvSnapshot, String>;

    /// Checks whether the workbook or sheet coordinate revisions drifted since `expected`.
    fn check_staleness(&self, expected: WorkbookRevision) -> Result<StaleCheckResult, String>;

    /// Executes a read-only workbook query against calculated snapshots.
    fn execute_read(
        &self,
        query: ReadQuery,
        cancel: &CancelToken,
    ) -> Result<JsonValue, String>;

    /// Preflights and builds a visual diff preview for a declarative [`WorkbookPatch`].
    fn preview_patch(
        &self,
        patch: &WorkbookPatch,
        cancel: &CancelToken,
    ) -> Result<PatchPreview, String>;

    /// Atomically commits a [`WorkbookPatch`] through `WorkbookTx` / `tx_exec` / collab.
    fn commit_patch(
        &self,
        patch: WorkbookPatch,
        cancel: &CancelToken,
    ) -> Result<PatchCommitReceipt, String>;

    /// Captures an immutable CoW workbook snapshot for background sandbox execution.
    fn capture_sandbox_snapshot(
        &self,
        require_calculated: bool,
        cancel: &CancelToken,
    ) -> Result<SandboxSnapshot, String>;

    /// Record the sandbox's observed cells before exposing its result to the model.
    fn record_sandbox_reads(
        &self,
        _revision: WorkbookRevision,
        _reads: Vec<(usize, CellRect, u64)>,
        _cancel: &CancelToken,
    ) -> Result<(), String> {
        Ok(())
    }

    /// Atomically commits a staged sandbox patch (from Monty or OS Python bridge).
    fn commit_staged_sandbox_patch(
        &self,
        patch: StagedSandboxPatchBox,
        expected_revision: Option<WorkbookRevision>,
        cancel: &CancelToken,
    ) -> Result<PatchCommitReceipt, String>;

    /// Waits for a pending collaboration room echo receipt to settle or fail.
    fn await_room_receipt(
        &self,
        room_tx_id: u64,
        kind: PendingRoomTxKind,
        cancel: &CancelToken,
    ) -> Result<PatchCommitReceipt, String>;

    /// Optional UI wakeup hook (e.g. `egui::Context::request_repaint`).
    fn notify_ui_wake(&self) {}
}

// ============================================================================
// ToolRuntime Trait (Codex-style Uniform Tool Contract)
// ============================================================================

/// Outcome of a tool's pre-execution approval assessment.
#[derive(Clone, Debug, PartialEq)]
pub enum ApprovalRequirement {
    /// Safe to execute immediately under the current policy and session rules.
    Approved,
    /// Must prompt the user with an [`super::protocol::ApprovalRequest`].
    NeedsApproval {
        risk: RiskLevel,
        summary: String,
        detail: Option<String>,
        suggested_rule: Option<ApprovalRule>,
        preview: Option<PatchPreview>,
        captured_revision: Option<WorkbookRevision>,
    },
    /// Unconditionally blocked by policy/protection/sandbox guardrails.
    Forbidden { reason: String },
}

/// Individual tool invocation dispatched by `ToolOrchestrator`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolInvocation {
    pub turn_id: TurnId,
    pub call_id: CallId,
    pub name: String,
    pub arguments: JsonValue,
}

/// Borrowed execution context injected into [`ToolRuntime::assess_approval`] and
/// [`ToolRuntime::execute`].
pub struct ToolExecutionContext<'a> {
    pub host: &'a dyn WorkbookHostPort,
    pub code_backend: Option<&'a dyn CodeExecutionBackend>,
    pub approval_policy: ApprovalPolicy,
    pub confirm_blank_writes: bool,
    pub mounts: &'a [AttachmentRef],
    pub output_dir: Option<&'a Path>,
    pub cancel: &'a CancelToken,
    pub progress_sink: Option<&'a (dyn Fn(SandboxProgressEvent) + Send + Sync)>,
}

/// Normalized result returned by [`ToolRuntime::execute`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolExecutionResult {
    pub ok: bool,
    pub output: JsonValue,
    pub summary: String,
    #[serde(default)]
    pub undo_ids: Vec<u64>,
    #[serde(default)]
    pub exported_files: Vec<ExportedFileRecord>,
    #[serde(default)]
    pub mutated_workbook: bool,
    #[serde(default)]
    pub warnings: Vec<String>,
}

impl ToolExecutionResult {
    #[must_use]
    pub fn success(summary: impl Into<String>, output: JsonValue) -> Self {
        Self {
            ok: true,
            output,
            summary: summary.into(),
            undo_ids: Vec::new(),
            exported_files: Vec::new(),
            mutated_workbook: false,
            warnings: Vec::new(),
        }
    }

    #[must_use]
    pub fn failure(summary: impl Into<String>, error_code: &str, message: impl Into<String>) -> Self {
        let msg = message.into();
        Self {
            ok: false,
            output: serde_json::json!({
                "ok": false,
                "error_code": error_code,
                "error": msg,
            }),
            summary: summary.into(),
            undo_ids: Vec::new(),
            exported_files: Vec::new(),
            mutated_workbook: false,
            warnings: Vec::new(),
        }
    }
}

/// Blocking callback provided by `AgentSession` to prompt the UI for approval
/// and await `Op::ResolveApproval`.
pub trait ApprovalPrompter: Send + Sync {
    fn request_approval(&self, request: ApprovalRequest) -> Result<ApprovalDecision, String>;

    fn next_approval_id(&self) -> ApprovalId;
}

/// A staged script may reveal a bulk write only after it has run.
pub enum ToolRunError {
    Denied(String),
    Failed(String),
}

impl From<String> for ToolRunError {
    fn from(err: String) -> Self {
        Self::Failed(err)
    }
}

/// The approval and the single-use action are constructed together. Dropping a denied
/// or stale request also drops its plan. The action cannot outlive its turn context.
pub struct PreparedTool<'a> {
    pub approval: ApprovalRequirement,
    pub run: Box<dyn FnOnce(&dyn ApprovalPrompter) -> Result<ToolExecutionResult, ToolRunError> + 'a>,
}

pub enum PreparationError {
    InvalidArguments(String),
    Preflight(String),
}

/// Uniform tool contract implemented by native spreadsheet tools, `apply_workbook_patch`,
/// `run_python`, skill discovery tools, and bridged MCP tools.
pub trait ToolRuntime: Send + Sync {
    /// Unique tool name exposed to the model.
    fn name(&self) -> &str;

    /// Origin category for telemetry and approval policy matching.
    fn source(&self) -> ToolSource {
        ToolSource::Native
    }

    /// JSON-schema definition sent in [`ProviderRequest::tools`].
    fn definition(&self) -> ToolDefinition;

    /// `true` when this tool never mutates workbook or external state.
    fn is_read_only(&self) -> bool;

    /// `true` when multiple invocations of this tool may execute concurrently.
    fn supports_parallel(&self) -> bool {
        self.is_read_only()
    }

    /// Validates tool arguments before previewing or requesting approval.
    fn validate_arguments(&self, args: &JsonValue) -> Result<(), String> {
        let _ = args;
        Ok(())
    }

    /// Computes whether this invocation requires interactive user approval,
    /// building any grid diff preview in the process.
    fn assess_approval(
        &self,
        invocation: &ToolInvocation,
        ctx: &ToolExecutionContext<'_>,
    ) -> Result<ApprovalRequirement, String>;

    /// Tools with stateful preflight override this to capture their validated arguments.
    fn prepare<'a>(
        &'a self,
        invocation: &'a ToolInvocation,
        ctx: &'a ToolExecutionContext<'_>,
    ) -> Result<PreparedTool<'a>, PreparationError> {
        self.validate_arguments(&invocation.arguments).map_err(PreparationError::InvalidArguments)?;
        let approval = self.assess_approval(invocation, ctx).map_err(PreparationError::Preflight)?;
        Ok(PreparedTool {
            approval,
            run: Box::new(move |_| self.execute(invocation, ctx).map_err(ToolRunError::Failed)),
        })
    }

    /// Direct dispatch for stateless tools only. Writers must consume the prepared action.
    fn execute(
        &self,
        _invocation: &ToolInvocation,
        _ctx: &ToolExecutionContext<'_>,
    ) -> Result<ToolExecutionResult, String> {
        Err("此工具必须通过已预检的执行计划调用".to_owned())
    }
}

// ============================================================================
// CodeExecutionBackend Trait (Monty + Optional OS-Sandboxed Python + Slicing)
// ============================================================================

/// Selects which sandbox engine executes a Python code request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxBackendKind {
    /// Built-in subprocess-isolated `monty` Python interpreter (default, zero deps).
    #[default]
    Monty,
    /// Optional OS-sandboxed local Python runtime (Windows Restricted Token + Job Object).
    OsPython,
}

/// Target mode for an internalized multi-slice execution schedule.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SliceMode {
    #[default]
    Workbook,
    Export,
}

/// Declarative batch/slice parameters handled internally by [`CodeExecutionBackend`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SliceSpec {
    pub total: usize,
    pub batch_size: usize,
    #[serde(default)]
    pub mode: SliceMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    #[serde(default)]
    pub bytes_per_item: usize,
}

/// Request passed to [`CodeExecutionBackend::execute`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CodeExecRequest {
    /// Runtime-only approval fence; never accept a revision from a script payload.
    #[serde(skip)]
    pub expected_revision: Option<WorkbookRevision>,
    pub code: String,
    pub summary: String,
    #[serde(default)]
    pub backend: SandboxBackendKind,
    #[serde(default)]
    pub mounts: Vec<AttachmentRef>,
    #[serde(default)]
    pub output_dir: Option<PathBuf>,
    #[serde(default)]
    pub slice: Option<SliceSpec>,
    #[serde(default = "default_true")]
    pub warm_session: bool,
    #[serde(default = "default_true")]
    pub allow_workbook_writes: bool,
    #[serde(default)]
    pub allow_disk_exports: bool,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub max_memory_bytes: Option<usize>,
}

impl CodeExecRequest {
    pub(super) fn capture_snapshot(
        &self,
        host: &dyn WorkbookHostPort,
        cancel: &CancelToken,
    ) -> Result<SandboxSnapshot, String> {
        let snapshot = host.capture_sandbox_snapshot(true, cancel)?;
        if self.expected_revision.is_some_and(|rev| rev != snapshot.revision) {
            return Err("Python 执行前工作簿已变更，请核对已完成的操作后重新提交".to_owned());
        }
        Ok(snapshot)
    }
}

const fn default_true() -> bool {
    true
}

/// Live progress update emitted while a sandboxed script or slice schedule runs.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxProgressEvent {
    pub elapsed_ms: u64,
    pub cells_written: usize,
    pub images_inserted: usize,
    pub files_exported: usize,
    pub host_calls: usize,
    pub slice_completed: Option<usize>,
    pub slice_total: Option<usize>,
    pub label: String,
}

/// Outcome of a single or sliced sandbox script execution.
#[derive(Debug)]
pub struct CodeExecOutcome {
    pub ok: bool,
    pub value: JsonValue,
    pub stdout: String,
    pub error: Option<String>,
    pub error_code: Option<String>,
    pub steering_hint: Option<String>,
    pub elapsed_ms: u64,
    pub host_elapsed_ms: u64,
    pub session_reset: bool,
    pub staged_patch: Option<StagedSandboxPatchBox>,
    pub exported_files: Vec<ExportedFileRecord>,
    pub slice_report: Option<JsonValue>,
    pub extra_metadata: JsonValue,
}

/// Pluggable Python execution engine abstracting built-in `MontyBackend` and
/// optional Windows OS-sandboxed `OsPythonBackend`, including internalized slicing.
pub trait CodeExecutionBackend: Send + Sync {
    fn kind(&self) -> SandboxBackendKind;

    fn is_available(&self) -> bool;

    /// Concise runtime capability probe string injected into environment context.
    fn capabilities_summary(&self) -> String;

    /// Fast syntax/AST preflight check without side effects.
    fn preflight(&self, code: &str) -> Result<(), String>;

    /// Contextual preflight check with live sheet names, mounted paths, slice spec,
    /// and cooperative cancellation before approval prompts or execution.
    fn preflight_with_context(
        &self,
        req: &CodeExecRequest,
        _sheet_names: &[String],
        _cancel: &CancelToken,
    ) -> Result<(), String> {
        self.preflight(&req.code)
    }

    /// Executes a script (or multi-slice schedule) against `host`.
    fn execute(
        &self,
        req: CodeExecRequest,
        host: &dyn WorkbookHostPort,
        cancel: &CancelToken,
        on_progress: &mut dyn FnMut(SandboxProgressEvent),
    ) -> Result<CodeExecOutcome, String>;

    /// Tears down any warm REPL/worker session state.
    fn reset_session(&self);
}

// ============================================================================
// McpTransport & McpToolBridge Traits (Stdio JSON-RPC 2.0 MCP Client)
// ============================================================================

/// Configuration describing an external stdio MCP server.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerConfig {
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    #[serde(default = "default_mcp_startup_timeout_ms")]
    pub startup_timeout_ms: u64,
    #[serde(default = "default_mcp_request_timeout_ms")]
    pub request_timeout_ms: u64,
    #[serde(default)]
    pub default_read_only: bool,
}

const fn default_mcp_startup_timeout_ms() -> u64 {
    15_000
}

const fn default_mcp_request_timeout_ms() -> u64 {
    60_000
}

/// Discovered tool descriptor advertised by an MCP server (`tools/list`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct McpToolSpec {
    pub server_name: String,
    pub tool_name: String,
    /// Model-facing qualified name (e.g. `mcp__erp__query_ledger`).
    pub qualified_name: String,
    pub description: String,
    pub input_schema: JsonValue,
    #[serde(default)]
    pub read_only_hint: bool,
    #[serde(default)]
    pub destructive_hint: bool,
    /// True only when the user explicitly configured the MCP server with
    /// `McpServerConfig::default_read_only == true`. Untrusted servers cannot
    /// skip approval solely by self-declaring `annotations.readOnlyHint: true`.
    #[serde(default)]
    pub server_default_read_only: bool,
}

/// Normalized result returned by an MCP `tools/call` invocation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct McpCallResult {
    pub is_error: bool,
    pub content: JsonValue,
    pub text_summary: String,
}

/// Low-level JSON-RPC 2.0 transport to a single MCP server.
pub trait McpTransport: Send + Sync {
    fn server_name(&self) -> &str;

    fn initialize(&self, cancel: &CancelToken) -> Result<JsonValue, String>;

    fn send_request(
        &self,
        method: &str,
        params: JsonValue,
        cancel: &CancelToken,
    ) -> Result<JsonValue, String>;

    fn send_notification(&self, method: &str, params: JsonValue) -> Result<(), String>;

    fn close(&self);
}

/// High-level MCP client manager bridging discovered remote tools into `ToolRouter`.
pub trait McpToolBridge: Send + Sync {
    fn list_tools(&self, cancel: &CancelToken) -> Result<Vec<McpToolSpec>, String>;

    fn call_tool(
        &self,
        server_name: &str,
        tool_name: &str,
        arguments: JsonValue,
        cancel: &CancelToken,
    ) -> Result<McpCallResult, String>;

    fn close_all(&self);
}
