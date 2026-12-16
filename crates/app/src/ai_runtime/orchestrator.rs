//! Codex-style `ToolOrchestrator` and `SessionApprovalStore`.
//!
//! Owned by Wave-2 worker `tools-orch`.
//!
//! Execution pipeline for every model tool batch:
//! 1. **Partition**: Contiguous slices of `is_read_only() && supports_parallel()`
//!    invocations execute concurrently via `std::thread::scope` (when
//!    `enable_parallel_reads` is set); mutating tools act as strict sequential
//!    barriers so workbook revisions, previews, and undo checkpoints stay ordered.
//! 2. **Validate & Assess Approval**: Checks tool argument schema, checks
//!    [`SessionApprovalStore`] rule matches, and queries
//!    [`ToolRuntime::assess_approval`] (building unified grid diff previews).
//! 3. **Prompt / Non-Fatal Deny**: When approval is required, delegates to
//!    [`ApprovalPrompter`]. On [`ApprovalDecision::ApproveForSession`], records
//!    the rule in [`SessionApprovalStore`]. On [`ApprovalDecision::Deny`],
//!    returns a structured denied [`ToolExecutionResult`] WITHOUT killing the
//!    turn so the model can adjust its plan.
//! 4. **Anti-Drift Re-Check & Execute**: Verifies `WorkbookRevision` staleness
//!    before committing mutations so edits never land on drifted sheets.

use std::collections::HashSet;
use std::sync::RwLock;

use super::protocol::{
    ApprovalDecision, ApprovalId, ApprovalRequest, ApprovalRule, CallId, RiskLevel,
};
use super::tools::ToolRouter;
use super::traits::{ToolExecutionContext, ToolExecutionResult, ToolInvocation};

/// Session-scoped memory of user-approved [`ApprovalRule`] entries.
#[derive(Default)]
pub struct SessionApprovalStore {
    rules: RwLock<HashSet<ApprovalRule>>,
}

impl SessionApprovalStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn remember(&self, rule: ApprovalRule) {
        let mut guard = self.rules.write().unwrap_or_else(|e| e.into_inner());
        guard.insert(rule);
    }

    pub fn clear(&self) {
        let mut guard = self.rules.write().unwrap_or_else(|e| e.into_inner());
        guard.clear();
    }

    /// Returns `true` if `rule` or a matching wildcard rule is already approved
    /// in this session.
    #[must_use]
    pub fn matches_rule(&self, rule: &ApprovalRule) -> bool {
        let guard = self.rules.read().unwrap_or_else(|e| e.into_inner());
        guard.contains(rule)
    }

    /// Checks whether a tool invocation is covered by any stored session rule.
    #[must_use]
    pub fn is_tool_approved(
        &self,
        tool_name: &str,
        suggested: Option<&ApprovalRule>,
        _risk: RiskLevel,
    ) -> bool {
        let guard = self.rules.read().unwrap_or_else(|e| e.into_inner());
        if let Some(rule) = suggested
            && guard.contains(rule)
        {
            return true;
        }
        guard.iter().any(|rule| match rule {
            ApprovalRule::ToolName { tool } => tool == tool_name,
            ApprovalRule::ToolPrefix { prefix } => tool_name.starts_with(prefix),
            _ => false,
        })
    }
}

/// Blocking callback provided by `AgentSession` to prompt the UI for approval
/// and await `Op::ResolveApproval`.
pub trait ApprovalPrompter: Send + Sync {
    fn request_approval(&self, request: ApprovalRequest) -> Result<ApprovalDecision, String>;

    fn next_approval_id(&self) -> ApprovalId;
}

/// Outcome of one orchestrated tool call, paired with its wire `call_id` and
/// whether it was rejected by user approval.
#[derive(Clone, Debug)]
pub struct OrchestratedCallOutcome {
    pub call_id: CallId,
    pub tool_name: String,
    pub is_denied: bool,
    pub result: ToolExecutionResult,
}

/// Coordinates validation, approval gating, parallel read fan-out, and
/// sequential mutation barriers across a batch of tool calls.
#[derive(Default)]
pub struct ToolOrchestrator {
    approvals: SessionApprovalStore,
}

impl ToolOrchestrator {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn approval_store(&self) -> &SessionApprovalStore {
        &self.approvals
    }

    /// Executes a batch of tool invocations in order, parallelizing contiguous
    /// read-only slices when `enable_parallel_reads` is `true`.
    pub fn execute_batch(
        &self,
        invocations: &[ToolInvocation],
        router: &ToolRouter,
        ctx: &ToolExecutionContext<'_>,
        prompter: &dyn ApprovalPrompter,
        enable_parallel_reads: bool,
    ) -> Vec<OrchestratedCallOutcome> {
        let _ = (router, ctx, prompter, enable_parallel_reads);
        invocations
            .iter()
            .map(|inv| OrchestratedCallOutcome {
                call_id: inv.call_id.clone(),
                tool_name: inv.name.clone(),
                is_denied: false,
                result: ToolExecutionResult::failure(
                    format!("工具 {} 尚未实现调度器", inv.name),
                    "not_implemented",
                    "ToolOrchestrator scaffold stub",
                ),
            })
            .collect()
    }
}
