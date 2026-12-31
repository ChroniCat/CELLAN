//! Codex-inspired (`codex-rs`) decoupled AI execution runtime for CELLAN.
//!
//! # Architecture Overview
//! - [`protocol`]: `Op` submission queue, `Event` / `EventMsg` stream, `AgentItem`
//!   transcript items, approval rules/decisions, and JSONL `RolloutRecord` schema.
//! - [`patch`]: Declarative [`patch::WorkbookPatch`], unified [`patch::PatchPreview`],
//!   and transactional [`patch::PatchCommitReceipt`].
//! - [`traits`]: Narrow `Send + Sync` boundaries (`ModelProvider`, `ToolRuntime`,
//!   `WorkbookHostPort`, `CodeExecutionBackend`, `McpTransport`, `McpToolBridge`)
//!   with ZERO `&mut SheetApp` / `&mut Workbook` leakage.
//! - [`session`], [`context`], [`rollout`]: Independent background `AgentSession`
//!   loop with mid-turn `Steer`, non-fatal `Deny { reason }`, strict Prompt Cache
//!   prefix invariance, token-aware compaction, and JSONL rollout persistence.
//! - [`tools`], [`orchestrator`], [`skills`]: `ToolRouter`, parallel-read /
//!   sequential-write `ToolOrchestrator`, session approval rule store, and
//!   progressive-disclosure `SkillRegistry`.
//! - [`provider`]: Dual-protocol HTTP/SSE `ModelProvider` (`Responses` API +
//!   `ChatCompletions` API + remote/local compaction).
//! - [`sandbox_backend`], [`os_python`], [`mcp`]: `MontyBackend` (with internalized
//!   slice runner), optional Windows OS-sandboxed `OsPythonBackend`, and stdio
//!   JSON-RPC 2.0 `McpManager`.

#![allow(dead_code, unused_imports)]

pub mod context;
pub mod mcp;
pub mod orchestrator;
pub mod os_python;
pub mod patch;
pub mod protocol;
pub mod provider;
pub mod rollout;
pub mod sandbox_backend;
pub mod session;
pub(crate) mod sheet_ref;
pub mod skills;
pub mod tools;
pub mod traits;

pub use patch::{
    BorderPreset, BorderSidePatch, CellCoord, CellInputValue, CellPatch, CellRect, ChartOpSpec,
    CollabDeliveryStatus, CommentActionKind, CommentPatchOp, ConditionalFormatSpec, DataOpKind,
    DiagonalBorderPatch, FillPatternPatch, FilterCompareOp, FilterOpSpec, HorizontalAlign,
    ImageFitMode, ImageInsertSpec, PatchCommitReceipt, PatchCommitStats, PatchDiffEntry, PatchOp,
    PatchPreview, PendingRoomTxKind, PivotOpSpec, RichRunPatch, SheetOpKind, SheetPatchPreview,
    StructureOpKind, StylePatch, ValidationSpec, VerticalAlign, WorkbookPatch,
};
pub use protocol::{
    AgentItem, ApprovalDecision, ApprovalId, ApprovalPolicy, ApprovalRequest, ApprovalRule,
    AttachmentRef, CallId, CompactionMode, DeltaChannel, Event, EventMsg, ExportedFileRecord,
    ImageAttachment, ItemId, ModelProviderConfig, Op, ROLLOUT_SCHEMA_VERSION, ReasoningEffort,
    RiskLevel, RolloutPayload, RolloutRecord, SessionId, TokenUsage, ToolSource, TurnConfig,
    TurnEndStatus, TurnId, UserInput, WireApi, WorkbookRevision, now_unix_ms,
};
pub use traits::{
    ApprovalRequirement, CancelToken, CodeExecOutcome, CodeExecRequest, CodeExecutionBackend,
    CompactionRequest, CompactionResponse, McpCallResult, McpServerConfig, McpToolBridge,
    McpToolSpec, McpTransport, ModelProvider, ProviderEvent, ProviderRequest, ProviderToolCall,
    ReadQuery, SandboxBackendKind, SandboxProgressEvent, SandboxSnapshot, SheetMetaSnapshot,
    SliceMode, SliceSpec, StagedSandboxPatchBox, StaleCheckResult, ToolDefinition,
    ToolExecutionContext, ToolExecutionResult, ToolInvocation, ToolRuntime, WorkbookEnvSnapshot,
    WorkbookHostPort,
};
