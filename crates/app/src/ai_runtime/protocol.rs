//! Codex-inspired session protocol for CELLAN's decoupled AI runtime.
//!
//! Models the client-to-runtime submission queue (`Op`), the runtime-to-UI
//! structured event stream (`Event` / `EventMsg`), first-class transcript items
//! (`AgentItem`), approval policy/rule memory, and JSONL `RolloutRecord` entries.
//!
//! All types in this module are pure serializable data with zero coupling to
//! `egui`, `eframe`, or mutable workbook/UI state.

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

mod arc_serde {
    use std::sync::Arc;

    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub(super) fn serialize<T: Serialize, S: Serializer>(
        value: &Arc<T>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        value.as_ref().serialize(serializer)
    }

    pub(super) fn deserialize<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Arc<T>, D::Error> {
        T::deserialize(deserializer).map(Arc::new)
    }
}

use super::patch::PatchPreview;

/// Schema version stamped on every persisted JSONL rollout record.
pub const ROLLOUT_SCHEMA_VERSION: u32 = 1;

pub type SessionId = String;
pub type TurnId = u64;
pub type ItemId = u64;
pub type ApprovalId = u64;
pub type CallId = String;

/// Optimistic concurrency revision triple matching CELLAN's document revision
/// `(doc_uid, doc_generation, wb_epoch)`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct WorkbookRevision {
    pub doc_uid: u64,
    pub revision_gen: u64,
    pub wb_epoch: u64,
}

impl WorkbookRevision {
    #[must_use]
    pub const fn new(doc_uid: u64, revision_gen: u64, wb_epoch: u64) -> Self {
        Self {
            doc_uid,
            revision_gen,
            wb_epoch,
        }
    }

    #[must_use]
    pub const fn from_triple(triple: (u64, u64, u64)) -> Self {
        Self {
            doc_uid: triple.0,
            revision_gen: triple.1,
            wb_epoch: triple.2,
        }
    }

    #[must_use]
    pub const fn as_triple(self) -> (u64, u64, u64) {
        (self.doc_uid, self.revision_gen, self.wb_epoch)
    }
}

/// Wire protocol dialect supported by [`super::traits::ModelProvider`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireApi {
    /// OpenAI-compatible `/chat/completions` streaming SSE protocol.
    #[default]
    ChatCompletions,
    /// OpenAI Responses API (`/responses`) streaming SSE protocol with native
    /// item IDs, encrypted reasoning preservation, and `/responses/compact`.
    Responses,
    /// Prefer Responses API when endpoint supports it, falling back cleanly to
    /// Chat Completions.
    Auto,
}

/// Configurable reasoning effort level sent to reasoning-capable models.
///
/// Stored as `Option<ReasoningEffort>` where `None` means "默认" (let the model
/// or provider use its default behavior).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    None,
    Minimal,
    Low,
    Medium,
    High,
    XHigh,
    Max,
}

impl ReasoningEffort {
    /// All explicit reasoning effort levels in ascending intensity order.
    pub const ALL: [Self; 7] = [
        Self::None,
        Self::Minimal,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::XHigh,
        Self::Max,
    ];

    /// Canonical lowercase wire string used by OpenAI Responses/Chat APIs and `ai.ini`.
    #[must_use]
    pub const fn as_wire_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }

    /// Parses a wire string (case-insensitive) into an explicit [`ReasoningEffort`].
    /// Returns `None` for `"default"`, empty strings, or unrecognized values.
    #[must_use]
    pub fn parse_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "none" | "off" | "disabled" => Some(Self::None),
            "minimal" => Some(Self::Minimal),
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            "xhigh" | "x_high" | "x-high" => Some(Self::XHigh),
            "max" => Some(Self::Max),
            _ => None,
        }
    }

    /// Concise Chinese UI label for selectors and status chips.
    #[must_use]
    pub const fn display_label(self) -> &'static str {
        match self {
            Self::None => "关闭",
            Self::Minimal => "极低",
            Self::Low => "低",
            Self::Medium => "中",
            Self::High => "高",
            Self::XHigh => "超高",
            Self::Max => "最大",
        }
    }

    /// Concise Chinese UI label for `Option<ReasoningEffort>` (`None` -> `"默认"`).
    #[must_use]
    pub const fn display_label_for(effort: Option<Self>) -> &'static str {
        match effort {
            None => "默认",
            Some(e) => e.display_label(),
        }
    }

    /// Returns `true` for any effort level that activates active thinking/reasoning.
    #[must_use]
    pub const fn enables_thinking(self) -> bool {
        !matches!(self, Self::None)
    }
}

impl fmt::Display for ReasoningEffort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_wire_str())
    }
}

