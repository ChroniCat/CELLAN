//! Codex-style `ToolOrchestrator` and `SessionApprovalStore`.
//!
//! Owned by Wave-2 worker `tools-orch`.
//!
//! Execution pipeline for every model tool batch:
//! 1. **Partition**: Contiguous slices of `is_read_only() && supports_parallel()`
//!    native invocations execute concurrently on a bounded, dedicated read pool (when
//!    `enable_parallel_reads` is set), preserving exact original call order;
//!    mutating or non-parallel tools act as strict sequential barriers so
//!    workbook revisions, previews, and undo checkpoints stay ordered.
//! 2. **Validate & Assess Approval**: Checks tool argument schema, evaluates
//!    [`ToolRuntime::assess_approval`] (building unified grid diff previews),
//!    and checks [`SessionApprovalStore`] / [`ApprovalPolicy`].
//! 3. **Prompt / Non-Fatal Deny**: When approval is required, delegates to
//!    [`ApprovalPrompter`]. On [`ApprovalDecision::ApproveForSession`], records
//!    the rule in [`SessionApprovalStore`]. On [`ApprovalDecision::Deny`],
//!    returns a structured denied [`ToolExecutionResult`] (`denied: true` +
//!    `reason`) WITHOUT killing the turn so the model can adjust its plan.
//! 4. **Anti-Drift Re-Check & Bounded Output**: Verifies `WorkbookRevision`
//!    staleness before executing approved mutations and enforces per-tool
//!    head+tail output byte caps.

use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Instant;

use serde_json::{Value as JsonValue, json};

use super::protocol::{
    ApprovalDecision, ApprovalPolicy, ApprovalRequest, ApprovalRule, CallId, RiskLevel,
};
use super::tools::ToolRouter;
use super::traits::{
    ApprovalRequirement, PreparationError, PreparedTool, ToolExecutionContext, ToolExecutionResult,
    ToolInvocation, ToolRunError,
};

/// Default per-tool serialized JSON output cap (64 KiB).
pub const DEFAULT_MAX_TOOL_OUTPUT_BYTES: usize = 64 * 1024;
/// Hard process-wide limit for background AI read workers.
pub const DEFAULT_MAX_PARALLEL_READS: usize = 8;

/// The caller owns only borrowed execution state. A scoped pool waits for every
/// reader before returning it, even on panic. No worker is created for serial runs.
fn read_pool() -> Option<&'static rayon_core::ThreadPool> {
    static POOL: OnceLock<Option<rayon_core::ThreadPool>> = OnceLock::new();
    POOL.get_or_init(|| {
        rayon_core::ThreadPoolBuilder::new()
            .num_threads(DEFAULT_MAX_PARALLEL_READS)
            .thread_name(|i| format!("ai-read-{i}"))
            .build()
            .ok()
    }).as_ref()
}

/// Session-scoped memory of user-approved [`ApprovalRule`] entries.
#[derive(Default)]
pub struct SessionApprovalStore {
    rules: RwLock<HashSet<ApprovalRule>>,
    /// Cumulative non-blank cells auto-approved via session rules since the
    /// last explicit user approval (prevents `<= 49`-cell chunking across turns).
    unconfirmed_overwrites: Arc<AtomicUsize>,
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
        self.unconfirmed_overwrites.store(0, Ordering::Release);
    }

    #[must_use]
    pub(crate) fn unconfirmed_overwrites_counter(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.unconfirmed_overwrites)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        let guard = self.rules.read().unwrap_or_else(|e| e.into_inner());
        guard.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns a cloned snapshot of all currently remembered session rules
    /// (for rollout persistence or diagnostics).
    #[must_use]
    pub fn snapshot_rules(&self) -> Vec<ApprovalRule> {
        let guard = self.rules.read().unwrap_or_else(|e| e.into_inner());
        guard.iter().cloned().collect()
    }

    /// Returns `true` if `rule` or a covering prefix rule is already approved
    /// in this session.
    #[must_use]
    pub fn matches_rule(&self, rule: &ApprovalRule) -> bool {
        let guard = self.rules.read().unwrap_or_else(|e| e.into_inner());
        if guard.contains(rule) {
            return true;
        }
        match rule {
            ApprovalRule::ToolName { tool } => guard.iter().any(|stored| match stored {
                ApprovalRule::ToolPrefix { prefix } => tool.starts_with(prefix),
                _ => false,
            }),
            _ => false,
        }
    }

    /// Checks whether a tool invocation is covered by any stored session rule.
    ///
    /// Security invariant: `ToolName`, `ToolPrefix`, `PatchCategory`,
    /// `WorkbookSheetWrites`, and `Custom` rules NEVER auto-approve
    /// `RiskLevel::DestructiveOrExternal` operations. Only an explicitly scoped
    /// `ApprovalRule::SandboxExportDir` rule can auto-approve create-only
    /// `/output` exports to that exact authorized directory.
    #[must_use]
    pub fn is_tool_approved(
        &self,
        tool_name: &str,
        suggested: Option<&ApprovalRule>,
        risk: RiskLevel,
    ) -> bool {
        let guard = self.rules.read().unwrap_or_else(|e| e.into_inner());
        // A scoped grant must match exactly. Never fall through to a broad rule
        // from an older transcript or an unrelated tool of the same name.
        match suggested {
            Some(rule @ ApprovalRule::SheetOperation { risk: granted, .. }) => {
                return risk == *granted && risk < RiskLevel::BulkOrStructural && guard.contains(rule);
            }
            Some(rule @ ApprovalRule::SandboxExportDir { .. }) => {
                return tool_name == "run_python" && guard.contains(rule);
            }
            _ if risk >= RiskLevel::BulkOrStructural => return false,
            Some(rule) if guard.contains(rule) => return true,
            _ => {}
        }
        if tool_name == "run_python" || suggested.is_some() {
            return false;
        }
        guard.iter().any(|stored| match stored {
            ApprovalRule::ToolName { tool } => tool == tool_name,
            ApprovalRule::ToolPrefix { prefix } => tool_name.starts_with(prefix),
            ApprovalRule::PatchCategory { category } => category == tool_name,
            _ => false,
        })
    }
}

pub use super::traits::ApprovalPrompter;

/// Outcome of one orchestrated tool call, paired with its wire `call_id`,
/// whether it was rejected by user approval, and wall-clock execution time.
#[derive(Clone, Debug)]
pub struct OrchestratedCallOutcome {
    pub call_id: CallId,
    pub tool_name: String,
    pub is_denied: bool,
    pub duration_ms: u64,
    pub result: ToolExecutionResult,
}

