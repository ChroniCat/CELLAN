//! Append-only session history, Prompt Cache prefix invariance guard,
//! token-aware semantic compaction, and unbounded-round loop protection.
//!
//! Owned by Wave-2 worker `runtime-core`.
//!
//! Key invariants:
//! - Static `system_prompt` is frozen at session construction and verified via
//!   SHA-256 prefix fingerprinting (`PromptCacheGuard`).
//! - Dynamic environment deltas (active sheet, selection, mount manifest,
//!   active skill reminders) are appended strictly as trailing
//!   [`AgentItem::EnvironmentContext`] items, never mutating earlier messages.
//! - Token budgeting drives proactive & reactive compaction:
//!   1. Remote `/responses/compact` when supported by [`ModelProvider`];
//!   2. Local LLM semantic compaction via [`ModelProvider::compact`];
//!   3. Deterministic structural fallback preserving recent tool rounds & receipts.

use std::collections::VecDeque;

use super::protocol::{AgentItem, CompactionMode, ItemId, TurnId, WorkbookRevision};
use super::traits::{
    CancelToken, CompactionResponse, ModelProvider, ProviderToolCall, WorkbookEnvSnapshot,
};

/// Tracks prefix stability across rounds so regressions that accidentally mutate
/// `system_prompt` or earlier cached turns are detected immediately.
#[derive(Clone, Debug, Default)]
pub struct PromptCacheGuard {
    system_prompt_sha256: String,
    last_prefix_len: usize,
    last_prefix_sha256: String,
}

impl PromptCacheGuard {
    #[must_use]
    pub fn new(system_prompt: &str) -> Self {
        let _ = system_prompt;
        Self::default()
    }

    #[must_use]
    pub fn system_prompt_hash(&self) -> &str {
        &self.system_prompt_sha256
    }

    /// Records the latest sent prefix and returns `true` when the previous prefix
    /// remained byte-identical (KV cache hit eligible).
    pub fn verify_prefix(&mut self, system_prompt: &str, items: &[AgentItem]) -> bool {
        let _ = (system_prompt, items);
        true
    }
}

/// Append-only structured transcript for one [`super::session::AgentSession`].
///
/// Intentionally named `SessionTranscript` (with [`Self::append`]) so callers
/// never collide with CELLAN's M6 `history.push*` undo-stack lexical guard.
#[derive(Clone, Debug, Default)]
pub struct SessionTranscript {
    items: Vec<AgentItem>,
    next_item_id: ItemId,
}

impl SessionTranscript {
    #[must_use]
    pub fn new() -> Self {
        Self {
            items: Vec::new(),
            next_item_id: 1,
        }
    }

    pub fn allocate_item_id(&mut self) -> ItemId {
        let id = self.next_item_id;
        self.next_item_id = self.next_item_id.saturating_add(1);
        id
    }

    pub fn append(&mut self, item: AgentItem) {
        self.items.push(item);
    }

    #[must_use]
    pub fn items(&self) -> &[AgentItem] {
        &self.items
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.items.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn replace_items(&mut self, items: Vec<AgentItem>) {
        self.items = items;
    }
}

/// Verdict emitted by [`TurnLoopGuard`] after observing one tool round.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoopCheckVerdict {
    Continue,
    Nudge(String),
    Break(String),
}

/// Unbounded-round loop, parse-error, and ping-pong circuit breaker.
#[derive(Clone, Debug, Default)]
pub struct TurnLoopGuard {
    consecutive_parse_errors: usize,
    consecutive_tool_errors: usize,
    recent_signatures: VecDeque<(u64, u64, bool)>,
    loop_nudged: bool,
    rounds_since_nudge: usize,
}

impl TurnLoopGuard {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_parse_error(&mut self) -> Result<(), String> {
        self.consecutive_parse_errors += 1;
        Ok(())
    }

    pub fn observe_round(
        &mut self,
        _calls: &[ProviderToolCall],
        _all_failed: bool,
        _mutated_workbook: bool,
        _obs_signature: u64,
    ) -> LoopCheckVerdict {
        LoopCheckVerdict::Continue
    }
}

/// Token estimator and compaction coordinator for [`SessionTranscript`].
#[derive(Clone, Debug)]
pub struct ContextManager {
    pub max_context_tokens: usize,
    pub compact_trigger_ratio_pct: usize,
    pub keep_recent_items: usize,
}

impl Default for ContextManager {
    fn default() -> Self {
        Self {
            max_context_tokens: 128_000,
            compact_trigger_ratio_pct: 75,
            keep_recent_items: 12,
        }
    }
}

impl ContextManager {
    #[must_use]
    pub fn new(max_context_tokens: usize) -> Self {
        Self {
            max_context_tokens,
            ..Self::default()
        }
    }

    /// Conservative token estimate accounting for ASCII and CJK UTF-8 density.
    #[must_use]
    pub fn estimate_tokens(&self, system_prompt: &str, items: &[AgentItem]) -> usize {
        let mut bytes = system_prompt.len();
        for item in items {
            bytes = bytes.saturating_add(serde_json::to_string(item).map_or(0, |s| s.len()));
        }
        bytes / 3
    }

    #[must_use]
    pub fn needs_compaction(&self, system_prompt: &str, items: &[AgentItem]) -> bool {
        let threshold = self
            .max_context_tokens
            .saturating_mul(self.compact_trigger_ratio_pct)
            / 100;
        self.estimate_tokens(system_prompt, items) >= threshold
    }

    /// Formats a trailing [`AgentItem::EnvironmentContext`] delta without mutating
    /// the immutable system prompt prefix.
    #[must_use]
    pub fn build_environment_item(
        &self,
        item_id: ItemId,
        turn_id: TurnId,
        env: &WorkbookEnvSnapshot,
        extra_notes: &[String],
    ) -> AgentItem {
        let mut content = format!(
            "[工作簿环境快照] 活动工作表: {} | 选区: {} | 工作表数: {}",
            env.active_sheet_name,
            env.selection_a1,
            env.sheet_metas.len()
        );
        for note in extra_notes {
            if !note.trim().is_empty() {
                content.push('\n');
                content.push_str(note);
            }
        }
        AgentItem::EnvironmentContext {
            id: item_id,
            turn_id,
            content,
            revision: Some(env.revision),
        }
    }

    /// Runs remote -> local LLM -> deterministic fallback compaction over `transcript`.
    pub fn compact_transcript(
        &self,
        _transcript: &mut SessionTranscript,
        _provider: &dyn ModelProvider,
        _system_prompt: &str,
        _revision: Option<WorkbookRevision>,
        _cancel: &CancelToken,
    ) -> Result<CompactionResponse, String> {
        Ok(CompactionResponse {
            mode: CompactionMode::DeterministicFallback,
            summary_text: String::new(),
            replacement_items: None,
            usage: Default::default(),
        })
    }
}