/// Execution confirmation policy (maps cleanly to CELLAN's Confirm / Auto / Turbo).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalPolicy {
    /// Confirm every mutating workbook tool, Python script, or external tool call.
    #[default]
    AskEveryMutation,
    /// Auto-run reversible in-workbook edits and non-export sandbox scripts;
    /// ask before bulk overwrites (>=50 non-blank cells), destructive operations,
    /// structural deletions, `/output` disk exports, OS Python, or mutating MCP calls.
    OnRequest,
    /// Skip interactive confirmation prompts for this session only, except for
    /// lifting or loosening sheet protection, which always asks.
    /// Hard invariants (read-only mounts, create-only `/output`, sheet protection,
    /// collaboration locks, one-click undo) remain unconditionally enforced.
    Never,
}

/// Classified risk tier for an individual tool invocation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskLevel {
    /// Zero side effects; eligible for parallel execution.
    #[default]
    ReadOnly,
    /// Reversible workbook write below bulk/destructive thresholds.
    ReversibleWrite,
    /// Bulk overwrite (>=50 non-blank cells), structural shift, or private-parts edit.
    BulkOrStructural,
    /// Clear/dedup/delete operations, `/output` file exports, OS Python, or mutating MCP.
    DestructiveOrExternal,
}

/// Scoped rule remembered in session memory when the user chooses
/// [`ApprovalDecision::ApproveForSession`].
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ApprovalRule {
    /// Allow all calls to a specific tool name for this session.
    ToolName { tool: String },
    /// Allow all calls whose tool name starts with `prefix` (e.g. `mcp__erp__`).
    ToolPrefix { prefix: String },
    /// Allow non-destructive workbook mutations targeting a specific sheet identity.
    WorkbookSheetWrites { sheet_identity: u64 },
    /// Allow create-only exports targeting an explicitly authorized output folder.
    SandboxExportDir { output_dir: PathBuf },
    /// Current session only, scoped to the exact worksheet and kind of reversible edit.
    SheetOperation {
        doc_uid: u64,
        sheet_identity: u64,
        category: String,
        risk: RiskLevel,
    },
    /// Legacy unscoped approvals are readable for old transcripts.
    PatchCategory { category: String },
    /// Opaque custom session rule key.
    Custom { key: String },
}

/// User resolution for a pending [`ApprovalRequest`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum ApprovalDecision {
    /// Approve this single invocation.
    Approve,
    /// Approve this invocation and remember `rule` for matching future calls in the session.
    ApproveForSession { rule: ApprovalRule },
    /// Reject ONLY this invocation and feed `reason` back as a structured tool error
    /// so the agent can adapt without aborting the entire turn.
    Deny { reason: String },
}

/// Approval prompt payload emitted to the UI when a tool requires confirmation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ApprovalRequest {
    pub approval_id: ApprovalId,
    pub turn_id: TurnId,
    pub call_id: CallId,
    pub tool_name: String,
    pub risk: RiskLevel,
    pub summary: String,
    pub detail: Option<String>,
    pub suggested_session_rule: Option<ApprovalRule>,
    pub preview: Option<PatchPreview>,
    pub captured_revision: Option<WorkbookRevision>,
}

/// Maximum base64 payload bytes accepted per multimodal image attachment (~10 MiB decoded).
pub const MAX_IMAGE_ATTACHMENT_BASE64_BYTES: usize = 14 * 1024 * 1024;
/// Maximum number of multimodal image attachments allowed in a single user message.
pub const MAX_IMAGES_PER_MESSAGE: usize = 8;

/// Multimodal image attachment carried on a user turn or single-shot data-tool request.
///
/// Serialized to `image_url` (`data:<mime_type>;base64,<base64_data>`) on
/// [`WireApi::ChatCompletions`] and `input_image` on [`WireApi::Responses`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageAttachment {
    pub mime_type: String,
    pub base64_data: String,
    #[serde(default)]
    pub label: String,
}

impl ImageAttachment {
    #[must_use]
    pub fn data_url(&self) -> String {
        format!(
            "data:{};base64,{}",
            self.mime_type.trim(),
            self.base64_data.trim()
        )
    }
}

/// User-authorized local file or folder attachment mounted read-only into sandbox tools.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentRef {
    pub virtual_path: String,
    pub host_path: PathBuf,
    pub is_dir: bool,
}