fn elapsed_ms_since(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Coordinates validation, approval gating, parallel read fan-out, sequential
/// mutation barriers, anti-drift re-checks, and output truncation across a batch
/// of tool calls.
pub struct ToolOrchestrator {
    approvals: SessionApprovalStore,
    max_output_bytes: usize,
    max_parallel_reads: usize,
}

impl Default for ToolOrchestrator {
    fn default() -> Self {
        Self::new()
    }
}

impl ToolOrchestrator {
    #[must_use]
    pub fn new() -> Self {
        Self {
            approvals: SessionApprovalStore::new(),
            max_output_bytes: DEFAULT_MAX_TOOL_OUTPUT_BYTES,
            max_parallel_reads: DEFAULT_MAX_PARALLEL_READS,
        }
    }

    #[must_use]
    pub fn with_max_output_bytes(mut self, max_bytes: usize) -> Self {
        self.max_output_bytes = max_bytes.max(256);
        self
    }

    #[must_use]
    pub fn with_max_parallel_reads(mut self, max_parallel: usize) -> Self {
        self.max_parallel_reads = max_parallel.clamp(1, DEFAULT_MAX_PARALLEL_READS);
        self
    }

    #[must_use]
    pub const fn max_output_bytes(&self) -> usize {
        self.max_output_bytes
    }

    #[must_use]
    pub fn approval_store(&self) -> &SessionApprovalStore {
        &self.approvals
    }

    /// Executes a batch of tool invocations in order, parallelizing contiguous
    /// read-only slices when `enable_parallel_reads` is `true` while treating
    /// every mutating or non-parallel tool as a strict serial barrier.
    pub fn execute_batch(
        &self,
        invocations: &[ToolInvocation],
        router: &ToolRouter,
        ctx: &ToolExecutionContext<'_>,
        prompter: &dyn ApprovalPrompter,
        enable_parallel_reads: bool,
    ) -> Vec<OrchestratedCallOutcome> {
        if invocations.is_empty() {
            return Vec::new();
        }

        let runs = partition_execution_runs(invocations, router, enable_parallel_reads);
        let mut outcomes = Vec::with_capacity(invocations.len());
        let mut room_rejected_reason: Option<String> = None;
        let mut missing_default_target = false;

        for run in runs {
            if let Some(ref reason) = room_rejected_reason {
                match run {
                    ExecutionRun::Serial(idx) => {
                        outcomes.push(skipped_after_room_rejection_outcome(
                            &invocations[idx],
                            reason,
                        ));
                    }
                    ExecutionRun::ParallelReads(start, end) => {
                        for inv in &invocations[start..end] {
                            outcomes.push(skipped_after_room_rejection_outcome(inv, reason));
                        }
                    }
                }
                continue;
            }
            match run {
                ExecutionRun::Serial(idx) => {
                    let inv = &invocations[idx];
                    let scope = super::tools::batch_sheet_use(&inv.name, &inv.arguments);
                    if missing_default_target && scope.needs_previous_sheet {
                        outcomes.push(OrchestratedCallOutcome {
                            call_id: inv.call_id.clone(),
                            tool_name: inv.name.clone(),
                            is_denied: false,
                            duration_ms: 0,
                            result: ToolExecutionResult::failure(
                                "前一次切换工作表失败，请明确指定工作表后再试".to_owned(),
                                "missing_batch_sheet",
                                "目标工作表未确定，未写入",
                            ),
                        });
                        continue;
                    }
                    let outcome = self.execute_single(inv, router, ctx, prompter);
                    if scope.switches_sheet {
                        missing_default_target = !outcome.result.ok;
                    }
                    if !outcome.result.ok
                        && outcome
                            .result
                            .output
                            .get("error_code")
                            .and_then(JsonValue::as_str)
                            == Some("room_rejected")
                    {
                        let reason = outcome
                            .result
                            .output
                            .get("error")
                            .and_then(JsonValue::as_str)
                            .unwrap_or("协作房间拒绝操作")
                            .to_owned();
                        room_rejected_reason = Some(reason);
                    }
                    outcomes.push(outcome);
                }
                ExecutionRun::ParallelReads(start, end) => {
                    let slice = &invocations[start..end];
                    if slice.len() <= 1 || ctx.cancel.is_cancelled() {
                        for inv in slice {
                            outcomes.push(self.execute_single(inv, router, ctx, prompter));
                        }
                        continue;
                    }
                    let chunk_size = self.max_parallel_reads.max(1);
                    for chunk in slice.chunks(chunk_size) {
                        if ctx.cancel.is_cancelled() {
                            for inv in chunk {
                                outcomes.push(cancelled_outcome(inv));
                            }
                            continue;
                        }
                        let Some(pool) = (chunk.len() > 1).then(read_pool).flatten() else {
                            outcomes.extend(chunk.iter().map(|inv| self.execute_single(inv, router, ctx, prompter)));
                            continue;
                        };
                        let mut slots: Vec<_> = chunk.iter().map(|_| None).collect();
                        pool.scope(|scope| {
                            for (inv, slot) in chunk.iter().zip(&mut slots) {
                                scope.spawn(move |_| {
                                    *slot = Some(std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                                        || self.execute_single(inv, router, ctx, prompter),
                                    )).unwrap_or_else(|_| OrchestratedCallOutcome {
                                        call_id: inv.call_id.clone(),
                                        tool_name: inv.name.clone(),
                                        is_denied: false,
                                        duration_ms: 0,
                                        result: ToolExecutionResult::failure(
                                            format!("只读工具 {} 并发执行异常终止", inv.name),
                                            "tool_panic",
                                            "并行工具工作线程发生内部错误",
                                        ),
                                    }));
                                });
                            }
                        });
                        outcomes.extend(slots.into_iter().map(|slot| slot.expect("joined read task")));
                    }
                }
            }
        }

        outcomes
    }

    /// Executes a single invocation through the full validate -> assess approval
    /// -> prompt/session-store -> anti-drift -> execute -> truncate pipeline.
    pub fn execute_single(
        &self,
        inv: &ToolInvocation,
        router: &ToolRouter,
        ctx: &ToolExecutionContext<'_>,
        prompter: &dyn ApprovalPrompter,
    ) -> OrchestratedCallOutcome {
        let scoped = ctx
            .cancel
            .for_tool_with_session_overwrites(Some(self.approvals.unconfirmed_overwrites_counter()));
        let ctx = &ToolExecutionContext {
            cancel: &scoped,
            approval_policy: scoped.effective_policy(ctx.approval_policy),
            ..*ctx
        };
        if ctx.cancel.is_cancelled() {
            return cancelled_outcome(inv);
        }

        let mut exec_started = Instant::now();

        let Some(tool) = router.get(&inv.name) else {
            return OrchestratedCallOutcome {
                call_id: inv.call_id.clone(),
                tool_name: inv.name.clone(),
                is_denied: false,
                duration_ms: elapsed_ms_since(exec_started),
                result: ToolExecutionResult::failure(
                    format!("未知工具：{}", inv.name),
                    "unknown_tool",
                    format!("未注册工具 `{}`，请检查工具名称或改用已提供的工具。", inv.name),
                ),
            };
        };

        if ctx.cancel.needs_new_response() && !tool.is_read_only() {
            return OrchestratedCallOutcome {
                call_id: inv.call_id.clone(),
                tool_name: inv.name.clone(),
                is_denied: false,
                duration_ms: elapsed_ms_since(exec_started),
                result: ToolExecutionResult::failure(
                    "请核对最新读取结果",
                    "source_refreshed",
                    "此前的来源已变化，这一步未执行。请根据刚收到的读取结果重新生成该操作。",
                ),
            };
        }
        let PreparedTool { approval: assessment, run } = match tool.prepare(inv, ctx) {
            Ok(plan) => plan,
            Err(PreparationError::InvalidArguments(err)) => {
                return OrchestratedCallOutcome {
                    call_id: inv.call_id.clone(),
                    tool_name: inv.name.clone(),
                    is_denied: false,
                    duration_ms: elapsed_ms_since(exec_started),
                    result: ToolExecutionResult::failure(
                        format!("工具 {} 参数校验失败", inv.name),
                        "invalid_arguments",
                        err,
                    ),
                };
            }
            Err(PreparationError::Preflight(err)) => {
                let code = if ctx.cancel.is_cancelled() {
                    "cancelled"
                } else {
                    "preflight_failed"
                };
                let mut result = ToolExecutionResult::failure(
                    format!("工具 {} 预检查失败", inv.name),
                    code,
                    err.clone(),
                );
                if inv.name == "run_python"
                    && let Some(hint) = crate::ai_agent::sandbox_error_steering_hint(&err)
                    && let Some(map) = result.output.as_object_mut()
                {
                    map.insert("hint".to_owned(), json!(hint));
                    map.insert("steering_hint".to_owned(), json!(hint));
                }
                return OrchestratedCallOutcome {
                    call_id: inv.call_id.clone(),
                    tool_name: inv.name.clone(),
                    is_denied: false,
                    duration_ms: elapsed_ms_since(exec_started),
                    result,
                };
            }
        };

        let mut revision_to_verify = None;
        let mut pending_grant = None;
        let mut was_prompted = false;
        let mut used_session_rule = false;

        match assessment {
            ApprovalRequirement::Approved => {}
            ApprovalRequirement::Forbidden { reason } => {
                return OrchestratedCallOutcome {
                    call_id: inv.call_id.clone(),
                    tool_name: inv.name.clone(),
                    is_denied: false,
                    duration_ms: elapsed_ms_since(exec_started),
                    result: ToolExecutionResult {
                        ok: false,
                        output: json!({
                            "ok": false,
                            "forbidden": true,
                            "error_code": "forbidden",
                            "error": reason,
                            "tool": inv.name,
                        }),
                        summary: format!("策略禁止执行 {}：{}", inv.name, reason),
                        undo_ids: Vec::new(),
                        exported_files: Vec::new(),
                        mutated_workbook: false,
                        warnings: Vec::new(),
                    },
                };
            }
            ApprovalRequirement::NeedsApproval {
                risk,
                summary,
                detail,
                suggested_rule,
                preview,
                captured_revision,
            } => {
                revision_to_verify = captured_revision;
                let requires_private_parts_consent = preview
                    .as_ref()
                    .is_some_and(|p| p.requires_private_parts_consent);
                let always_asks = preview.as_ref().is_some_and(|p| p.lifts_sheet_protection);
                let approved_by_session_rule = !requires_private_parts_consent
                    && !always_asks
                    && suggested_rule.is_some()
                    && self.approvals.is_tool_approved(
                        &inv.name,
                        suggested_rule.as_ref(),
                        risk,
                    );
                let auto_approved = (ctx.approval_policy == ApprovalPolicy::Never && !always_asks)
                    || approved_by_session_rule;
                used_session_rule = approved_by_session_rule
                    && ctx.approval_policy != ApprovalPolicy::Never;

                if !auto_approved {
                    was_prompted = true;
                    if ctx.cancel.is_cancelled() {
                        return cancelled_outcome(inv);
                    }
                    let approval_id = prompter.next_approval_id();
                    let request = ApprovalRequest {
                        approval_id,
                        turn_id: inv.turn_id,
                        call_id: inv.call_id.clone(),
                        tool_name: inv.name.clone(),
                        risk,
                        summary,
                        detail,
                        suggested_session_rule: suggested_rule.clone(),
                        preview,
                        captured_revision,
                    };
                    match prompter.request_approval(request) {
                        Ok(ApprovalDecision::Approve) => {
                            // Exclude interactive user think time from tool execution duration.
                            exec_started = Instant::now();
                        }
                        Ok(ApprovalDecision::ApproveForSession { rule }) => {
                            if suggested_rule.as_ref() == Some(&rule) && !requires_private_parts_consent {
                                pending_grant = Some(rule);
                            }
                            exec_started = Instant::now();
                        }
                        Ok(ApprovalDecision::Deny { reason }) => {
                            return denied_outcome(inv, reason);
                        }
                        Err(err) => {
                            let code = if ctx.cancel.is_cancelled() {
                                "cancelled"
                            } else {
                                "approval_error"
                            };
                            return OrchestratedCallOutcome {
                                call_id: inv.call_id.clone(),
                                tool_name: inv.name.clone(),
                                is_denied: false,
                                duration_ms: 0,
                                result: ToolExecutionResult::failure(
                                    format!("工具 {} 审批流程中断", inv.name),
                                    code,
                                    err,
                                ),
                            };
                        }
                    }
                }
            }
        }

        if ctx.cancel.is_cancelled() {
            return cancelled_outcome(inv);
        }

        // Anti-drift re-check: verify workbook revision did not change while awaiting approval.
        // Fail closed if a prompted non-read-only tool did not capture a baseline revision.
        if let Some(expected_rev) = revision_to_verify {
            match ctx.host.check_staleness(expected_rev) {
                Ok(stale) if stale.is_stale => {
                    let detail = stale
                        .reason
                        .unwrap_or_else(|| "等待确认期间工作簿已发生变更".to_owned());
                    return OrchestratedCallOutcome {
                        call_id: inv.call_id.clone(),
                        tool_name: inv.name.clone(),
                        is_denied: false,
                        duration_ms: elapsed_ms_since(exec_started),
                        result: ToolExecutionResult {
                            ok: false,
                            output: json!({
                                "ok": false,
                                "error_code": "stale_revision",
                                "error": detail,
                                "expected_revision": expected_rev,
                                "current_revision": stale.current_revision,
                                "hint": "工作簿状态已变化，请先重新查看受影响区域后再重新规划修改。",
                            }),
                            summary: format!("工具 {} 因工作簿状态已变更而中止提交", inv.name),
                            undo_ids: Vec::new(),
                            exported_files: Vec::new(),
                            mutated_workbook: false,
                            warnings: Vec::new(),
                        },
                    };
                }
                Ok(_) => {}
                Err(err) => {
                    return OrchestratedCallOutcome {
                        call_id: inv.call_id.clone(),
                        tool_name: inv.name.clone(),
                        is_denied: false,
                        duration_ms: elapsed_ms_since(exec_started),
                        result: ToolExecutionResult::failure(
                            format!("工具 {} 版本校验失败", inv.name),
                            "stale_check_failed",
                            err,
                        ),
                    };
                }
            }
        } else if !tool.is_read_only() && was_prompted {
            return OrchestratedCallOutcome {
                call_id: inv.call_id.clone(),
                tool_name: inv.name.clone(),
                is_denied: false,
                duration_ms: elapsed_ms_since(exec_started),
                result: ToolExecutionResult::failure(
                    format!("工具 {} 缺少审批前工作簿版本基线，已中止执行", inv.name),
                    "missing_captured_revision",
                    "审批前未捕获工作簿版本基线（captured_revision），为防状态漂移已拒绝执行。",
                ),
            };
        }

        if ctx.cancel.is_cancelled() {
            return cancelled_outcome(inv);
        }
        match run(prompter) {
            Ok(mut result) => {
                if result.ok && !ctx.cancel.is_cancelled() {
                    let pending_overwrites = ctx.cancel.take_pending_overwrites();
                    let explicitly_approved =
                        was_prompted || ctx.cancel.was_tool_explicitly_approved();
                    if explicitly_approved {
                        ctx.cancel.reset_unconfirmed_overwrites();
                    } else if pending_overwrites > 0 {
                        ctx.cancel
                            .record_unconfirmed_overwrites(pending_overwrites, used_session_rule);
                    }
                    if let Some(rule) = pending_grant {
                        self.approvals.remember(rule);
                    }
                }
                let duration_ms = elapsed_ms_since(exec_started);
                let (bounded_output, was_truncated) =
                    truncate_tool_output(result.output, self.max_output_bytes);
                result.output = bounded_output;
                if was_truncated {
                    result.warnings.push(format!(
                        "工具 {} 输出超过 {} 字节上限，已按首尾截断",
                        inv.name, self.max_output_bytes
                    ));
                }
                OrchestratedCallOutcome {
                    call_id: inv.call_id.clone(),
                    tool_name: inv.name.clone(),
                    is_denied: false,
                    duration_ms,
                    result,
                }
            }
            Err(ToolRunError::Denied(reason)) => denied_outcome(inv, reason),
            Err(ToolRunError::Failed(err)) => {
                let duration_ms = elapsed_ms_since(exec_started);
                let code = if ctx.cancel.is_cancelled() {
                    "cancelled"
                } else {
                    "execution_failed"
                };
                OrchestratedCallOutcome {
                    call_id: inv.call_id.clone(),
                    tool_name: inv.name.clone(),
                    is_denied: false,
                    duration_ms,
                    result: ToolExecutionResult::failure(
                        format!("工具 {} 执行失败", inv.name),
                        code,
                        err,
                    ),
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExecutionRun {
    ParallelReads(usize, usize),
    Serial(usize),
}

fn partition_execution_runs(
    invocations: &[ToolInvocation],
    router: &ToolRouter,
    enable_parallel_reads: bool,
) -> Vec<ExecutionRun> {
    let mut runs = Vec::new();
    let mut idx = 0usize;
    while idx < invocations.len() {
        if enable_parallel_reads && is_parallel_read_eligible(&invocations[idx], router) {
            let start = idx;
            while idx < invocations.len() && is_parallel_read_eligible(&invocations[idx], router) {
                idx += 1;
            }
            runs.push(ExecutionRun::ParallelReads(start, idx));
        } else {
            runs.push(ExecutionRun::Serial(idx));
            idx += 1;
        }
    }
    runs
}

fn is_parallel_read_eligible(inv: &ToolInvocation, router: &ToolRouter) -> bool {
    // Even a read-only MCP call may need an interactive approval (one slot
    // per session). Keep it off the shared pool and serialize those prompts.
    router.get(&inv.name).is_some_and(|tool| {
        tool.is_read_only() && tool.supports_parallel()
            && matches!(tool.source(), super::protocol::ToolSource::Native)
    })
}

fn denied_outcome(inv: &ToolInvocation, reason: String) -> OrchestratedCallOutcome {
    let reason_clean = if reason.trim().is_empty() {
        "用户拒绝了本次操作".to_owned()
    } else {
        reason.trim().to_owned()
    };
    OrchestratedCallOutcome {
        call_id: inv.call_id.clone(),
        tool_name: inv.name.clone(),
        is_denied: true,
        duration_ms: 0,
        result: ToolExecutionResult {
            ok: false,
            output: json!({
                "ok": false,
                "denied": true,
                "error_code": "approval_denied",
                "reason": reason_clean,
                "tool": inv.name,
                "hint": "用户拒绝了本次调用，请结合原因调整方案或向用户说明，不要盲目重复相同操作。",
            }),
            summary: format!(
                "用户已拒绝 {}：{}",
                inv.name, reason_clean
            ),
            undo_ids: Vec::new(),
            exported_files: Vec::new(),
            mutated_workbook: false,
            warnings: Vec::new(),
        },
    }
}

fn cancelled_outcome(inv: &ToolInvocation) -> OrchestratedCallOutcome {
    OrchestratedCallOutcome {
        call_id: inv.call_id.clone(),
        tool_name: inv.name.clone(),
        is_denied: false,
        duration_ms: 0,
        result: ToolExecutionResult::failure(
            format!("工具 {} 已取消执行", inv.name),
            "cancelled",
            "已停止生成",
        ),
    }
}

fn skipped_after_room_rejection_outcome(
    inv: &ToolInvocation,
    reason: &str,
) -> OrchestratedCallOutcome {
    OrchestratedCallOutcome {
        call_id: inv.call_id.clone(),
        tool_name: inv.name.clone(),
        is_denied: false,
        duration_ms: 0,
        result: ToolExecutionResult {
            ok: false,
            output: json!({
                "ok": false,
                "executed": false,
                "error_code": "skipped_after_room_rejection",
                "error": format!("前序协作操作被房间拒绝（{reason}），已跳过后续依赖操作"),
            }),
            summary: format!("已跳过 {}（前序协作操作被拒绝）", inv.name),
            undo_ids: Vec::new(),
            exported_files: Vec::new(),
            mutated_workbook: false,
            warnings: Vec::new(),
        },
    }
}

/// Enforces a strict UTF-8-safe byte cap on a JSON tool output, preserving
/// structured head + tail context and exact truncation metadata when oversized.
#[must_use]
pub fn truncate_tool_output(value: JsonValue, max_bytes: usize) -> (JsonValue, bool) {
    let serialized = serde_json::to_string(&value).unwrap_or_default();
    if serialized.len() <= max_bytes {
        return (value, false);
    }

    let preserved_ok = value.get("ok").and_then(JsonValue::as_bool);
    let preserved_code = value
        .get("error_code")
        .and_then(JsonValue::as_str)
        .map(str::to_owned);

    let mut obj = serde_json::Map::new();
    if let Some(ok) = preserved_ok {
        obj.insert("ok".to_owned(), JsonValue::Bool(ok));
    }
    if let Some(code) = preserved_code {
        obj.insert("error_code".to_owned(), JsonValue::String(code));
    }
    obj.insert("truncated".to_owned(), JsonValue::Bool(true));
    obj.insert("original_bytes".to_owned(), json!(serialized.len()));
    obj.insert("max_bytes".to_owned(), json!(max_bytes));
    obj.insert("omitted_bytes".to_owned(), json!(serialized.len()));
    obj.insert("head".to_owned(), json!(""));
    obj.insert("tail".to_owned(), json!(""));
    obj.insert(
        "notice".to_owned(),
        JsonValue::String(
            "工具输出超过字节上限，已保留首尾片段；如需完整结果请缩小查询范围或分页读取。"
                .to_owned(),
        ),
    );

    // The fragments are already JSON. Encoding them as strings escapes every
    // quote and backslash again. Budget those bytes, including the envelope.
    let mut overhead = serde_json::to_vec(&obj).unwrap_or_default().len();
    for key in ["error_code", "notice"] {
        if overhead <= max_bytes { break; }
        obj.remove(key);
        overhead = serde_json::to_vec(&obj).unwrap_or_default().len();
    }
    if overhead > max_bytes {
        let minimal = json!({"truncated":true, "ok":preserved_ok});
        if minimal.to_string().len() <= max_bytes { return (minimal, true); }
        return (if max_bytes >= 2 { json!({}) } else { json!(0) }, true);
    }
    let budget = max_bytes - overhead;
    let fit = |mut bytes: Box<dyn Iterator<Item = u8> + '_>, limit: usize| {
        let mut used = 0;
        let count = bytes.by_ref().take_while(|b| {
            let n = if matches!(*b, b'"' | b'\\') { 2 } else { 1 };
            if used + n > limit { return false; }
            used += n;
            true
        }).count();
        (count, used)
    };
    let (head, used) = fit(Box::new(serialized.bytes()), budget * 3 / 5);
    let (tail, _) = fit(Box::new(serialized.bytes().rev()), budget - used);
    let head_end = floor_char_boundary(&serialized, head);
    let tail_start = ceil_char_boundary(&serialized, serialized.len() - tail);
    obj.insert("omitted_bytes".to_owned(), json!(tail_start - head_end));
    obj.insert("head".to_owned(), json!(&serialized[..head_end]));
    obj.insert("tail".to_owned(), json!(&serialized[tail_start..]));
    (JsonValue::Object(obj), true)
}

fn floor_char_boundary(s: &str, max_idx: usize) -> usize {
    let mut idx = max_idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn ceil_char_boundary(s: &str, min_idx: usize) -> usize {
    let mut idx = min_idx.min(s.len());
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier, Mutex};

    use super::*;
    use crate::ai_runtime::patch::{
        CollabDeliveryStatus, PatchCommitReceipt, PatchCommitStats, PatchPreview,
        PendingRoomTxKind, WorkbookPatch,
    };
    use crate::ai_runtime::protocol::{ApprovalId, WorkbookRevision};
    use crate::ai_runtime::traits::{
        CancelToken, ReadQuery, SandboxSnapshot, StagedSandboxPatchBox, StaleCheckResult,
        ToolDefinition, ToolRuntime, WorkbookEnvSnapshot, WorkbookHostPort,
    };

    struct DummyHost {
        revision: Mutex<WorkbookRevision>,
    }

    impl DummyHost {
        fn new(rev: WorkbookRevision) -> Self {
            Self {
                revision: Mutex::new(rev),
            }
        }

        fn bump_epoch(&self) {
            let mut g = self.revision.lock().unwrap();
            g.wb_epoch += 1;
        }
    }

    impl WorkbookHostPort for DummyHost {
        fn current_revision(&self) -> Result<WorkbookRevision, String> {
            Ok(*self.revision.lock().unwrap())
        }

        fn environment_snapshot(&self) -> Result<WorkbookEnvSnapshot, String> {
            Ok(WorkbookEnvSnapshot::default())
        }

        fn check_staleness(&self, expected: WorkbookRevision) -> Result<StaleCheckResult, String> {
            let current = *self.revision.lock().unwrap();
            Ok(StaleCheckResult {
                is_stale: current != expected,
                current_revision: current,
                reason: (current != expected).then(|| "revision drifted".to_owned()),
            })
        }

        fn execute_read(
            &self,
            _query: ReadQuery,
            _cancel: &CancelToken,
        ) -> Result<JsonValue, String> {
            Ok(json!({ "ok": true }))
        }

        fn preview_patch(
            &self,
            patch: &WorkbookPatch,
            _cancel: &CancelToken,
        ) -> Result<PatchPreview, String> {
            Ok(PatchPreview {
                summary: patch.summary.clone(),
                risk: patch.max_risk_hint(),
                overwritten_non_blank_cells: 0,
                clears_non_blank: None,
                requires_private_parts_consent: false,
                lifts_sheet_protection: false,
                sheet_previews: Vec::new(),
                captured_revision: *self.revision.lock().unwrap(),
                settled_pending_calc: false,
                notes: Vec::new(),
            })
        }

        fn commit_patch(
            &self,
            patch: WorkbookPatch,
            _cancel: &CancelToken,
        ) -> Result<PatchCommitReceipt, String> {
            let mut g = self.revision.lock().unwrap();
            g.wb_epoch += 1;
            Ok(PatchCommitReceipt {
                summary: patch.summary,
                mutated_workbook: true,
                undo_ids: vec![1],
                collab: CollabDeliveryStatus::LocalCommitted,
                revision_after: *g,
                active_sheet: "Sheet1".to_owned(),
                stats: PatchCommitStats::default(),
                details: json!({ "ok": true }),
            })
        }

        fn capture_sandbox_snapshot(
            &self,
            _require_calculated: bool,
            _cancel: &CancelToken,
        ) -> Result<SandboxSnapshot, String> {
            Err("unused".to_owned())
        }

        fn commit_staged_sandbox_patch(
            &self,
            _patch: StagedSandboxPatchBox,
            _expected_revision: Option<WorkbookRevision>,
            _cancel: &CancelToken,
        ) -> Result<PatchCommitReceipt, String> {
            Err("unused".to_owned())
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

    struct ScriptedPrompter {
        next_id: AtomicU64,
        decisions: Mutex<VecDeque<ApprovalDecision>>,
        seen_requests: Mutex<Vec<ApprovalRequest>>,
        on_prompt: Option<Arc<dyn Fn(&ApprovalRequest) + Send + Sync>>,
    }

    impl ScriptedPrompter {
        fn new(decisions: Vec<ApprovalDecision>) -> Self {
            Self {
                next_id: AtomicU64::new(1),
                decisions: Mutex::new(decisions.into()),
                seen_requests: Mutex::new(Vec::new()),
                on_prompt: None,
            }
        }

        fn with_hook(
            decisions: Vec<ApprovalDecision>,
            hook: impl Fn(&ApprovalRequest) + Send + Sync + 'static,
        ) -> Self {
            Self {
                next_id: AtomicU64::new(1),
                decisions: Mutex::new(decisions.into()),
                seen_requests: Mutex::new(Vec::new()),
                on_prompt: Some(Arc::new(hook)),
            }
        }

        fn prompt_count(&self) -> usize {
            self.seen_requests.lock().unwrap().len()
        }
    }

    impl ApprovalPrompter for ScriptedPrompter {
        fn request_approval(&self, request: ApprovalRequest) -> Result<ApprovalDecision, String> {
            if let Some(hook) = &self.on_prompt {
                hook(&request);
            }
            self.seen_requests.lock().unwrap().push(request);
            self.decisions
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| "no scripted approval decision".to_owned())
        }

        fn next_approval_id(&self) -> ApprovalId {
            self.next_id.fetch_add(1, Ordering::Relaxed)
        }
    }

    struct BarrierReadTool {
        tool_name: String,
        barrier: Arc<Barrier>,
        in_flight: Arc<AtomicUsize>,
        peak_in_flight: Arc<AtomicUsize>,
        log: Arc<Mutex<Vec<String>>>,
    }

    impl ToolRuntime for BarrierReadTool {
        fn name(&self) -> &str {
            &self.tool_name
        }

        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: self.tool_name.clone(),
                description: "parallel read probe".to_owned(),
                parameters: json!({"type": "object", "properties": {}}),
                strict: false,
            }
        }

        fn is_read_only(&self) -> bool {
            true
        }

        fn assess_approval(
            &self,
            _invocation: &ToolInvocation,
            _ctx: &ToolExecutionContext<'_>,
        ) -> Result<ApprovalRequirement, String> {
            Ok(ApprovalRequirement::Approved)
        }

        fn execute(
            &self,
            invocation: &ToolInvocation,
            ctx: &ToolExecutionContext<'_>,
        ) -> Result<ToolExecutionResult, String> {
            if invocation.arguments["cancel"] == true {
                ctx.cancel.cancel();
            }
            let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak_in_flight.fetch_max(now, Ordering::SeqCst);
            // Synchronize all threads in the parallel run: if execution were
            // sequential this barrier would deadlock, proving real parallelism.
            self.barrier.wait();
            self.log
                .lock()
                .unwrap()
                .push(format!("read:{}", invocation.call_id));
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            Ok(ToolExecutionResult::success(
                format!("read {}", invocation.call_id),
                json!({
                    "ok": true,
                    "call_id": invocation.call_id,
                    "worker": format!("{:?}", std::thread::current().id()),
                }),
            ))
        }
    }

    struct RecordingMutTool {
        tool_name: String,
        risk: RiskLevel,
        suggested_rule: Option<ApprovalRule>,
        forbidden_reason: Option<String>,
        in_flight_reads: Arc<AtomicUsize>,
        log: Arc<Mutex<Vec<String>>>,
        payload_bytes: usize,
    }

    impl ToolRuntime for RecordingMutTool {
        fn name(&self) -> &str {
            &self.tool_name
        }

        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: self.tool_name.clone(),
                description: "mutating probe".to_owned(),
                parameters: json!({"type": "object", "properties": {}}),
                strict: false,
            }
        }

        fn is_read_only(&self) -> bool {
            false
        }

        fn assess_approval(
            &self,
            _invocation: &ToolInvocation,
            ctx: &ToolExecutionContext<'_>,
        ) -> Result<ApprovalRequirement, String> {
            if let Some(reason) = &self.forbidden_reason {
                return Ok(ApprovalRequirement::Forbidden {
                    reason: reason.clone(),
                });
            }
            if ctx.approval_policy == ApprovalPolicy::Never {
                return Ok(ApprovalRequirement::Approved);
            }
            Ok(ApprovalRequirement::NeedsApproval {
                risk: self.risk,
                summary: format!("execute {}", self.tool_name),
                detail: None,
                suggested_rule: self.suggested_rule.clone(),
                preview: None,
                captured_revision: ctx.host.current_revision().ok(),
            })
        }

        fn execute(
            &self,
            invocation: &ToolInvocation,
            _ctx: &ToolExecutionContext<'_>,
        ) -> Result<ToolExecutionResult, String> {
            // Strict serial barrier invariant: zero parallel reads may be running.
            assert_eq!(
                self.in_flight_reads.load(Ordering::SeqCst),
                0,
                "mutating tool ran concurrently with read-only tools"
            );
            self.log
                .lock()
                .unwrap()
                .push(format!("write:{}", invocation.call_id));
            let body = if self.payload_bytes > 0 {
                json!({
                    "ok": true,
                    "call_id": invocation.call_id,
                    "blob": "数据".repeat(self.payload_bytes / 6 + 1),
                })
            } else {
                json!({ "ok": true, "call_id": invocation.call_id })
            };
            let mut res = ToolExecutionResult::success("mutated", body);
            res.mutated_workbook = true;
            res.undo_ids = vec![7];
            Ok(res)
        }
    }

    fn make_ctx<'a>(
        host: &'a dyn WorkbookHostPort,
        cancel: &'a CancelToken,
        policy: ApprovalPolicy,
    ) -> ToolExecutionContext<'a> {
        ToolExecutionContext {
            host,
            code_backend: None,
            approval_policy: policy,
            confirm_blank_writes: true,
            mounts: &[],
            output_dir: None,
            cancel,
            progress_sink: None,
        }
    }

    fn inv(call_id: &str, name: &str) -> ToolInvocation {
        ToolInvocation {
            turn_id: 1,
            call_id: call_id.to_owned(),
            name: name.to_owned(),
            arguments: json!({}),
        }
    }

    #[test]
    fn bounded_read_workers_are_reused_and_preserve_cancelled_call_order() {
        let host = DummyHost::new(WorkbookRevision::new(1, 1, 1));
        let cancel = CancelToken::new();
        let ctx = make_ctx(&host, &cancel, ApprovalPolicy::AskEveryMutation);
        let router = ToolRouter::new();
        let log = Arc::new(Mutex::new(Vec::new()));
        router.register(Arc::new(BarrierReadTool {
            tool_name: "read".to_owned(),
            barrier: Arc::new(Barrier::new(1)),
            in_flight: Arc::new(AtomicUsize::new(0)),
            peak_in_flight: Arc::new(AtomicUsize::new(0)),
            log: Arc::clone(&log),
        }));
        let orch = ToolOrchestrator::new().with_max_parallel_reads(usize::MAX);
        let prompter = ScriptedPrompter::new(vec![]);
        let workers = read_pool().unwrap()
            .broadcast(|_| format!("{:?}", std::thread::current().id()));
        assert_eq!(workers.len(), DEFAULT_MAX_PARALLEL_READS);
        let mut batch: Vec<_> = (0..64).map(|i| inv(&i.to_string(), "read")).collect();
        for count in [16, 64, 16] {
            let outcomes = orch.execute_batch(&batch[..count], &router, &ctx, &prompter, true);
            assert_eq!(outcomes.len(), count);
            for (call, outcome) in batch.iter().zip(outcomes) {
                assert!(outcome.result.ok);
                assert_eq!(call.call_id, outcome.call_id);
                let worker = outcome.result.output["worker"].as_str().unwrap();
                assert!(workers.iter().any(|id| id == worker));
            }
        }
        log.lock().unwrap().clear();
        batch[0].arguments = json!({"cancel":true});
        let outcomes = orch.execute_batch(&batch, &router, &ctx, &prompter, true);
        assert_eq!(outcomes.len(), batch.len());
        assert!(log.lock().unwrap().len() <= DEFAULT_MAX_PARALLEL_READS);
        for (call, outcome) in batch.iter().zip(outcomes).skip(DEFAULT_MAX_PARALLEL_READS) {
            assert_eq!(call.call_id, outcome.call_id);
            assert_eq!(outcome.result.output["error_code"], json!("cancelled"));
        }
    }

    #[test]
    fn parallel_reads_execute_concurrently_preserve_order_and_respect_mutation_barrier() {
        let host = DummyHost::new(WorkbookRevision::new(1, 1, 1));
        let cancel = CancelToken::new();
        let router = ToolRouter::new();
        let log = Arc::new(Mutex::new(Vec::new()));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));

        // First parallel run has 3 reads, then 1 write barrier, then 2 reads.
        let barrier_a = Arc::new(Barrier::new(3));
        let barrier_b = Arc::new(Barrier::new(2));

        router.register(Arc::new(BarrierReadTool {
            tool_name: "read_a".to_owned(),
            barrier: barrier_a,
            in_flight: Arc::clone(&in_flight),
            peak_in_flight: Arc::clone(&peak),
            log: Arc::clone(&log),
        }));
        router.register(Arc::new(BarrierReadTool {
            tool_name: "read_b".to_owned(),
            barrier: barrier_b,
            in_flight: Arc::clone(&in_flight),
            peak_in_flight: Arc::clone(&peak),
            log: Arc::clone(&log),
        }));
        router.register(Arc::new(RecordingMutTool {
            tool_name: "write_x".to_owned(),
            risk: RiskLevel::ReversibleWrite,
            suggested_rule: None,
            forbidden_reason: None,
            in_flight_reads: Arc::clone(&in_flight),
            log: Arc::clone(&log),
            payload_bytes: 0,
        }));

        let batch = vec![
            inv("c1", "read_a"),
            inv("c2", "read_a"),
            inv("c3", "read_a"),
            inv("c4", "write_x"),
            inv("c5", "read_b"),
            inv("c6", "read_b"),
        ];

        let orch = ToolOrchestrator::new();
        let prompter = ScriptedPrompter::new(vec![ApprovalDecision::Approve]);
        let ctx = make_ctx(&host, &cancel, ApprovalPolicy::AskEveryMutation);

        let outcomes = orch.execute_batch(&batch, &router, &ctx, &prompter, true);
        let ids: Vec<&str> = outcomes.iter().map(|o| o.call_id.as_str()).collect();
        assert_eq!(ids, vec!["c1", "c2", "c3", "c4", "c5", "c6"]);
        assert!(outcomes.iter().all(|o| o.result.ok && !o.is_denied));
        assert!(
            peak.load(Ordering::SeqCst) >= 3,
            "expected >=3 concurrent reads, got {}",
            peak.load(Ordering::SeqCst)
        );

        // Verify strict ordering around the serial mutation barrier: all 3 reads
        // of batch A finished before write c4, and both reads of batch B ran after c4.
        let events = log.lock().unwrap();
        let write_pos = events
            .iter()
            .position(|e| e == "write:c4")
            .expect("write recorded");
        assert_eq!(write_pos, 3, "write must occur strictly after first 3 reads: {events:?}");
        assert!(events[..3].iter().all(|e| e.starts_with("read:c1")
            || e.starts_with("read:c2")
            || e.starts_with("read:c3")));
        assert!(events[4..].iter().all(|e| e == "read:c5" || e == "read:c6"));
    }

    #[test]
    fn approval_decisions_support_approve_session_rule_and_non_fatal_deny() {
        let host = DummyHost::new(WorkbookRevision::new(1, 1, 1));
        let cancel = CancelToken::new();
        let router = ToolRouter::new();
        let log = Arc::new(Mutex::new(Vec::new()));
        let zero_reads = Arc::new(AtomicUsize::new(0));

        router.register(Arc::new(RecordingMutTool {
            tool_name: "patch_tool".to_owned(),
            risk: RiskLevel::ReversibleWrite,
            suggested_rule: Some(ApprovalRule::PatchCategory {
                category: "set_cells".to_owned(),
            }),
            forbidden_reason: None,
            in_flight_reads: Arc::clone(&zero_reads),
            log: Arc::clone(&log),
            payload_bytes: 0,
        }));
        router.register(Arc::new(RecordingMutTool {
            tool_name: "blocked_tool".to_owned(),
            risk: RiskLevel::DestructiveOrExternal,
            suggested_rule: None,
            forbidden_reason: Some("未授权输出目录".to_owned()),
            in_flight_reads: Arc::clone(&zero_reads),
            log: Arc::clone(&log),
            payload_bytes: 0,
        }));

        let orch = ToolOrchestrator::new();
        let prompter = ScriptedPrompter::new(vec![
            ApprovalDecision::Deny {
                reason: "请先不要修改汇总列".to_owned(),
            },
            ApprovalDecision::ApproveForSession {
                rule: ApprovalRule::PatchCategory {
                    category: "set_cells".to_owned(),
                },
            },
        ]);
        let ctx = make_ctx(&host, &cancel, ApprovalPolicy::AskEveryMutation);

        // Call 1: Denied -> non-fatal structured denial output, turn continues!
        // Call 2: ApproveForSession -> prompts once, records rule, executes.
        // Call 3: Reuses remembered session rule -> zero additional prompts!
        // Call 4: Forbidden -> structured forbidden error without prompting.
        let batch = vec![
            inv("d1", "patch_tool"),
            inv("d2", "patch_tool"),
            inv("d3", "patch_tool"),
            inv("d4", "blocked_tool"),
        ];
        let outcomes = orch.execute_batch(&batch, &router, &ctx, &prompter, true);
        assert_eq!(outcomes.len(), 4);

        assert!(outcomes[0].is_denied);
        assert!(!outcomes[0].result.ok);
        assert_eq!(outcomes[0].result.output["denied"], json!(true));
        assert_eq!(outcomes[0].result.output["reason"], json!("请先不要修改汇总列"));

        assert!(!outcomes[1].is_denied);
        assert!(outcomes[1].result.ok);
        assert!(!outcomes[2].is_denied);
        assert!(outcomes[2].result.ok);
        assert_eq!(
            prompter.prompt_count(),
            2,
            "third call should reuse session rule without prompting"
        );

        assert!(!outcomes[3].is_denied);
        assert!(!outcomes[3].result.ok);
        assert_eq!(outcomes[3].result.output["error_code"], json!("forbidden"));
        assert_eq!(outcomes[3].result.output["forbidden"], json!(true));

        assert_eq!(
            *log.lock().unwrap(),
            vec!["write:d2".to_owned(), "write:d3".to_owned()]
        );
    }

    #[test]
    fn anti_drift_recheck_blocks_stale_mutation_after_approval() {
        let host = Arc::new(DummyHost::new(WorkbookRevision::new(10, 2, 1)));
        let rule = ApprovalRule::SheetOperation {
            doc_uid: 10,
            sheet_identity: 1,
            category: "set_cells".to_owned(),
            risk: RiskLevel::ReversibleWrite,
        };
        let cancel = CancelToken::new();
        let router = ToolRouter::new();
        let log = Arc::new(Mutex::new(Vec::new()));

        router.register(Arc::new(RecordingMutTool {
            tool_name: "patch_tool".to_owned(),
            risk: RiskLevel::ReversibleWrite,
            suggested_rule: Some(rule.clone()),
            forbidden_reason: None,
            in_flight_reads: Arc::new(AtomicUsize::new(0)),
            log: Arc::clone(&log),
            payload_bytes: 0,
        }));

        let host_for_hook = Arc::clone(&host);
        let prompter = ScriptedPrompter::with_hook(
            vec![ApprovalDecision::ApproveForSession { rule }],
            move |_| host_for_hook.bump_epoch(),
        );

        let orch = ToolOrchestrator::new();
        let ctx = make_ctx(host.as_ref(), &cancel, ApprovalPolicy::AskEveryMutation);
        let outcome = orch.execute_single(&inv("s1", "patch_tool"), &router, &ctx, &prompter);
        assert!(!outcome.result.ok);
        assert!(!outcome.is_denied);
        assert_eq!(outcome.result.output["error_code"], json!("stale_revision"));
        assert!(log.lock().unwrap().is_empty(), "stale tool must not execute");
        assert!(orch.approval_store().is_empty());
    }

    #[test]
    fn bounded_output_truncation_preserves_utf8_head_tail_and_metadata() {
        let host = DummyHost::new(WorkbookRevision::new(1, 1, 1));
        let cancel = CancelToken::new();
        let router = ToolRouter::new();
        router.register(Arc::new(RecordingMutTool {
            tool_name: "big_out".to_owned(),
            risk: RiskLevel::ReversibleWrite,
            suggested_rule: None,
            forbidden_reason: None,
            in_flight_reads: Arc::new(AtomicUsize::new(0)),
            log: Arc::new(Mutex::new(Vec::new())),
            payload_bytes: 4096,
        }));

        let orch = ToolOrchestrator::new().with_max_output_bytes(600);
        let prompter = ScriptedPrompter::new(vec![]);
        let ctx = make_ctx(&host, &cancel, ApprovalPolicy::Never);
        let outcome = orch.execute_single(&inv("t1", "big_out"), &router, &ctx, &prompter);
        assert!(outcome.result.ok);
        assert_eq!(outcome.result.output["truncated"], json!(true));
        assert!(
            outcome.result.output["original_bytes"].as_u64().unwrap() > 600,
            "original size should be recorded"
        );
        assert!(
            outcome.result.output["omitted_bytes"].as_u64().unwrap() > 0,
            "omitted bytes should be positive"
        );
        assert!(!outcome.result.output["head"].as_str().unwrap().is_empty());
        assert!(!outcome.result.output["tail"].as_str().unwrap().is_empty());
        assert!(!outcome.result.warnings.is_empty());
    }

    #[test]
    fn session_approval_store_respects_sheet_rule_risk_and_prefix_matching() {
        let store = SessionApprovalStore::new();
        store.remember(ApprovalRule::WorkbookSheetWrites { sheet_identity: 42 });
        store.remember(ApprovalRule::ToolPrefix {
            prefix: "mcp__erp__".to_owned(),
        });
        store.remember(ApprovalRule::SandboxExportDir {
            output_dir: PathBuf::from("C:/out"),
        });

        let sheet_rule = ApprovalRule::WorkbookSheetWrites { sheet_identity: 42 };
        assert!(store.is_tool_approved(
            "apply_workbook_patch",
            Some(&sheet_rule),
            RiskLevel::ReversibleWrite
        ));
        assert!(
            !store.is_tool_approved(
                "apply_workbook_patch",
                Some(&sheet_rule),
                RiskLevel::DestructiveOrExternal
            ),
            "sheet write rule must never auto-approve destructive operations"
        );

        assert!(
            store.is_tool_approved(
                "mcp__erp__query_invoices",
                None,
                RiskLevel::ReversibleWrite
            ),
            "prefix rule may cover non-destructive tools"
        );
        assert!(
            !store.is_tool_approved(
                "mcp__erp__query_invoices",
                None,
                RiskLevel::DestructiveOrExternal
            ),
            "ToolPrefix rule must NEVER auto-approve DestructiveOrExternal operations"
        );
        assert!(store.matches_rule(&ApprovalRule::ToolName {
            tool: "mcp__erp__query_invoices".to_owned(),
        }));
        assert!(!store.is_tool_approved(
            "mcp__other__delete",
            None,
            RiskLevel::DestructiveOrExternal
        ));
        assert!(store.is_tool_approved(
            "run_python",
            Some(&ApprovalRule::SandboxExportDir {
                output_dir: PathBuf::from("C:/out"),
            }),
            RiskLevel::DestructiveOrExternal
        ));
    }

    #[test]
    fn room_rejected_mutation_short_circuits_subsequent_calls_in_batch() {
        struct RoomRejectTool {
            executed: Arc<AtomicUsize>,
            reject: bool,
            name: &'static str,
        }
        impl ToolRuntime for RoomRejectTool {
            fn name(&self) -> &str {
                self.name
            }
            fn definition(&self) -> ToolDefinition {
                ToolDefinition {
                    name: self.name.to_owned(),
                    description: "test".to_owned(),
                    parameters: json!({"type": "object"}),
                    strict: false,
                }
            }
            fn is_read_only(&self) -> bool {
                false
            }
            fn assess_approval(
                &self,
                _inv: &ToolInvocation,
                _ctx: &ToolExecutionContext<'_>,
            ) -> Result<ApprovalRequirement, String> {
                Ok(ApprovalRequirement::Approved)
            }
            fn execute(
                &self,
                _inv: &ToolInvocation,
                _ctx: &ToolExecutionContext<'_>,
            ) -> Result<ToolExecutionResult, String> {
                self.executed.fetch_add(1, Ordering::SeqCst);
                if self.reject {
                    Ok(ToolExecutionResult::failure(
                        "房间拒绝",
                        "room_rejected",
                        "工作表重命名被房主拒绝",
                    ))
                } else {
                    Ok(ToolExecutionResult::success("ok", json!({"ok": true})))
                }
            }
        }

        let exec_first = Arc::new(AtomicUsize::new(0));
        let exec_second = Arc::new(AtomicUsize::new(0));
        let router = ToolRouter::new();
        router.register(Arc::new(RoomRejectTool {
            executed: Arc::clone(&exec_first),
            reject: true,
            name: "manage_sheet",
        }));
        router.register(Arc::new(RoomRejectTool {
            executed: Arc::clone(&exec_second),
            reject: false,
            name: "set_cells",
        }));

        let host = DummyHost::new(WorkbookRevision::new(1, 1, 1));
        let cancel = CancelToken::new();
        let ctx = make_ctx(&host, &cancel, ApprovalPolicy::Never);
        let prompter = ScriptedPrompter::new(vec![]);
        let orch = ToolOrchestrator::new();

        let outcomes = orch.execute_batch(
            &[
                ToolInvocation {
                    turn_id: 1,
                    call_id: "c1".to_owned(),
                    name: "manage_sheet".to_owned(),
                    arguments: json!({}),
                },
                ToolInvocation {
                    turn_id: 1,
                    call_id: "c2".to_owned(),
                    name: "set_cells".to_owned(),
                    arguments: json!({}),
                },
            ],
            &router,
            &ctx,
            &prompter,
            true,
        );

        assert_eq!(outcomes.len(), 2);
        assert_eq!(exec_first.load(Ordering::SeqCst), 1);
        assert_eq!(exec_second.load(Ordering::SeqCst), 0);
        assert_eq!(outcomes[0].result.output["error_code"], json!("room_rejected"));
        assert_eq!(outcomes[1].result.output["ok"], json!(false));
        assert_eq!(outcomes[1].result.output["executed"], json!(false));
        assert_eq!(
            outcomes[1].result.output["error_code"],
            json!("skipped_after_room_rejection")
        );
    }

    #[test]
    fn prompted_mutation_without_captured_revision_fails_closed() {
        struct MissingRevMutTool {
            executed: Arc<AtomicUsize>,
        }
        impl ToolRuntime for MissingRevMutTool {
            fn name(&self) -> &str {
                "missing_rev_mut"
            }
            fn definition(&self) -> ToolDefinition {
                ToolDefinition {
                    name: "missing_rev_mut".to_owned(),
                    description: "test".to_owned(),
                    parameters: json!({"type": "object"}),
                    strict: false,
                }
            }
            fn is_read_only(&self) -> bool {
                false
            }
            fn assess_approval(
                &self,
                _invocation: &ToolInvocation,
                _ctx: &ToolExecutionContext<'_>,
            ) -> Result<ApprovalRequirement, String> {
                Ok(ApprovalRequirement::NeedsApproval {
                    risk: RiskLevel::DestructiveOrExternal,
                    summary: "missing rev".to_owned(),
                    detail: None,
                    suggested_rule: None,
                    preview: None,
                    captured_revision: None,
                })
            }
            fn execute(
                &self,
                _invocation: &ToolInvocation,
                _ctx: &ToolExecutionContext<'_>,
            ) -> Result<ToolExecutionResult, String> {
                self.executed.fetch_add(1, Ordering::SeqCst);
                Ok(ToolExecutionResult::success("ran", json!({"ok": true})))
            }
        }

        let executed = Arc::new(AtomicUsize::new(0));
        let router = ToolRouter::new();
        router.register(Arc::new(MissingRevMutTool {
            executed: Arc::clone(&executed),
        }));
        let host = DummyHost::new(WorkbookRevision::new(1, 1, 1));
        let cancel = CancelToken::new();
        let ctx = make_ctx(&host, &cancel, ApprovalPolicy::OnRequest);
        let prompter = ScriptedPrompter::new(vec![ApprovalDecision::Approve]);
        let orch = ToolOrchestrator::new();

        let out = orch.execute_single(&inv("m1", "missing_rev_mut"), &router, &ctx, &prompter);
        assert!(!out.result.ok);
        assert_eq!(
            out.result.output["error_code"],
            json!("missing_captured_revision")
        );
        assert_eq!(
            executed.load(Ordering::SeqCst),
            0,
            "prompted mutation without captured_revision must fail closed"
        );
    }
}