/// Structured user submission starting a new turn.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserInput {
    /// Text displayed in the conversation timeline.
    pub display_text: String,
    /// Prompt text sent to the model (defaults to `display_text` when empty).
    pub wire_text: String,
    /// Read-only mounted files or directories authorized for this turn.
    pub attachments: Vec<AttachmentRef>,
    /// Optional multimodal images attached to this user turn.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageAttachment>,
    /// Optional create-only `/output` directory authorized for disk exports.
    pub output_dir: Option<PathBuf>,
    /// Optional active sheet name captured at submission time.
    pub active_sheet: Option<String>,
    /// Optional active selection A1 label captured at submission time.
    pub selection_a1: Option<String>,
}

impl UserInput {
    #[must_use]
    pub fn effective_wire_text(&self) -> &str {
        if self.wire_text.trim().is_empty() {
            &self.display_text
        } else {
            &self.wire_text
        }
    }
}

/// Provider endpoint and model configuration passed per turn.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelProviderConfig {
    pub provider_id: String,
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub wire_api: WireApi,
    pub trusted_lan_endpoint: String,
    pub native_tools: bool,
    pub allow_unframed_text: bool,
    pub max_context_tokens: usize,
    pub temperature: Option<f64>,
    pub reasoning_effort: Option<ReasoningEffort>,
}

impl Default for ModelProviderConfig {
    fn default() -> Self {
        Self {
            provider_id: "default".to_owned(),
            base_url: String::new(),
            api_key: String::new(),
            model: String::new(),
            wire_api: WireApi::ChatCompletions,
            trusted_lan_endpoint: String::new(),
            native_tools: true,
            allow_unframed_text: false,
            max_context_tokens: 128_000,
            temperature: Some(0.2_f64),
            reasoning_effort: None,
        }
    }
}

impl fmt::Debug for ModelProviderConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ModelProviderConfig")
            .field("provider_id", &self.provider_id)
            .field("base_url", &self.base_url)
            .field(
                "api_key",
                if self.api_key.is_empty() {
                    &""
                } else {
                    &"<redacted>"
                },
            )
            .field("model", &self.model)
            .field("wire_api", &self.wire_api)
            .field("trusted_lan_endpoint", &self.trusted_lan_endpoint)
            .field("native_tools", &self.native_tools)
            .field("allow_unframed_text", &self.allow_unframed_text)
            .field("max_context_tokens", &self.max_context_tokens)
            .field("temperature", &self.temperature)
            .field("reasoning_effort", &self.reasoning_effort)
            .finish()
    }
}

/// Runtime parameters scoped to a single turn.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TurnConfig {
    pub provider: ModelProviderConfig,
    pub approval_policy: ApprovalPolicy,
    pub confirm_blank_writes: bool,
    pub enable_parallel_reads: bool,
    pub enable_os_python: bool,
    pub enabled_skills: Vec<String>,
    pub rollout_path: Option<PathBuf>,
    pub max_compaction_retries: usize,
    pub locale_zh: bool,
}

impl Default for TurnConfig {
    fn default() -> Self {
        Self {
            provider: ModelProviderConfig::default(),
            approval_policy: ApprovalPolicy::AskEveryMutation,
            confirm_blank_writes: true,
            enable_parallel_reads: true,
            enable_os_python: false,
            enabled_skills: Vec::new(),
            rollout_path: None,
            max_compaction_retries: 3,
            locale_zh: true,
        }
    }
}

/// Client-to-runtime submission operations (`SQ` in Codex terminology).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    /// Start a new turn with user input and turn configuration.
    SubmitTurn {
        turn_id: Option<TurnId>,
        input: UserInput,
        config: TurnConfig,
    },
    /// Retry the most recent failed or interrupted turn on the existing
    /// transcript without duplicating the user message, applying updated
    /// `config` (e.g. toggling `native_tools`) and preserving accumulated
    /// `undo_ids` and `exported_files`.
    RetryTurn {
        config: TurnConfig,
        #[serde(default)]
        refresh_reason: Option<String>,
    },
    /// Inject a mid-turn steering message without cancelling in-flight work.
    Steer {
        text: String,
        #[serde(default)]
        attachments: Vec<AttachmentRef>,
    },
    /// Resolve a pending [`EventMsg::ApprovalRequested`].
    ResolveApproval {
        approval_id: ApprovalId,
        decision: ApprovalDecision,
    },
    /// Cooperatively cancel the active turn's model stream and/or running tools.
    Interrupt,
    /// Trigger an immediate context compaction pass.
    Compact { instructions: Option<String> },
    /// Gracefully shut down the session runtime, flushing rollout logs and workers.
    Shutdown,
}

/// Origin of a tool call for auditing and approval rules.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum ToolSource {
    #[default]
    Native,
    PythonSandbox,
    Mcp { server: String },
}

/// Record of a create-only exported file produced during a tool invocation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportedFileRecord {
    pub host_path: PathBuf,
    pub display_name: String,
    pub virtual_path: String,
    pub bytes_written: usize,
}

/// Strategy used to compact conversation history.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionMode {
    /// Provider-native `/responses/compact` endpoint.
    RemoteResponses,
    /// Local LLM semantic summary pass over compacted items.
    LocalLlm,
    /// Deterministic structural fallback when LLM compaction is unavailable.
    DeterministicFallback,
}

/// First-class item stored in session history and serialized to providers/rollouts.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentItem {
    UserMessage {
        id: ItemId,
        text: String,
        #[serde(default)]
        attachments: Vec<String>,
        #[serde(default)]
        steered: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImageAttachment>,
    },
    /// Dynamic workbook/mount/runtime context appended as a trailing turn item.
    /// Never mutates the static system prompt prefix, preserving KV prompt caching.
    EnvironmentContext {
        id: ItemId,
        turn_id: TurnId,
        content: String,
        revision: Option<WorkbookRevision>,
    },
    Reasoning {
        id: ItemId,
        summary: String,
        raw_content: Option<String>,
        encrypted_content: Option<String>,
    },
    AssistantMessage {
        id: ItemId,
        text: String,
        phase: Option<String>,
    },
    ToolCall {
        id: ItemId,
        call_id: CallId,
        name: String,
        arguments: JsonValue,
        source: ToolSource,
    },
    ToolOutput {
        id: ItemId,
        call_id: CallId,
        tool_name: String,
        ok: bool,
        output: JsonValue,
        summary: String,
        #[serde(default)]
        is_denied: bool,
        #[serde(default)]
        duration_ms: u64,
        #[serde(default)]
        undo_ids: Vec<u64>,
        #[serde(default)]
        exported_files: Vec<ExportedFileRecord>,
    },
    CompactionSummary {
        id: ItemId,
        summary_text: String,
        /// Canonical provider output, kept atomically with the UI summary.
        /// Older rollouts and deterministic summaries contain only plain text.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        response_window: Option<Vec<JsonValue>>,
        compacted_items: usize,
        estimated_tokens_before: usize,
        estimated_tokens_after: usize,
        mode: CompactionMode,
    },
}

impl AgentItem {
    #[must_use]
    pub const fn item_id(&self) -> ItemId {
        match self {
            Self::UserMessage { id, .. }
            | Self::EnvironmentContext { id, .. }
            | Self::Reasoning { id, .. }
            | Self::AssistantMessage { id, .. }
            | Self::ToolCall { id, .. }
            | Self::ToolOutput { id, .. }
            | Self::CompactionSummary { id, .. } => *id,
        }
    }

    /// Extracts `(skill_id, skill_name, description)` when this item is a
    /// successful `load_skill` [`AgentItem::ToolOutput`].
    #[must_use]
    pub fn loaded_skill_info(&self) -> Option<(&str, &str, &str)> {
        let Self::ToolOutput {
            tool_name,
            ok: true,
            output,
            ..
        } = self
        else {
            return None;
        };
        if tool_name != "load_skill" {
            return None;
        }
        let skill = output.get("skill")?;
        let id = skill.get("id").and_then(JsonValue::as_str).unwrap_or_default();
        let name = skill
            .get("name")
            .and_then(JsonValue::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(id);
        let desc = skill
            .get("description")
            .and_then(JsonValue::as_str)
            .unwrap_or_default();
        if id.is_empty() && name.is_empty() {
            return None;
        }
        Some((id, name, desc))
    }

    /// Returns the user-provided denial reason when this item is a denied
    /// [`AgentItem::ToolOutput`].
    #[must_use]
    pub fn denial_reason(&self) -> Option<&str> {
        let Self::ToolOutput {
            is_denied: true,
            output,
            ..
        } = self
        else {
            return None;
        };
        output
            .get("reason")
            .and_then(JsonValue::as_str)
            .filter(|s| !s.trim().is_empty())
    }
}

/// Token usage accounting reported by a model round or accumulated across a turn.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub total_tokens: u64,
}

impl TokenUsage {
    pub fn accumulate(&mut self, other: Self) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.cached_input_tokens = self
            .cached_input_tokens
            .saturating_add(other.cached_input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.reasoning_tokens = self.reasoning_tokens.saturating_add(other.reasoning_tokens);
        self.total_tokens = self.total_tokens.saturating_add(other.total_tokens);
    }
}

/// Incremental text channel for [`EventMsg::ItemDelta`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeltaChannel {
    AssistantText,
    Reasoning,
    ToolStatus,
}

/// Terminal status of a turn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum TurnEndStatus {
    Completed,
    Interrupted,
    Failed { message: String },
}

/// Sequenced event envelope emitted by `AgentSession` (`EQ` in Codex terminology).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Event {
    /// Process-local submission identity, never persisted or sent to the provider.
    #[serde(skip)]
    pub attempt: u64,
    pub seq: u64,
    pub turn_id: Option<TurnId>,
    pub timestamp_ms: u64,
    pub msg: EventMsg,
}

/// Runtime-to-UI event variants.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum EventMsg {
    SessionReady {
        session_id: SessionId,
        wire_api: WireApi,
    },
    TurnStarted {
        turn_id: TurnId,
        config_summary: String,
    },
    ItemStarted {
        turn_id: TurnId,
        #[serde(with = "arc_serde")]
        item: Arc<AgentItem>,
    },
    ItemDelta {
        turn_id: TurnId,
        item_id: ItemId,
        channel: DeltaChannel,
        delta: String,
    },
    ItemCompleted {
        turn_id: TurnId,
        #[serde(with = "arc_serde")]
        item: Arc<AgentItem>,
    },
    ApprovalRequested {
        request: ApprovalRequest,
    },
    ApprovalResolved {
        turn_id: TurnId,
        approval_id: ApprovalId,
        call_id: CallId,
        tool_name: String,
        decision: ApprovalDecision,
    },
    /// Emitted at the exact chronological point a queued mid-turn [`Op::Steer`]
    /// is drained and injected into the active turn transcript.
    SteerApplied {
        turn_id: TurnId,
        item_id: ItemId,
        text: String,
        #[serde(default)]
        attachments: Vec<String>,
    },
    TurnDiffUpdated {
        turn_id: TurnId,
        preview: Option<PatchPreview>,
        committed_undo_ids: Vec<u64>,
    },
    SandboxProgress {
        turn_id: TurnId,
        call_id: CallId,
        elapsed_ms: u64,
        cells_written: usize,
        images_inserted: usize,
        files_exported: usize,
        host_calls: usize,
        label: String,
    },
    Compacted {
        turn_id: TurnId,
        mode: CompactionMode,
        before_items: usize,
        after_items: usize,
        before_tokens: usize,
        after_tokens: usize,
        summary_preview: Option<String>,
    },
    TokenUsageUpdated {
        turn_id: TurnId,
        usage: TokenUsage,
    },
    Warning {
        message: String,
        code: Option<String>,
    },
    Error {
        message: String,
        detail: Option<String>,
        recoverable: bool,
    },
    TurnCompleted {
        turn_id: TurnId,
        status: TurnEndStatus,
        final_text: String,
        usage: TokenUsage,
        undo_ids: Vec<u64>,
        exported_files: Vec<ExportedFileRecord>,
        completion_notes: Vec<String>,
    },
}

/// One JSONL record written by `RolloutRecorder` for replay, audit, and recovery.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RolloutRecord {
    pub schema_version: u32,
    pub seq: u64,
    pub timestamp_ms: u64,
    pub session_id: SessionId,
    pub payload: RolloutPayload,
}

impl RolloutRecord {
    #[must_use]
    pub fn new(
        seq: u64,
        timestamp_ms: u64,
        session_id: impl Into<SessionId>,
        payload: RolloutPayload,
    ) -> Self {
        Self {
            schema_version: ROLLOUT_SCHEMA_VERSION,
            seq,
            timestamp_ms,
            session_id: session_id.into(),
            payload,
        }
    }
}

/// Discriminated payload stored in a [`RolloutRecord`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RolloutPayload {
    SessionMeta {
        doc_uid: Option<u64>,
        model: String,
        provider_id: String,
        wire_api: WireApi,
    },
    TurnStarted {
        turn_id: TurnId,
        approval_policy: ApprovalPolicy,
    },
    Item(AgentItem),
    Approval {
        approval_id: ApprovalId,
        tool_name: String,
        risk: RiskLevel,
        decision: ApprovalDecision,
    },
    PatchCommitted {
        turn_id: TurnId,
        call_id: CallId,
        summary: String,
        undo_ids: Vec<u64>,
        revision_after: Option<WorkbookRevision>,
    },
    Compaction {
        turn_id: TurnId,
        mode: CompactionMode,
        tokens_before: usize,
        tokens_after: usize,
    },
    TurnFinished {
        turn_id: TurnId,
        status: TurnEndStatus,
        usage: TokenUsage,
    },
}

/// Helper returning current UNIX epoch time in milliseconds.
#[must_use]
pub fn now_unix_ms() -> u64 {
    let dur = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    u64::try_from(dur.as_millis()).unwrap_or(u64::MAX)
}
